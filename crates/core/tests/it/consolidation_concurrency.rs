//! Issue #1012 / ADR-1012: summary consolidations for different entities run concurrently within
//! one unit's Phase B, and each entity's chain stays serial in decision order.
//!
//! * Concurrency (AC-3): 8 merges into 8 entities reach a peak of 4 calls in flight at limit 4 and
//!   1 at limit 1; 2 entities at limit 4 peak at 2. Asserted on the observed peak, not wall time.
//! * Same-entity order (AC-2): three merges into A (two exact-name, one judged pass-2) and one into
//!   B give the same summaries at limit 1 and 4, with A's calls in decision order, each starting
//!   from the previous result, and limit 1 issuing calls in the serial order.
//! * Cancellation (AC-4): a cancel while several consolidations are in flight returns `Cancelled`,
//!   counts once and commits nothing.
//! * A failure mid-chain falls back for that step and the chain continues, identically at any
//!   limit; the unit commits.
//! * Equivalence (in-process AC-1): a cassette recorded at limit 1 replays at limit 1 and 8 with
//!   zero misses and the same graph.
//!
//! The limit is passed through `EpisodeOpts::consolidation_concurrency`, never through the
//! environment (this binary's modules share one process, ADR-0945).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arc_swap::ArcSwapOption;
use futures::future::BoxFuture;
use lcg_core::{
    app_state::{AppState, OntologyDriftState},
    cassette::{CassetteWriter, RecordingExtractor, ReplayingExtractor},
    db::Db,
    dedup_adapter::{DedupAdapter, ExtractorDedupAdapter, PassthroughDedupAdapter},
    dedup_judge::{DedupVerdict, DuplicatePair},
    embedder::{Embedder, HashEmbedder, NameMapEmbedder},
    episode::{self, EpisodeOpts},
    error::Error,
    extractor::{ExtractOptions, Extractor},
    graph_fingerprint::GraphSnapshot,
    handlers,
    ipc::IpcRequest,
    summary_merge::fallback_merge,
    telemetry::NoopSink,
    types::{ExtractedEntity, ExtractionOutcome, ExtractionResult, SourceType},
    WalWriter,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::{Notify, RwLock};
use tokio_util::sync::CancellationToken;

const GRP: &str = "consolidation-grp";
const REF_TIME: &str = "2026-01-01T00:00:00Z";

// ── Stub extractor ────────────────────────────────────────────────────────────

/// Queued extraction results (FIFO); `consolidate_summary` records `(name, existing, incoming)` in
/// start order and the peak number of calls in flight, waits `delay`, and replies
/// `existing | incoming` (order-sensitive). The judge confirms every pair.
#[derive(Default)]
struct Stub {
    queue: Mutex<VecDeque<ExtractionResult>>,
    delay: Duration,
    /// Per-entity-name extra delay, so completion order can differ from start order.
    delay_for: HashMap<String, Duration>,
    started: Mutex<Vec<(String, String, String)>>,
    inflight: AtomicUsize,
    peak: AtomicUsize,
    /// `(entity name, n)`: that entity's n-th consolidation call (1-based) errors.
    fail: Option<(String, usize)>,
    fail_seen: AtomicUsize,
    /// When set, calls never return, and this is notified once two are in flight.
    hold: Option<Arc<Notify>>,
    judge_calls: AtomicUsize,
}

impl Stub {
    fn new(results: Vec<ExtractionResult>, delay: Duration) -> Self {
        Self {
            queue: Mutex::new(results.into_iter().collect()),
            delay,
            ..Default::default()
        }
    }
    fn started(&self) -> Vec<(String, String, String)> {
        self.started.lock().unwrap().clone()
    }
    fn peak(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }
}

impl Extractor for Stub {
    fn extract<'a>(
        &'a self,
        _opts: ExtractOptions<'a>,
    ) -> BoxFuture<'a, Result<ExtractionOutcome, Error>> {
        let r = self.queue.lock().unwrap().pop_front().unwrap_or_default();
        Box::pin(async move { Ok(r.into()) })
    }

    fn classify_entities<'a>(
        &'a self,
        entities: &'a [(&'a str, &'a str)],
        _allowed_types: Option<&'a [String]>,
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        let n = entities.len();
        Box::pin(async move { Ok(vec![String::new(); n]) })
    }

    fn classify_relations<'a>(
        &'a self,
        edges: &'a [(&'a str, &'a str)],
        _allowed_types: &'a [(String, Option<String>)],
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        let n = edges.len();
        Box::pin(async move { Ok(vec![String::new(); n]) })
    }

    fn consolidate_summary<'a>(
        &'a self,
        entity_name: &'a str,
        existing: &'a str,
        incoming: &'a str,
    ) -> BoxFuture<'a, Result<String, Error>> {
        Box::pin(async move {
            self.started.lock().unwrap().push((
                entity_name.to_string(),
                existing.to_string(),
                incoming.to_string(),
            ));
            let now = self.inflight.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            if let Some(two_in_flight) = &self.hold {
                if now >= 2 {
                    two_in_flight.notify_one();
                }
                std::future::pending::<()>().await;
            }
            let extra = self.delay_for.get(entity_name).copied().unwrap_or_default();
            tokio::time::sleep(self.delay + extra).await;
            self.inflight.fetch_sub(1, Ordering::SeqCst);
            if let Some((name, nth)) = &self.fail {
                if name == entity_name && self.fail_seen.fetch_add(1, Ordering::SeqCst) + 1 == *nth
                {
                    return Err(Error::Ipc("consolidation backend refused".to_string()));
                }
            }
            Ok(format!("{existing} | {incoming}"))
        })
    }

    fn judge_duplicates<'a>(
        &'a self,
        pairs: &'a [DuplicatePair],
    ) -> BoxFuture<'a, Result<Vec<DedupVerdict>, Error>> {
        self.judge_calls.fetch_add(1, Ordering::SeqCst);
        let n = pairs.len();
        Box::pin(async move { Ok(vec![DedupVerdict::Duplicate; n]) })
    }
}

