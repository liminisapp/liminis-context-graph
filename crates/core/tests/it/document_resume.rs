//! Issue #998 / ADR-0998: `knowledge_process_document` resumes after a partial deadline.
//!
//! A call that stops part-way leaves its extracted units pending. A retry of the same document
//! adopts every pending unit whose extraction inputs all still match (no extractor call), extracts
//! the rest, and its commit step reclaims the pending rows it did not adopt, so the graph ends up
//! exactly as a clean single-attempt ingest would leave it. Deterministic: a canned extractor and a
//! cancellation token the extractor trips on a chosen call.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arc_swap::ArcSwapOption;
use futures::future::BoxFuture;
use lcg_core::{
    app_state::{AppState, OntologyDriftState},
    dedup_adapter::PassthroughDedupAdapter,
    embedder::MockEmbedder,
    extractor::ExtractOptions,
    handlers,
    ipc::IpcRequest,
    ontology::{compute_ancestor_map, EntityTypeDef, Ontology, OntologyMode},
    telemetry::{NoopSink, TelemetrySink},
    types::EpisodicRow,
    Db, Error, ExtractedEdge, ExtractedEntity, ExtractionOutcome, ExtractionResult, Extractor,
    WalReplayer, WalWriter,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

const DIM: usize = 4;
const G: &str = "liminis";
const DOC: &str = "note-1";

// ── The extractor ───────────────────────────────────────────────────────────

/// One fact per call (the body's last non-empty line), between two entities named after it. It
/// records the bodies of the calls that *completed*, can be told to trip a cancellation token on
/// its n-th call (that call never completes, like a deadline firing mid-extraction), and names its
/// model through `identity` (`None` makes it un-adoptable, like an extractor that cannot).
struct Ex {
    done: Mutex<Vec<String>>,
    count: AtomicUsize,
    /// 1-based call index on which to cancel `token` and hang; 0 = never.
    abort_at: AtomicUsize,
    token: Mutex<Option<CancellationToken>>,
    identity: Mutex<Option<String>>,
    delay_ms: AtomicUsize,
}

impl Ex {
    fn new() -> Self {
        Self {
            done: Mutex::new(Vec::new()),
            count: AtomicUsize::new(0),
            abort_at: AtomicUsize::new(0),
            token: Mutex::new(None),
            identity: Mutex::new(Some("script:v1".to_string())),
            delay_ms: AtomicUsize::new(0),
        }
    }
    fn completed(&self) -> Vec<String> {
        self.done.lock().unwrap().clone()
    }
    fn completed_count(&self) -> usize {
        self.done.lock().unwrap().len()
    }
    fn reset(&self) {
        self.done.lock().unwrap().clear();
        self.count.store(0, Ordering::SeqCst);
        self.abort_at.store(0, Ordering::SeqCst);
    }
    fn set_identity(&self, id: Option<&str>) {
        *self.identity.lock().unwrap() = id.map(str::to_string);
    }
}

fn fact_of(body: &str) -> String {
    body.lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_string()
}

impl Extractor for Ex {
    fn extraction_identity(&self) -> Option<String> {
        self.identity.lock().unwrap().clone()
    }

    fn extract<'a>(
        &'a self,
        opts: ExtractOptions<'a>,
    ) -> BoxFuture<'a, Result<ExtractionOutcome, Error>> {
        let n = self.count.fetch_add(1, Ordering::SeqCst) + 1;
        let abort = self.abort_at.load(Ordering::SeqCst) == n;
        let body = opts.episode_body.to_string();
        let fact = fact_of(opts.episode_body);
        let delay = self.delay_ms.load(Ordering::SeqCst);
        Box::pin(async move {
            if abort {
                if let Some(t) = self.token.lock().unwrap().clone() {
                    t.cancel();
                }
                futures::future::pending::<()>().await;
            }
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay as u64)).await;
            }
            self.done.lock().unwrap().push(body);
            let (s, t) = (format!("{fact} src"), format!("{fact} dst"));
            Ok(ExtractionResult {
                entities: [&s, &t]
                    .iter()
                    .map(|n| ExtractedEntity {
                        name: n.to_string(),
                        entity_type: "Thing".to_string(),
                        summary: String::new(),
                        original_entity_type: None,
                    })
                    .collect(),
                edges: vec![ExtractedEdge {
                    source_name: s,
                    target_name: t,
                    fact,
                    relation_type: Some("RELATED_TO".to_string()),
                    valid_at: None,
                    invalid_at: None,
                    original_relation_type: None,
                }],
            }
            .into())
        })
    }

    fn classify_entities<'a>(
        &'a self,
        entities: &'a [(&'a str, &'a str)],
        _allowed: Option<&'a [String]>,
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        let n = entities.len();
        Box::pin(async move { Ok(vec![String::new(); n]) })
    }

    fn classify_relations<'a>(
        &'a self,
        edges: &'a [(&'a str, &'a str)],
        _allowed: &'a [(String, Option<String>)],
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        let n = edges.len();
        Box::pin(async move { Ok(vec![String::new(); n]) })
    }
}

// ── Fixture ─────────────────────────────────────────────────────────────────

fn ontology(extra_type: bool) -> Ontology {
    let mut names = vec!["Thing"];
    if extra_type {
        names.push("Gadget");
    }
    let entity_types: Vec<EntityTypeDef> = names
        .into_iter()
        .map(|n| EntityTypeDef {
            name: n.to_string(),
            description: None,
            parent: None,
            identity: false,
            extract: true,
            short_name_resolution: false,
        })
        .collect();
    let ancestor_map = compute_ancestor_map(&entity_types);
    Ontology {
        mode: OntologyMode::Open,
        entity_types,
        relation_types: vec![],
        ancestor_map,
    }
}