/// Delays each replayed consolidation by a per-name amount (later names first), so chains finish
/// in a different order than they start. Misses are counted by the inner replayer.
struct DelayedReplay {
    inner: Arc<ReplayingExtractor>,
    delay_for: HashMap<String, Duration>,
}

impl Extractor for DelayedReplay {
    fn extraction_identity(&self) -> Option<String> {
        self.inner.extraction_identity()
    }
    fn cassette_miss_counts(&self) -> Option<lcg_core::cassette::MissCounts> {
        self.inner.cassette_miss_counts()
    }
    fn extract<'a>(
        &'a self,
        opts: ExtractOptions<'a>,
    ) -> BoxFuture<'a, Result<ExtractionOutcome, Error>> {
        self.inner.extract(opts)
    }
    fn classify_entities<'a>(
        &'a self,
        e: &'a [(&'a str, &'a str)],
        a: Option<&'a [String]>,
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        self.inner.classify_entities(e, a)
    }
    fn classify_relations<'a>(
        &'a self,
        e: &'a [(&'a str, &'a str)],
        a: &'a [(String, Option<String>)],
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        self.inner.classify_relations(e, a)
    }
    fn consolidate_summary<'a>(
        &'a self,
        n: &'a str,
        e: &'a str,
        i: &'a str,
    ) -> BoxFuture<'a, Result<String, Error>> {
        let d = self.delay_for.get(n).copied().unwrap_or_default();
        Box::pin(async move {
            tokio::time::sleep(d).await;
            self.inner.consolidate_summary(n, e, i).await
        })
    }
    fn judge_duplicates<'a>(
        &'a self,
        p: &'a [DuplicatePair],
    ) -> BoxFuture<'a, Result<Vec<DedupVerdict>, Error>> {
        self.inner.judge_duplicates(p)
    }
}

// ── Harness ───────────────────────────────────────────────────────────────────

struct Env {
    state: Arc<AppState>,
    db: Arc<Db>,
    _dir: TempDir,
    wal_dir: std::path::PathBuf,
}

fn make_env(
    extractor: Arc<dyn Extractor>,
    embedder: Arc<dyn Embedder>,
    dedup: Arc<dyn DedupAdapter>,
) -> Env {
    let dir = TempDir::new().unwrap();
    let dim = embedder.dim();
    let db = Arc::new(Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap());
    db.connect().unwrap().init_schema(dim).unwrap();
    let wal_dir = dir.path().join("wal");
    std::fs::create_dir_all(&wal_dir).unwrap();
    let mut writers = HashMap::new();
    writers.insert(
        GRP.to_string(),
        WalWriter::new(&wal_dir, 10_000, 0).unwrap(),
    );
    let state = Arc::new(AppState {
        db: ArcSwapOption::from(Some(Arc::clone(&db))),
        degraded_reason: Arc::new(Mutex::new(None)),
        embedder,
        extractor,
        dedup,
        write_lock: Arc::new(RwLock::new(())),
        sink: Arc::new(NoopSink),
        db_path: "test.db".to_string(),
        wal_root: Some(wal_dir.clone()),
        wal_max_events_per_file: 10_000,
        wal_max_bytes_per_file: 5 * 1024 * 1024,
        embedding_model: "test".to_string(),
        wal_writers: Arc::new(Mutex::new(writers)),
        active_writes: Arc::new(AtomicUsize::new(0)),
        rebuild_jobs: Arc::new(Mutex::new(HashMap::new())),
        ingest_jobs: Default::default(),
        workspace_root: None,
        indices_built: Arc::new(AtomicBool::new(false)),
        cancel_token: CancellationToken::new(),
        cancelled_chunks: Arc::new(AtomicUsize::new(0)),
        ontology: None,
        ontology_drift: Arc::new(Mutex::new(OntologyDriftState::default())),
        group_ontologies: Arc::new(Mutex::new(HashMap::new())),
        search_stages: Default::default(),
        chunk_inflight: Default::default(),
        embedding_cache: Arc::new(lcg_core::EmbeddingCache::new()),
    });
    Env {
        state,
        db,
        _dir: dir,
        wal_dir,
    }
}

/// An exact-name harness: hash embeddings and the passthrough adapter, so every repeated name is
/// an exact-name merge into the first insert.
fn exact_env(stub: Arc<Stub>) -> Env {
    make_env(
        stub,
        Arc::new(HashEmbedder::new(8)),
        Arc::new(PassthroughDedupAdapter),
    )
}

fn ent(name: &str, summary: &str) -> ExtractedEntity {
    ExtractedEntity {
        name: name.to_string(),
        entity_type: "Person".to_string(),
        summary: summary.to_string(),
        original_entity_type: None,
    }
}

fn unit(entities: Vec<ExtractedEntity>) -> ExtractionResult {
    ExtractionResult {
        entities,
        edges: vec![],
    }
}

async fn ingest(env: &Env, name: &str, limit: usize) -> Result<episode::AddEpisodeResult, Error> {
    episode::add_episode_with_opts(
        Arc::clone(&env.state),
        name,
        &format!("body of {name}"),
        "text",
        "test source",
        REF_TIME,
        GRP,
        SourceType::Text,
        None,
        "",
        EpisodeOpts {
            consolidation_concurrency: Some(limit),
            ..Default::default()
        },
    )
    .await
}

/// `name → summary` for every entity in the group.
fn summaries(db: &Db) -> HashMap<String, String> {
    db.connect()
        .unwrap()
        .get_entities_by_group_ids(Some(&[GRP]))
        .unwrap()
        .into_iter()
        .map(|e| (e.name, e.summary))
        .collect()
}

fn episode_count(db: &Db) -> usize {
    let conn = db.connect().unwrap();
    let rows: Vec<String> = conn
        .query_cypher_raw("MATCH (e:Episodic) RETURN count(e)")
        .unwrap()
        .map(|r| r[0].to_string())
        .collect();
    rows[0].parse().unwrap()
}

fn wal_bytes(dir: &std::path::Path) -> u64 {
    fn walk(p: &std::path::Path) -> u64 {
        std::fs::read_dir(p)
            .map(|rd| {
                rd.flatten()
                    .map(|e| {
                        let m = e.metadata().unwrap();
                        if m.is_dir() {
                            walk(&e.path())
                        } else {
                            m.len()
                        }
                    })
                    .sum()
            })
            .unwrap_or(0)
    }
    walk(dir)
}

const EIGHT: [&str; 8] = ["Ada", "Bea", "Cyd", "Dov", "Eli", "Fay", "Gus", "Hal"];

/// Seeds `names` in one episode, then merges into each of them once in a second unit at `limit`;
/// returns the observed peak of consolidation calls in flight during the second unit.
async fn peak_for(names: &[&str], limit: usize) -> usize {
    let seed = unit(
        names
            .iter()
            .map(|n| ent(n, &format!("{n} seed.")))
            .collect(),
    );
    let merge = unit(
        names
            .iter()
            .map(|n| ent(n, &format!("{n} more.")))
            .collect(),
    );
    let stub = Arc::new(Stub::new(vec![seed, merge], Duration::from_millis(40)));
    let env = exact_env(Arc::clone(&stub));
    ingest(&env, "seed", limit).await.unwrap();
    assert_eq!(stub.started().len(), 0, "seeding consolidates nothing");
    ingest(&env, "merge", limit).await.unwrap();
    assert_eq!(stub.started().len(), names.len(), "one call per merge");
    let s = summaries(&env.db);
    for n in names {
        assert_eq!(s[*n], format!("{n} seed. | {n} more."));
    }
    stub.peak()
}