fn make_state(
    db: Arc<Db>,
    wal_dir: Option<PathBuf>,
    ex: Arc<Ex>,
    ontology: Option<Ontology>,
) -> Arc<AppState> {
    let sink: Arc<dyn TelemetrySink> = Arc::new(NoopSink);
    let writers: HashMap<String, WalWriter> = wal_dir
        .as_ref()
        .and_then(|d| WalWriter::new(d, 10_000, 5 * 1024 * 1024).ok())
        .map(|w| (G.to_string(), w))
        .into_iter()
        .collect();
    Arc::new(AppState {
        db: ArcSwapOption::from(Some(db)),
        degraded_reason: Arc::new(Mutex::new(None)),
        embedder: Arc::new(MockEmbedder::new(DIM)),
        extractor: ex as Arc<dyn Extractor>,
        dedup: Arc::new(PassthroughDedupAdapter),
        write_lock: Arc::new(tokio::sync::RwLock::new(())),
        sink,
        db_path: "test.db".to_string(),
        wal_root: wal_dir,
        wal_max_events_per_file: 10_000,
        wal_max_bytes_per_file: 5 * 1024 * 1024,
        embedding_model: "bge-base-en-v1.5".to_string(),
        wal_writers: Arc::new(Mutex::new(writers)),
        active_writes: Arc::new(AtomicUsize::new(0)),
        rebuild_jobs: Arc::new(Mutex::new(HashMap::new())),
        ingest_jobs: Default::default(),
        workspace_root: None,
        indices_built: Arc::new(AtomicBool::new(false)),
        cancel_token: CancellationToken::new(),
        cancelled_chunks: Arc::new(AtomicUsize::new(0)),
        ontology: ontology.map(Arc::new),
        ontology_drift: Arc::new(Mutex::new(OntologyDriftState::default())),
        group_ontologies: Arc::new(Mutex::new(HashMap::new())),
        search_stages: Default::default(),
        chunk_inflight: Default::default(),
        embedding_cache: Arc::new(lcg_core::EmbeddingCache::new()),
    })
}

fn fresh_db(dir: &TempDir) -> Arc<Db> {
    let db = Arc::new(Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap());
    let conn = db.connect().unwrap();
    conn.init_schema(DIM).unwrap();
    conn.create_vector_indexes().unwrap();
    drop(conn);
    db
}

struct Fx {
    state: Arc<AppState>,
    db: Arc<Db>,
    ex: Arc<Ex>,
    wal: TempDir,
    _dir: TempDir,
}

fn fx() -> Fx {
    fx_with(None)
}

fn fx_with(onto: Option<Ontology>) -> Fx {
    let dir = TempDir::new().unwrap();
    let wal = TempDir::new().unwrap();
    let db = fresh_db(&dir);
    let ex = Arc::new(Ex::new());
    let state = make_state(
        Arc::clone(&db),
        Some(wal.path().to_path_buf()),
        Arc::clone(&ex),
        onto,
    );
    Fx {
        state,
        db,
        ex,
        wal,
        _dir: dir,
    }
}

fn request(method: &str, params: Value) -> IpcRequest {
    IpcRequest {
        jsonrpc: "2.0".to_string(),
        id: json!(1),
        method: method.to_string(),
        params,
    }
}

async fn try_call(method: &str, params: Value, state: &Arc<AppState>) -> Value {
    let resp = handlers::dispatch(request(method, params), Arc::clone(state), None).await;
    serde_json::to_value(resp).unwrap()
}

async fn call(method: &str, params: Value, state: &Arc<AppState>) -> Value {
    let v = try_call(method, params, state).await;
    assert!(v.get("error").is_none(), "{method} errored: {v}");
    v["result"].clone()
}

fn doc_params(doc_id: &str, content: &str) -> Value {
    json!({ "extraction_concurrency": 1,
        "doc_id": doc_id,
        "group_id": G,
        "content": content,
        "title": "Design note",
        "source_path": "notes/design.md",
        "reference_time": "2026-11-01T00:00:00Z",
    })
}

async fn ingest_in(state: &Arc<AppState>, doc_id: &str, content: &str) -> Value {
    call(
        "knowledge_process_document",
        doc_params(doc_id, content),
        state,
    )
    .await
}

async fn ingest(f: &Fx, content: &str) -> Value {
    ingest_in(&f.state, DOC, content).await
}

/// Runs an ingest that stops when the extractor is asked for its `(done_units + 1)`-th call:
/// exactly `done_units` units are extracted and pending, and the call fails as cancelled.
async fn partial_in(f: &Fx, state: &Arc<AppState>, content: &str, done_units: usize) -> Value {
    let token = CancellationToken::new();
    *f.ex.token.lock().unwrap() = Some(token.clone());
    f.ex.count.store(0, Ordering::SeqCst);
    f.ex.abort_at.store(done_units + 1, Ordering::SeqCst);
    let resp = handlers::dispatch_cancellable(
        request("knowledge_process_document", doc_params(DOC, content)),
        Arc::clone(state),
        None,
        token,
    )
    .await;
    f.ex.abort_at.store(0, Ordering::SeqCst);
    let v = serde_json::to_value(resp).unwrap();
    assert!(v.get("error").is_some(), "the partial call must fail: {v}");
    v
}

async fn partial(f: &Fx, content: &str, done_units: usize) -> Value {
    partial_in(f, &Arc::clone(&f.state), content, done_units).await
}

const NOTE: &str = "# Design note\n\nWe need a cache.\n\n## Goals\n\nShip the cache.\n\n## Options\n\nRedis or memcached.\n\n## Decision\n\nWe chose Redis.\n\n## Risks\n\nOperational load.\n";