// ── AC-3: concurrency ─────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn eight_distinct_entities_peak_at_the_limit() {
    assert_eq!(peak_for(&EIGHT, 4).await, 4, "limit 4");
    assert_eq!(
        peak_for(&EIGHT, 1).await,
        1,
        "limit 1 is today's one-at-a-time"
    );
    assert_eq!(
        peak_for(&EIGHT[..2], 4).await,
        2,
        "fewer entities than the limit"
    );
}

// ── AC-2: same-entity order ───────────────────────────────────────────────────

/// One unit with merges into A = "Alice Smith" at indices 1 and 3 (exact name) and 0 (judged:
/// "Alice Smyth" is a near-embedding candidate the judge confirms), and into B = "Bob Jones" at 2.
/// Returns the stub (for its call log) and the final summaries.
async fn same_entity_scenario(limit: usize) -> (Arc<Stub>, HashMap<String, String>) {
    let seed = unit(vec![
        ent("Alice Smith", "a-seed."),
        ent("Bob Jones", "b-seed."),
    ]);
    let merge = unit(vec![
        ent("Alice Smyth", "a-judged."),
        ent("Alice Smith", "a-first."),
        ent("Bob Jones", "b-first."),
        ent("Alice Smith", "a-second."),
    ]);
    let mut stub = Stub::new(vec![seed, merge], Duration::from_millis(20));
    // B finishes first at a limit above 1, so a timing-dependent chain would show up.
    stub.delay_for
        .insert("Alice Smith".to_string(), Duration::from_millis(30));
    let stub = Arc::new(stub);
    let mut emb: HashMap<String, Vec<f32>> = HashMap::new();
    emb.insert("Alice Smith".to_string(), vec![1.0, 0.0, 0.0, 0.0]);
    emb.insert("Alice Smyth".to_string(), vec![0.9239, 0.3827, 0.0, 0.0]);
    emb.insert("Bob Jones".to_string(), vec![0.0, 0.0, 1.0, 0.0]);
    let env = make_env(
        Arc::clone(&stub) as Arc<dyn Extractor>,
        Arc::new(NameMapEmbedder::new(4, emb)),
        Arc::new(ExtractorDedupAdapter::new(
            Arc::clone(&stub) as Arc<dyn Extractor>
        )),
    );
    ingest(&env, "seed", limit).await.unwrap();
    let r = ingest(&env, "merge", limit).await.unwrap();
    assert_eq!(r.dedup_paths.exact_name, 3, "limit {limit}");
    assert_eq!(r.dedup_paths.llm_confirmed, 1, "limit {limit}");
    assert_eq!(stub.judge_calls.load(Ordering::SeqCst), 1);
    (stub, summaries(&env.db))
}

fn call(name: &str, existing: &str, incoming: &str) -> (String, String, String) {
    (name.to_string(), existing.to_string(), incoming.to_string())
}

#[tokio::test(flavor = "multi_thread")]
async fn same_entity_chain_runs_in_decision_order_at_any_limit() {
    let a1 = "a-seed. | a-first.";
    let a2 = "a-seed. | a-first. | a-second.";
    let a3 = "a-seed. | a-first. | a-second. | a-judged.";
    let serial_order = vec![
        call("Alice Smith", "a-seed.", "a-first."),
        call("Bob Jones", "b-seed.", "b-first."),
        call("Alice Smith", a1, "a-second."),
        call("Alice Smith", a2, "a-judged."),
    ];

    let (stub1, at1) = same_entity_scenario(1).await;
    assert_eq!(
        stub1.started(),
        serial_order,
        "limit 1 issues today's calls in today's order: pass 1, then the judged pass 2"
    );
    assert_eq!(stub1.peak(), 1);

    let (stub4, at4) = same_entity_scenario(4).await;
    let a_calls: Vec<_> = stub4
        .started()
        .into_iter()
        .filter(|(n, _, _)| n == "Alice Smith")
        .collect();
    assert_eq!(
        a_calls,
        vec![
            serial_order[0].clone(),
            serial_order[2].clone(),
            serial_order[3].clone()
        ],
        "A's chain is serial, in decision order, each step on the previous result"
    );
    assert_eq!(stub4.peak(), 2, "B's consolidation overlapped A's chain");
    let mut sorted4 = stub4.started();
    sorted4.sort();
    let mut sorted1 = serial_order.clone();
    sorted1.sort();
    assert_eq!(sorted4, sorted1, "byte-identical requests at any limit");

    assert_eq!(at1, at4, "identical final summaries");
    assert_eq!(at1["Alice Smith"], a3);
    assert_eq!(at1["Bob Jones"], "b-seed. | b-first.");
    assert_eq!(at1.len(), 2, "the judged look-alike merged into A");
}

// ── Failure mid-chain ─────────────────────────────────────────────────────────

async fn failing_chain(limit: usize) -> (HashMap<String, String>, usize) {
    let seed = unit(vec![ent("Ada", "a0."), ent("Bea", "b0.")]);
    let merge = unit(vec![
        ent("Ada", "a1."),
        ent("Bea", "b1."),
        ent("Ada", "a2."),
        ent("Ada", "a3."),
    ]);
    let mut stub = Stub::new(vec![seed, merge], Duration::from_millis(10));
    stub.fail = Some(("Ada".to_string(), 2));
    let stub = Arc::new(stub);
    let env = exact_env(Arc::clone(&stub));
    ingest(&env, "seed", limit).await.unwrap();
    ingest(&env, "merge", limit)
        .await
        .expect("a failed consolidation never fails the unit");
    (summaries(&env.db), episode_count(&env.db))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failure_mid_chain_falls_back_and_continues_at_any_limit() {
    let (at1, episodes) = failing_chain(1).await;
    assert_eq!(episodes, 2, "the unit committed");
    let fallback = fallback_merge("a0. | a1.", "a2.");
    assert_eq!(at1["Ada"], format!("{fallback} | a3."));
    assert_eq!(at1["Bea"], "b0. | b1.");
    let (at4, _) = failing_chain(4).await;
    assert_eq!(at1, at4);
}

// ── AC-4: cancellation ────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn cancel_during_concurrent_consolidations_commits_nothing() {
    let seed = unit(EIGHT.iter().map(|n| ent(n, "seed.")).collect());
    let merge = unit(EIGHT.iter().map(|n| ent(n, "more.")).collect());
    let two_in_flight = Arc::new(Notify::new());
    let mut stub = Stub::new(vec![seed, merge], Duration::ZERO);
    // Seeding inserts only, so it makes no consolidation call and never reaches the hold.
    stub.hold = Some(Arc::clone(&two_in_flight));
    let stub = Arc::new(stub);
    let env = exact_env(Arc::clone(&stub));
    ingest(&env, "seed", 4).await.unwrap();
    let wal_before = wal_bytes(&env.wal_dir);
    let episodes_before = episode_count(&env.db);
    let summaries_before = summaries(&env.db);
    assert_eq!(episodes_before, 1);
    assert!(wal_before > 0, "the seed unit's WAL entry is on disk");

    let st = Arc::clone(&env.state);
    let handle = tokio::spawn(async move {
        episode::add_episode_with_opts(
            st,
            "merge",
            "body of merge",
            "text",
            "test source",
            REF_TIME,
            GRP,
            SourceType::Text,
            None,
            "",
            EpisodeOpts {
                consolidation_concurrency: Some(4),
                ..Default::default()
            },
        )
        .await
    });
    two_in_flight.notified().await;
    env.state.cancel_token.cancel();
    let r = handle.await.unwrap();
    assert!(matches!(r, Err(Error::Cancelled)), "got {r:?}");
    assert_eq!(
        env.state.cancelled_chunks.load(Ordering::SeqCst),
        1,
        "one cancel, counted once, however many calls were in flight"
    );
    assert_eq!(stub.peak(), 4, "four calls were in flight when cancelled");
    assert_eq!(episode_count(&env.db), episodes_before, "no episode");
    assert_eq!(summaries(&env.db), summaries_before, "no summary changed");
    assert_eq!(wal_bytes(&env.wal_dir), wal_before, "no WAL entry");
}

// ── In-process equivalence: record at 1, replay at 1 and 8 ────────────────────

/// Three units: seeds, then a unit merging into three distinct entities with one of them twice,
/// then a unit merging into two more.
fn equivalence_corpus() -> Vec<ExtractionResult> {
    vec![
        unit(vec![
            ent("Ada", "Ada is an engineer."),
            ent("Bea", "Bea runs the lab."),
            ent("Cyd", "Cyd writes docs."),
            ent("Dov", "Dov audits."),
        ]),
        unit(vec![
            ent("Ada", "Ada leads Project X."),
            ent("Bea", "Bea hired Cyd."),
            ent("Cyd", "Cyd moved teams."),
            ent("Ada", "Ada mentors Bea."),
        ]),
        unit(vec![ent("Bea", "Bea left."), ent("Dov", "Dov retired.")]),
    ]
}