/// The facts the graph believes now.
async fn believed(state: &Arc<AppState>) -> BTreeSet<String> {
    let r = call(
        "knowledge_get_edges_by_group",
        json!({"group_ids": [G], "believed_only": true}),
        state,
    )
    .await;
    r["edges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["fact"].as_str().unwrap().to_string())
        .collect()
}

/// `(entities, episodes, relationships)` as `knowledge_status` reports them.
async fn counts(state: &Arc<AppState>) -> (u64, u64, u64) {
    let r = call("knowledge_status", json!({}), state).await;
    (
        r["entity_count"].as_u64().unwrap(),
        r["episode_count"].as_u64().unwrap(),
        r["relationship_count"].as_u64().unwrap(),
    )
}

/// `(uuid, name, revision_id, committed?, span, fingerprint?)` per document episode, sorted.
fn pending_and_committed(db: &Db) -> (Vec<EpisodicRow>, Vec<EpisodicRow>) {
    let conn = db.connect().unwrap();
    let eps = conn.retrieve_episodes_page(None, 1000, None, None).unwrap();
    let ids: Vec<String> = eps.iter().map(|(e, _)| e.uuid.clone()).collect();
    let sup = conn.get_episode_supersession(&ids).unwrap();
    let mut pending = Vec::new();
    let mut committed = Vec::new();
    for (e, _) in eps {
        if sup[&e.uuid].revision_committed_at_us.is_none() {
            pending.push(e);
        } else {
            committed.push(e);
        }
    }
    (pending, committed)
}

fn units(r: &Value, key: &str) -> u64 {
    r[key].as_u64().unwrap_or_else(|| panic!("{key} in {r}"))
}

/// A raw pending document row, as an earlier release (no fingerprint) would have left it.
fn write_legacy_pending(db: &Db, content_text: &str, chunk_hash: &str) -> String {
    let conn = db.connect().unwrap();
    let uuid = uuid::Uuid::new_v4().to_string();
    conn.insert_episodic(&EpisodicRow {
        uuid: uuid.clone(),
        name: format!("{DOC}::legacy000001"),
        group_id: G.to_string(),
        created_at: "2026-11-01 00:00:00".to_string(),
        source: "text".to_string(),
        source_description: "notes/design.md:legacy".to_string(),
        content: content_text.to_string(),
        content_embedding: vec![0.0; DIM],
        valid_at: "2026-11-01 00:00:00".to_string(),
        attributes: "{}".to_string(),
        doc_id: Some(DOC.to_string()),
        origin: Some("primary".to_string()),
        write_path: Some("document".to_string()),
        revision_id: Some(uuid::Uuid::new_v4().to_string()),
        byte_start: Some(0),
        byte_end: Some(content_text.len() as i64),
        heading_path: Some(vec![]),
        chunk_hash: Some(chunk_hash.to_string()),
        ..Default::default()
    })
    .unwrap();
    uuid
}

// ── US1 / AC1: convergence ──────────────────────────────────────────────────

/// AC1, AC7: a call that stopped after two units leaves two pending episodes; the identical retry
/// makes no extractor call for them, adopts both, extracts the other three and commits; a third
/// call is `unchanged`.
#[tokio::test]
async fn retry_adopts_the_pending_units_and_commits() {
    let f = fx();
    partial(&f, NOTE, 2).await;
    let first = f.ex.completed();
    assert_eq!(first.len(), 2);
    let (pending, committed) = pending_and_committed(&f.db);
    assert_eq!((pending.len(), committed.len()), (2, 0));
    assert!(
        pending.iter().all(|e| e.extraction_fingerprint.is_some()),
        "a unit written by the document path records its fingerprint"
    );

    f.ex.reset();
    let r = ingest(&f, NOTE).await;
    assert_eq!(r["status"], "committed", "{r}");
    assert_eq!(units(&r, "units_adopted"), 2, "{r}");
    assert_eq!(units(&r, "units_reclaimed"), 0, "{r}");
    assert_eq!(units(&r, "extraction_calls"), 3, "{r}");
    let second = f.ex.completed();
    assert_eq!(second.len(), 3);
    for body in &first {
        assert!(
            !second.contains(body),
            "an adopted unit is not extracted again: {body:?}"
        );
    }
    let (pending, committed) = pending_and_committed(&f.db);
    assert_eq!(
        (pending.len(), committed.len()),
        (0, 5),
        "all five units are committed"
    );
    // Every unit sits in this revision, under its chunk's name.
    let revision = r["revision_id"].as_str().unwrap();
    assert!(committed
        .iter()
        .all(|e| e.revision_id.as_deref() == Some(revision)));
    let names: BTreeSet<&str> = committed.iter().map(|e| e.name.as_str()).collect();
    let manifest: BTreeSet<&str> = r["chunks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names, manifest,
        "adopted rows carry the new revision's chunk names"
    );

    f.ex.reset();
    let third = ingest(&f, NOTE).await;
    assert_eq!(third["status"], "unchanged", "{third}");
    assert_eq!(f.ex.completed_count(), 0);
    assert_eq!(units(&third, "units_adopted"), 0);
    assert_eq!(units(&third, "units_reclaimed"), 0);
}

/// AC7: a first-time ingest reports zero adopted and reclaimed.
#[tokio::test]
async fn first_time_ingest_reports_zero_counters() {
    let f = fx();
    let r = ingest(&f, NOTE).await;
    assert_eq!(r["status"], "committed");
    assert_eq!(units(&r, "units_adopted"), 0);
    assert_eq!(units(&r, "units_reclaimed"), 0);
    assert_eq!(units(&r, "extraction_calls"), 5);
}

/// AC4, AC5: after an abandoned attempt and an adopting commit, the graph is the one a clean
/// single-attempt ingest leaves — same status counts, same believed facts, no pending rows.
#[tokio::test]
async fn resumed_ingest_matches_a_clean_single_attempt() {
    let clean = fx();
    ingest(&clean, NOTE).await;

    let f = fx();
    partial(&f, NOTE, 3).await;
    f.ex.reset();
    let r = ingest(&f, NOTE).await;
    assert_eq!(units(&r, "units_adopted"), 3);

    assert_eq!(counts(&f.state).await, counts(&clean.state).await);
    assert_eq!(believed(&f.state).await, believed(&clean.state).await);
    let (pending, _) = pending_and_committed(&f.db);
    assert!(pending.is_empty());
}

/// AC4: abandoned units the retry does *not* adopt (their text was edited) are reclaimed with
/// their edges and the entities only they supported; the counts again equal a clean ingest of the
/// edited document, and other documents and committed rows are untouched.
#[tokio::test]
async fn unadopted_pending_rows_are_reclaimed_at_commit() {
    let edited = NOTE.replace("Ship the cache.", "Ship the cache by Friday.");
    let clean = fx();
    ingest(&clean, &edited).await;
    // Another document, committed first: must be untouched by the reclaim.
    let f = fx();
    ingest_in(
        &f.state,
        "other-doc",
        "# Other\n\nSomething else entirely.\n",
    )
    .await;
    let other_counts = counts(&f.state).await;
    let other_facts = believed(&f.state).await;
    let clean_after_other = {
        let c = fx();
        ingest_in(
            &c.state,
            "other-doc",
            "# Other\n\nSomething else entirely.\n",
        )
        .await;
        ingest_in(&c.state, DOC, &edited).await;
        counts(&c.state).await
    };

    // The first attempt got through the preamble, Goals and Options sections of the *old* text.
    partial(&f, NOTE, 3).await;
    assert!(counts(&f.state).await.1 > other_counts.1);
    f.ex.reset();
    let r = ingest(&f, &edited).await;
    assert_eq!(r["status"], "committed", "{r}");
    // Preamble and Options are unchanged text: adopted. Goals was edited: its pending unit is
    // abandoned and reclaimed.
    assert_eq!(units(&r, "units_adopted"), 2, "{r}");
    assert_eq!(units(&r, "units_reclaimed"), 1, "{r}");
    assert_eq!(units(&r, "extraction_calls"), 3, "{r}");

    assert_eq!(counts(&f.state).await, clean_after_other);
    let facts = believed(&f.state).await;
    assert!(other_facts.is_subset(&facts));
    assert!(
        !facts.iter().any(|x| x == "Ship the cache."),
        "the abandoned unit's fact is gone: {facts:?}"
    );
    assert!(facts.contains("Ship the cache by Friday."));
    let (pending, committed) = pending_and_committed(&f.db);
    assert!(pending.is_empty(), "nothing pending remains");
    assert_eq!(committed.len(), 5 + 1, "five units plus the other document");
}

// ── US2 / AC3: nothing is adopted stale ─────────────────────────────────────

/// Builds a pending attempt of `NOTE` (3 units) then resubmits `content` via `state`, returning
/// the result.
async fn adoption_after(
    f: &Fx,
    content: &str,
    state: &Arc<AppState>,
    mutate_params: impl Fn(&mut Value),
) -> Value {
    partial(f, NOTE, 3).await;
    f.ex.reset();
    let mut params = doc_params(DOC, content);
    mutate_params(&mut params);
    call("knowledge_process_document", params, state).await
}

#[tokio::test]
async fn unchanged_inputs_adopt_all_three_pending_units() {
    let f = fx();
    let state = Arc::clone(&f.state);
    let r = adoption_after(&f, NOTE, &state, |_| {}).await;
    assert_eq!(units(&r, "units_adopted"), 3, "{r}");
}

#[tokio::test]
async fn edited_unit_text_is_extracted_again() {
    let f = fx();
    let state = Arc::clone(&f.state);
    let edited = NOTE.replace("We need a cache.", "We need a fast cache.");
    let r = adoption_after(&f, &edited, &state, |_| {}).await;
    assert_eq!(units(&r, "units_adopted"), 2, "{r}");
    assert_eq!(units(&r, "units_reclaimed"), 1, "{r}");
}

#[tokio::test]
async fn changed_title_forces_re_extraction() {
    let f = fx();
    let state = Arc::clone(&f.state);
    let r = adoption_after(&f, NOTE, &state, |p| p["title"] = json!("Another title")).await;
    assert_eq!(units(&r, "units_adopted"), 0, "{r}");
    assert_eq!(units(&r, "units_reclaimed"), 3, "{r}");
}

#[tokio::test]
async fn changed_source_path_forces_re_extraction() {
    let f = fx();
    let state = Arc::clone(&f.state);
    let r = adoption_after(&f, NOTE, &state, |p| {
        p["source_path"] = json!("elsewhere.md")
    })
    .await;
    assert_eq!(units(&r, "units_adopted"), 0, "{r}");
}

#[tokio::test]
async fn changed_heading_path_forces_re_extraction() {
    let f = fx();
    let state = Arc::clone(&f.state);
    // Renaming a section heading changes the heading path (and so the context) of its unit; the
    // other units' context differs only in the document map, which names the heading too.
    let edited = NOTE.replace("## Goals", "## Objectives");
    let r = adoption_after(&f, &edited, &state, |_| {}).await;
    assert_eq!(units(&r, "units_adopted"), 0, "{r}");
}

#[tokio::test]
async fn changed_attributes_force_re_extraction() {
    let f = fx();
    let state = Arc::clone(&f.state);
    let r = adoption_after(&f, NOTE, &state, |p| {
        p["attributes"] = json!({"team": "infra"})
    })
    .await;
    assert_eq!(units(&r, "units_adopted"), 0, "{r}");
}

#[tokio::test]
async fn changed_explicit_reference_time_forces_re_extraction() {
    let f = fx();
    let state = Arc::clone(&f.state);
    let r = adoption_after(&f, NOTE, &state, |p| {
        p["reference_time"] = json!("2026-11-02T00:00:00Z")
    })
    .await;
    assert_eq!(units(&r, "units_adopted"), 0, "{r}");
}

/// A client that omits `reference_time` still resumes: the defaulted "now" differs on every call,
/// so it is not part of the key.
#[tokio::test]
async fn omitted_reference_time_does_not_prevent_adoption() {
    let f = fx();
    let no_ref = |content: &str| {
        let mut p = doc_params(DOC, content);
        p.as_object_mut().unwrap().remove("reference_time");
        p
    };
    let token = CancellationToken::new();
    *f.ex.token.lock().unwrap() = Some(token.clone());
    f.ex.abort_at.store(3, Ordering::SeqCst);
    let resp = handlers::dispatch_cancellable(
        request("knowledge_process_document", no_ref(NOTE)),
        Arc::clone(&f.state),
        None,
        token,
    )
    .await;
    assert!(serde_json::to_value(resp).unwrap().get("error").is_some());
    f.ex.reset();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let r = call("knowledge_process_document", no_ref(NOTE), &f.state).await;
    assert_eq!(units(&r, "units_adopted"), 2, "{r}");
}

#[tokio::test]
async fn changed_extraction_model_forces_re_extraction() {
    let f = fx();
    partial(&f, NOTE, 3).await;
    f.ex.reset();
    f.ex.set_identity(Some("script:v2"));
    let r = ingest(&f, NOTE).await;
    assert_eq!(units(&r, "units_adopted"), 0, "{r}");
    assert_eq!(units(&r, "units_reclaimed"), 3, "{r}");
    assert_eq!(units(&r, "extraction_calls"), 5, "{r}");
}

/// An extractor that cannot name its model writes no fingerprint, so nothing is adopted — and the
/// abandoned rows are still reclaimed when the document commits.
#[tokio::test]
async fn an_extractor_without_an_identity_never_adopts() {
    let f = fx();
    f.ex.set_identity(None);
    partial(&f, NOTE, 3).await;
    let (pending, _) = pending_and_committed(&f.db);
    assert_eq!(pending.len(), 3);
    assert!(pending.iter().all(|e| e.extraction_fingerprint.is_none()));
    f.ex.reset();
    let r = ingest(&f, NOTE).await;
    assert_eq!(units(&r, "units_adopted"), 0, "{r}");
    assert_eq!(units(&r, "units_reclaimed"), 3, "{r}");
    assert_eq!(counts(&f.state).await, {
        let c = fx();
        c.ex.set_identity(None);
        ingest(&c, NOTE).await;
        counts(&c.state).await
    });
}

/// The ontology in force is part of the key, including "none" ↔ "some".
#[tokio::test]
async fn changed_ontology_forces_re_extraction() {
    for (before, after) in [
        (None, Some(false)),
        (Some(false), None),
        (Some(false), Some(true)),
    ] {
        let f = fx_with(before.map(ontology));
        partial(&f, NOTE, 3).await;
        f.ex.reset();
        let state2 = make_state(
            Arc::clone(&f.db),
            None,
            Arc::clone(&f.ex),
            after.map(ontology),
        );
        let r = ingest_in(&state2, DOC, NOTE).await;
        assert_eq!(
            units(&r, "units_adopted"),
            0,
            "ontology {before:?} -> {after:?}: {r}"
        );
        assert_eq!(units(&r, "units_reclaimed"), 3, "{r}");
    }
    // The same ontology, reloaded into a new state, is adopted.
    let f = fx_with(Some(ontology(false)));
    partial(&f, NOTE, 3).await;
    f.ex.reset();
    let state2 = make_state(
        Arc::clone(&f.db),
        None,
        Arc::clone(&f.ex),
        Some(ontology(false)),
    );
    let r = ingest_in(&state2, DOC, NOTE).await;
    assert_eq!(units(&r, "units_adopted"), 3, "{r}");
}

/// A pending row with no recorded fingerprint (an earlier release) is never adopted, even when its
/// text and chunk hash match, but it is reclaimed.
#[tokio::test]
async fn pending_row_without_fingerprint_is_never_adopted_but_is_reclaimed() {
    let f = fx();
    let preview = call(
        "knowledge_preview_chunks",
        json!({"content": NOTE}),
        &f.state,
    )
    .await;
    let chunk = &preview["chunks"][0];
    let unit = &chunk["units"][0];
    let text = &NOTE[unit["byte_start"].as_u64().unwrap() as usize
        ..unit["byte_end"].as_u64().unwrap() as usize];
    // It matches DOC's first unit in every respect but the fingerprint.
    let legacy = write_legacy_pending(&f.db, text, chunk["content_hash"].as_str().unwrap());
    let (before, _) = pending_and_committed(&f.db);
    assert_eq!(before.len(), 1);
    let r = ingest(&f, NOTE).await;
    assert_eq!(units(&r, "units_adopted"), 0, "{r}");
    assert_eq!(units(&r, "units_reclaimed"), 1, "{r}");
    let (pending, committed) = pending_and_committed(&f.db);
    assert!(pending.is_empty());
    assert!(
        committed.iter().all(|e| e.uuid != legacy),
        "the legacy pending row is gone"
    );
}

// ── Candidate selection ─────────────────────────────────────────────────────

/// Two abandoned attempts hold a pending row for the same unit (the second ran under another
/// model, so it could not adopt the first's): the retry adopts the most recent attempt's and
/// reclaims the older attempt's.
#[tokio::test]
async fn the_most_recent_attempt_is_adopted_and_older_ones_reclaimed() {
    let f = fx();
    partial(&f, NOTE, 2).await;
    let (first, _) = pending_and_committed(&f.db);
    let first: BTreeSet<String> = first.into_iter().map(|e| e.uuid).collect();
    assert_eq!(first.len(), 2);
    tokio::time::sleep(Duration::from_millis(1100)).await;

    f.ex.set_identity(Some("script:v2"));
    partial(&f, NOTE, 2).await;
    let (both, _) = pending_and_committed(&f.db);
    let second: BTreeSet<String> = both
        .into_iter()
        .map(|e| e.uuid)
        .filter(|u| !first.contains(u))
        .collect();
    assert_eq!(
        second.len(),
        2,
        "the second attempt could not adopt the first's rows"
    );

    f.ex.reset();
    let r = ingest(&f, NOTE).await;
    assert_eq!(units(&r, "units_adopted"), 2, "{r}");
    assert_eq!(units(&r, "units_reclaimed"), 2, "{r}");
    assert_eq!(units(&r, "extraction_calls"), 3, "{r}");
    let (pending, committed) = pending_and_committed(&f.db);
    assert!(pending.is_empty());
    let live: BTreeSet<String> = committed.into_iter().map(|e| e.uuid).collect();
    assert!(
        second.is_subset(&live),
        "the most recent attempt's rows were adopted"
    );
    assert!(
        first.is_disjoint(&live),
        "the older attempt's rows were reclaimed"
    );
}

/// A moved unit (same text and context, new byte offsets because an earlier unit grew) is adopted
/// and re-stamped to its new span. (Adding a heading would change every unit's document map, and
/// with it every context, so the earlier unit grows instead.)
#[tokio::test]
async fn an_adopted_unit_is_restamped_to_its_new_span() {
    let f = fx();
    partial(&f, NOTE, 3).await;
    let moved = NOTE.replace("We need a cache.", "We need a cache, and a lot more words.");
    f.ex.reset();
    let r = ingest(&f, &moved).await;
    assert_eq!(units(&r, "units_adopted"), 2, "{r}");
    assert_eq!(units(&r, "units_reclaimed"), 1, "{r}");
    let (pending, committed) = pending_and_committed(&f.db);
    assert!(pending.is_empty());
    assert_eq!(committed.len(), 5);
    for e in committed {
        let (s, t) = (e.byte_start.unwrap() as usize, e.byte_end.unwrap() as usize);
        assert_eq!(
            &moved[s..t],
            e.content,
            "span of {:?} slices the committed document",
            e.name
        );
    }
}

/// An edit that is later reverted: units identical in two documents each consume one candidate;
/// repeated identical units never share one.
#[tokio::test]
async fn repeated_identical_units_each_consume_a_distinct_candidate() {
    let doc =
        "# Repeats\n\n## A\n\nSame sentence.\n\n## B\n\nSame sentence.\n\n## C\n\nSame sentence.\n";
    let f = fx();
    partial(&f, doc, 2).await;
    f.ex.reset();
    let r = ingest(&f, doc).await;
    // Contexts differ per section (heading path), so nothing is shared across units anyway; the
    // two finished units are adopted once each, never twice.
    assert_eq!(units(&r, "units_adopted"), 2, "{r}");
    let (pending, committed) = pending_and_committed(&f.db);
    assert!(pending.is_empty());
    let uuids: BTreeSet<&str> = committed.iter().map(|e| e.uuid.as_str()).collect();
    assert_eq!(uuids.len(), committed.len());
}

// ── Orphans ─────────────────────────────────────────────────────────────────

/// Reclaiming an abandoned unit never deletes an entity an adopted unit still mentions: the
/// shared entity survives, and the adopted edge keeps its endpoints.
#[tokio::test]
async fn reclaim_keeps_entities_an_adopted_unit_still_uses() {
    let f = fx();
    partial(&f, NOTE, 3).await;
    f.ex.reset();
    let edited = NOTE.replace("We need a cache.", "We need a fast cache.");
    let r = ingest(&f, &edited).await;
    assert_eq!(units(&r, "units_reclaimed"), 1, "{r}");
    let clean = fx();
    ingest(&clean, &edited).await;
    assert_eq!(counts(&f.state).await, counts(&clean.state).await);
    assert_eq!(believed(&f.state).await, believed(&clean.state).await);
}

// ── Progress counters ───────────────────────────────────────────────────────

/// The `chunked` progress frame excludes adopted units from `units_to_extract` and reports them.
#[tokio::test]
async fn chunked_frame_reports_adopted_and_to_extract() {
    let f = fx();
    partial(&f, NOTE, 2).await;
    f.ex.reset();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let resp = handlers::dispatch(
        request(
            "knowledge_process_document",
            json!({ "extraction_concurrency": 1,
                "doc_id": DOC, "group_id": G, "content": NOTE, "title": "Design note",
                "source_path": "notes/design.md", "reference_time": "2026-11-01T00:00:00Z",
                "_progress_token": "t",
            }),
        ),
        Arc::clone(&f.state),
        Some(tx),
    )
    .await;
    assert!(serde_json::to_value(resp).unwrap().get("error").is_none());
    let mut chunked = None;
    while let Ok(ev) = rx.try_recv() {
        if ev["phase"] == "chunked" {
            chunked = Some(ev);
        }
    }
    let ev = chunked.expect("a chunked frame");
    assert_eq!(ev["units_adopted"], 2, "{ev}");
    assert_eq!(ev["units_to_extract"], 3, "{ev}");
}

/// AC2 and SC-008, with real deadlines: every attempt reports `units_done` and `units_remaining`
/// in its `-32006` data, `units_done` strictly grows from attempt to attempt, the document finally
/// commits, and no unit an earlier attempt wrote is extracted again.
///
/// A real deadline usually fires while an extractor call is in flight. That call is not
/// interrupted (ADR-0914, "known late notice"): it returns, and the next cancellation point drops
/// the unit before its episode is written, so the next attempt extracts it again. Each timed-out
/// attempt can therefore waste at most one extraction, and the bound below allows exactly that.
/// The exact "each unit extracted once" guarantee is pinned by the deterministic `abort_at` tests,
/// where the cut point is controlled.
#[tokio::test]
async fn retries_under_a_real_deadline_converge_with_growing_units_done() {
    let sections: String = (1..=8)
        .map(|i| format!("## Section {i}\n\nFact number {i} about the system.\n\n"))
        .collect();
    let doc = format!("# Big note\n\n{sections}");
    let f = fx();
    f.ex.delay_ms.store(120, Ordering::SeqCst);

    let mut last_done: Option<u64> = None;
    let mut total: Option<u64> = None;
    let mut committed = None;
    let mut partial_attempts = 0usize;
    for attempt in 0..10 {
        let mut params = doc_params(DOC, &doc);
        params["deadline_ms"] = json!(500);
        let v = try_call("knowledge_process_document", params, &f.state).await;
        if let Some(result) = v.get("result") {
            committed = Some(result.clone());
            break;
        }
        assert_eq!(v["error"]["code"], -32006, "attempt {attempt}: {v}");
        let data = &v["error"]["data"];
        assert_eq!(data["partial"], true, "{v}");
        let done = data["units_done"].as_u64().expect("units_done");
        let remaining = data["units_remaining"].as_u64().expect("units_remaining");
        let total = *total.get_or_insert(done + remaining);
        assert_eq!(
            done + remaining,
            total,
            "units_done + units_remaining is fixed: {v}"
        );
        if let Some(prev) = last_done {
            assert!(
                done > prev,
                "attempt {attempt} made no progress: {done} <= {prev}"
            );
        }
        last_done = Some(done);
        partial_attempts += 1;
    }
    let result = committed.expect("the document must commit within the retries");
    assert_eq!(result["status"], "committed");
    assert!(last_done.is_some(), "the first attempt was partial");
    let total = total.expect("a partial attempt") as usize;
    // At most one wasted (in-flight, dropped) extraction per timed-out attempt. Re-extracting
    // units an earlier attempt had written would exceed this bound by far.
    let completed = f.ex.completed();
    assert!(
        completed.len() <= total + partial_attempts,
        "{} extractions for {total} units over {partial_attempts} partial attempts: a retry \
         re-extracted units an earlier attempt wrote",
        completed.len()
    );
    // Every unit was extracted at least once.
    let distinct: std::collections::HashSet<&String> = completed.iter().collect();
    assert_eq!(distinct.len(), total, "every unit extracted at least once");
    let (pending, committed_rows) = pending_and_committed(&f.db);
    assert!(pending.is_empty());
    assert_eq!(committed_rows.len(), total);
}

// ── US4 / AC6: WAL ──────────────────────────────────────────────────────────

fn snapshot(db: &Db) -> Vec<String> {
    let conn = db.connect().unwrap();
    let eps = conn.retrieve_episodes_page(None, 1000, None, None).unwrap();
    let ids: Vec<String> = eps.iter().map(|(e, _)| e.uuid.clone()).collect();
    let sup = conn.get_episode_supersession(&ids).unwrap();
    let mut rows: Vec<String> = eps
        .iter()
        .map(|(e, _)| {
            let s = &sup[&e.uuid];
            format!(
                "{} {} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?}",
                e.uuid,
                e.name,
                e.revision_id,
                s.revision_committed_at_us,
                e.byte_start,
                e.byte_end,
                e.heading_path,
                e.chunk_hash,
                s.superseded_at_us,
                e.source_description,
                e.extraction_fingerprint
            )
        })
        .collect();
    rows.sort();
    rows
}

async fn replayed(source: &Path) -> (Arc<AppState>, Arc<Db>, TempDir) {
    let dir = TempDir::new().unwrap();
    let db = Arc::new(Db::open(dir.path().join("r.db").to_str().unwrap()).unwrap());
    {
        let conn = db.connect().unwrap();
        conn.init_schema(DIM).unwrap();
        WalReplayer::new(source)
            .replay(&conn, lcg_core::zero_vector_embed_fn(DIM), DIM)
            .unwrap();
    }
    let state = make_state(Arc::clone(&db), None, Arc::new(Ex::new()), None);
    (state, db, dir)
}

/// AC6a: an abandoned attempt, then an adopting commit that also reclaims — a rebuild from the WAL
/// reproduces the live graph (episodes, stamps, counts, belief), and so does a dump.
#[tokio::test]
async fn wal_rebuild_reproduces_an_adopting_and_reclaiming_commit() {
    let f = fx();
    partial(&f, NOTE, 3).await;
    f.ex.reset();
    let edited = NOTE.replace("We need a cache.", "We need a fast cache.");
    let r = ingest(&f, &edited).await;
    assert_eq!(units(&r, "units_adopted"), 2, "{r}");
    assert_eq!(units(&r, "units_reclaimed"), 1, "{r}");
    let snap = snapshot(&f.db);
    let counts_live = counts(&f.state).await;
    let facts = believed(&f.state).await;

    let (s2, db2, _d2) = replayed(f.wal.path()).await;
    assert_eq!(snapshot(&db2), snap);
    assert_eq!(counts(&s2).await, counts_live);
    assert_eq!(believed(&s2).await, facts);

    let out = TempDir::new().unwrap();
    let target = out.path().join("dump");
    let d = call(
        "knowledge_dump_wal",
        json!({"target_dir": target.to_str().unwrap()}),
        &f.state,
    )
    .await;
    assert_eq!(d["success"], true, "{d}");
    let (s3, db3, _d3) = replayed(&target).await;
    assert_eq!(snapshot(&db3), snap);
    assert_eq!(counts(&s3).await, counts_live);
    assert_eq!(believed(&s3).await, facts);
}

/// AC6b: the abandoned attempt alone replays as pending rows — nothing believed, nothing lost.
#[tokio::test]
async fn wal_rebuild_after_a_crash_before_the_commit_keeps_the_pending_rows() {
    let f = fx();
    partial(&f, NOTE, 3).await;
    let snap = snapshot(&f.db);
    let counts_live = counts(&f.state).await;
    let (s2, db2, _d2) = replayed(f.wal.path()).await;
    assert_eq!(snapshot(&db2), snap);
    assert_eq!(counts(&s2).await, counts_live);
    assert!(
        believed(&s2).await.is_empty(),
        "pending rows are not believed"
    );
    let (pending, committed) = pending_and_committed(&db2);
    assert_eq!((pending.len(), committed.len()), (3, 0));
    assert!(pending.iter().all(|e| e.extraction_fingerprint.is_some()));
    // And the rebuilt graph resumes: the retry adopts the replayed rows.
    let ex = Arc::new(Ex::new());
    let s3 = make_state(Arc::clone(&db2), None, Arc::clone(&ex), None);
    let r = ingest_in(&s3, DOC, NOTE).await;
    assert_eq!(units(&r, "units_adopted"), 3, "{r}");
    assert_eq!(ex.completed_count(), 2);
}

/// Copies `src` to a fresh directory, truncating the WAL right before the first line for which
/// `cut` returns true (and dropping every later file).
fn truncated_wal(src: &Path, cut: impl Fn(&Value) -> bool) -> TempDir {
    let out = TempDir::new().unwrap();
    let mut files: Vec<PathBuf> = std::fs::read_dir(src)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    let mut cutting = false;
    for f in files {
        let name = f.file_name().unwrap().to_owned();
        if f.extension().and_then(|x| x.to_str()) != Some("jsonl") {
            if f.is_file() {
                std::fs::copy(&f, out.path().join(&name)).unwrap();
            }
            continue;
        }
        if cutting {
            continue;
        }
        let mut kept = String::new();
        for line in std::fs::read_to_string(&f).unwrap().lines() {
            let v: Value = serde_json::from_str(line).unwrap();
            if cut(&v) {
                cutting = true;
                break;
            }
            kept.push_str(line);
            kept.push('\n');
        }
        std::fs::write(out.path().join(&name), kept).unwrap();
    }
    out
}

fn cypher(v: &Value) -> &str {
    v["cypher"].as_str().unwrap_or("")
}

/// A torn tail inside the adopting commit leaves only recoverable states. For every statement of
/// the commit step, a log cut right before it replays to a graph whose believed facts are the
/// previous revision's (nothing half-applied is believed), and resubmitting the document
/// converges: a cut before the commit stamp commits the revision (adopting what the earlier,
/// abandoned attempt wrote), and a cut after it leaves the revision committed with at worst
/// un-reclaimed pending rows, which the document's next commit reclaims.
#[tokio::test]
async fn a_torn_commit_tail_self_heals_on_the_next_ingest() {
    let edited = NOTE.replace("We need a cache.", "We need a fast cache.");
    let edited_again = NOTE.replace("We need a cache.", "We need a faster cache.");
    let clean = fx();
    ingest(&clean, &edited).await;
    let clean_counts = counts(&clean.state).await;
    let clean_facts = believed(&clean.state).await;

    // The commit step's statements, in order, told apart by their cypher text; `true` marks the
    // ones after the commit stamp.
    let markers: [(&str, bool); 4] = [
        ("MERGE (r:DocRevision", false),
        ("ep.chunk_id = $name", false), // adopted re-stamp
        (
            "SET ep.revision_committed_at = $revision_committed_at",
            false,
        ),
        ("DETACH DELETE ep", true), // reclaim
    ];
    for (marker, after_stamp) in markers {
        let f = fx();
        partial(&f, NOTE, 3).await;
        f.ex.reset();
        ingest(&f, &edited).await;
        let seen = AtomicBool::new(false);
        let wal = truncated_wal(f.wal.path(), |v| {
            let c = cypher(v);
            // The abandoned attempt's own writes contain none of the markers, so the first hit is
            // the commit step's statement.
            c.contains(marker) && !seen.swap(true, Ordering::SeqCst)
        });
        assert!(
            seen.load(Ordering::SeqCst),
            "no WAL statement matched {marker:?}"
        );
        let (s2, db2, _d2) = replayed(wal.path()).await;
        assert_eq!(
            believed(&s2).await.is_empty(),
            !after_stamp,
            "cut before {marker:?}: nothing is believed until the commit stamp lands"
        );
        let ex = Arc::new(Ex::new());
        let s3 = make_state(Arc::clone(&db2), None, Arc::clone(&ex), None);
        let r = ingest_in(&s3, DOC, &edited).await;
        if after_stamp {
            // The log cut the reclaim: the revision itself had committed.
            assert_eq!(r["status"], "unchanged", "cut before {marker:?}: {r}");
            let (pending, _) = pending_and_committed(&db2);
            assert_eq!(pending.len(), 1, "the un-reclaimed row is still pending");
            assert_eq!(believed(&s3).await, clean_facts);
            // The document's next commit reclaims it.
            ingest_in(&s3, DOC, &edited_again).await;
            let (pending, _) = pending_and_committed(&db2);
            assert!(
                pending.is_empty(),
                "cut before {marker:?}: next commit reclaims"
            );
        } else {
            assert_eq!(r["status"], "committed", "cut before {marker:?}: {r}");
            let (pending, _) = pending_and_committed(&db2);
            assert!(
                pending.is_empty(),
                "cut before {marker:?}: pending rows remain"
            );
            assert_eq!(counts(&s3).await, clean_counts, "cut before {marker:?}");
            assert_eq!(believed(&s3).await, clean_facts, "cut before {marker:?}");
        }
    }
}

// ── Misc ────────────────────────────────────────────────────────────────────

/// Pending rows of another group or another document are neither adopted nor reclaimed.
#[tokio::test]
async fn other_documents_pending_rows_are_left_alone() {
    let f = fx();
    // A cancelled attempt of another document.
    let token = CancellationToken::new();
    *f.ex.token.lock().unwrap() = Some(token.clone());
    f.ex.abort_at.store(3, Ordering::SeqCst);
    let _ = handlers::dispatch_cancellable(
        request("knowledge_process_document", doc_params("other-doc", NOTE)),
        Arc::clone(&f.state),
        None,
        token,
    )
    .await;
    f.ex.reset();
    let (before, _) = pending_and_committed(&f.db);
    assert_eq!(before.len(), 2);
    let r = ingest(&f, NOTE).await;
    assert_eq!(units(&r, "units_adopted"), 0, "{r}");
    assert_eq!(units(&r, "units_reclaimed"), 0, "{r}");
    let (after, _) = pending_and_committed(&f.db);
    let mut a: Vec<String> = before.iter().map(|e| e.uuid.clone()).collect();
    let mut b: Vec<String> = after.iter().map(|e| e.uuid.clone()).collect();
    a.sort();
    b.sort();
    assert_eq!(a, b, "the other document's pending rows are untouched");
}