async fn snapshot(state: &Arc<AppState>) -> GraphSnapshot {
    async fn read(state: &Arc<AppState>, method: &str, params: Value) -> Value {
        let req = IpcRequest {
            jsonrpc: "2.0".to_string(),
            id: json!(1),
            method: method.to_string(),
            params,
        };
        let v =
            serde_json::to_value(handlers::dispatch(req, Arc::clone(state), None).await).unwrap();
        assert!(v.get("error").is_none(), "{method}: {v}");
        v["result"].clone()
    }
    let nodes = read(
        state,
        "knowledge_get_nodes_by_group",
        json!({"group_ids": [GRP]}),
    )
    .await;
    let edges = read(
        state,
        "knowledge_get_edges_by_group",
        json!({"group_ids": [GRP]}),
    )
    .await;
    let episodes = read(
        state,
        "knowledge_get_episodes",
        json!({"group_id": GRP, "last_n": 100}),
    )
    .await;
    GraphSnapshot::from_reads(&nodes, &edges, &episodes).unwrap()
}

async fn ingest_corpus(extractor: Arc<dyn Extractor>, limit: usize) -> GraphSnapshot {
    let env = make_env(
        extractor,
        Arc::new(HashEmbedder::new(8)),
        Arc::new(PassthroughDedupAdapter),
    );
    for i in 0..equivalence_corpus().len() {
        ingest(&env, &format!("unit-{i}"), limit).await.unwrap();
    }
    snapshot(&env.state).await
}

#[tokio::test(flavor = "multi_thread")]
async fn replay_at_limit_1_and_8_builds_the_recorded_graph_with_zero_misses() {
    let dir = TempDir::new().unwrap();
    let cassette = dir.path().join("serial.jsonl");
    let writer = Arc::new(CassetteWriter::open(&cassette).unwrap());
    let recorder = RecordingExtractor::new(
        Arc::new(Stub::new(equivalence_corpus(), Duration::ZERO)),
        "test",
        "stub",
        writer,
    );
    let recorded = ingest_corpus(Arc::new(recorder), 1).await;
    assert!(
        recorded
            .entities
            .iter()
            .any(|e| e.name == "Ada" && e.summary.matches(" | ").count() == 2),
        "the fixture chains two merges into one entity in one unit: {:#?}",
        recorded.entities
    );

    // Later names finish first, so chains complete out of start order at limit 8.
    let delay_for: HashMap<String, Duration> = [("Ada", 30), ("Bea", 20), ("Cyd", 10)]
        .into_iter()
        .map(|(n, ms)| (n.to_string(), Duration::from_millis(ms)))
        .collect();
    for limit in [1usize, 8] {
        let rex = Arc::new(ReplayingExtractor::load(&cassette).unwrap());
        let replay = DelayedReplay {
            inner: Arc::clone(&rex),
            delay_for: delay_for.clone(),
        };
        let snap = ingest_corpus(Arc::new(replay), limit).await;
        let misses = rex.misses().snapshot();
        assert_eq!(misses.total, 0, "limit {limit}: {misses:?}");
        if let Some(d) = recorded.diff(&snap) {
            panic!("limit {limit}: graph differs from the recorded one:\n{d}");
        }
        assert_eq!(recorded.fingerprint(), snap.fingerprint(), "limit {limit}");
    }
}

// ── FR-014: the effective limit is reported ───────────────────────────────────

#[tokio::test]
async fn knowledge_status_reports_the_effective_consolidation_concurrency() {
    let env = exact_env(Arc::new(Stub::default()));
    let req = IpcRequest {
        jsonrpc: "2.0".to_string(),
        id: json!(1),
        method: "knowledge_status".to_string(),
        params: json!({}),
    };
    let v =
        serde_json::to_value(handlers::dispatch(req, Arc::clone(&env.state), None).await).unwrap();
    let n = v["result"]["consolidation_concurrency"]
        .as_u64()
        .unwrap_or_else(|| panic!("consolidation_concurrency is an integer: {v}"));
    // Not asserted to be 4: the variable may be set in the environment running the suite.
    assert!((1..=32).contains(&n), "{n}");
}
