//! Issue #1006 / ADR-1006: parallel extraction with in-order commit.
//!
//! The claim under test is that the graph does not change: ingesting an ordered list through
//! `knowledge_process_batch` at N = 4 or 8 builds exactly the graph that N = 1 builds, and one
//! document's units extracted at N = 4 build the graph N = 1 builds. Extraction latency is
//! injected so that later items finish first, which is what would expose an ordering bug.
//!
//! * Offline equivalence (FR-016): record a cassette serially through `knowledge_process_chunk`,
//!   replay it through the batch method at N = 1, 4 and 8 with **zero cassette misses of any
//!   kind** (`MissCounters`) and a [`GraphSnapshot`] equal to the serial one. The corpus has a
//!   cross-note `[[note-0]]` citation (the citation filter reads committed state), an off-list edge
//!   endpoint naming a stored entity (the salvage probe does too), and an entity shared by several
//!   notes (summary consolidation, whose cassette key hashes the committed summary).
//! * Within a document (FR-017): the same graph at N = 1 and N = 4, a deadline test showing a
//!   document that needs several calls at N = 1 finishes in one at N = 4, a deadline that discards
//!   finished-but-uncommitted extractions, cancellation, and failure attribution.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arc_swap::ArcSwapOption;
use futures::future::BoxFuture;
use lcg_core::{
    app_state::{AppState, OntologyDriftState},
    cassette::{CassetteWriter, RecordingExtractor, ReplayingExtractor},
    db::Db,
    dedup_adapter::PassthroughDedupAdapter,
    dedup_judge::{DedupVerdict, DuplicatePair},
    document::{process_document, DocumentRequest},
    embedder::MockEmbedder,
    extractor::{ExtractOptions, Extractor},
    graph_fingerprint::GraphSnapshot,
    handlers,
    ipc::IpcRequest,
    ontology::{compute_ancestor_map, EntityTypeDef, Ontology, OntologyMode, RelationTypeDef},
    telemetry::{NoopSink, TelemetrySink},
    types::{ExtractedEdge, ExtractedEntity, ExtractionOutcome, ExtractionResult},
    Error,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

const DIM: usize = 8;
const G: &str = "grp";
const REF_TIME: &str = "2026-01-01T00:00:00Z";

// ── Fixture state ───────────────────────────────────────────────────────────

fn etype(name: &str, short_name_resolution: bool) -> EntityTypeDef {
    EntityTypeDef {
        name: name.to_string(),
        description: None,
        parent: None,
        identity: false,
        extract: true,
        short_name_resolution,
    }
}

fn ontology() -> Ontology {
    let entity_types = vec![
        etype("Person", true),
        etype("Organization", false),
        etype("Thing", false),
    ];
    let ancestor_map = compute_ancestor_map(&entity_types);
    Ontology {
        mode: OntologyMode::Open,
        entity_types,
        relation_types: vec![RelationTypeDef {
            name: "KNOWS".to_string(),
            description: None,
            source_types: vec![],
            target_types: vec![],
            inverse_aliases: vec![],
            symmetric: false,
            aliases: vec![],
            keywords: vec![],
            extract: true,
            literal_object: false,
            literal_target: false,
        }],
        ancestor_map,
    }
}

pub(crate) fn make_state(extractor: Arc<dyn Extractor>) -> (Arc<AppState>, TempDir) {
    let dir = TempDir::new().unwrap();
    let db = Arc::new(Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap());
    db.connect().unwrap().init_schema(DIM).unwrap();
    let sink: Arc<dyn TelemetrySink> = Arc::new(NoopSink);
    let state = Arc::new(AppState {
        db: ArcSwapOption::from(Some(db)),
        degraded_reason: Arc::new(Mutex::new(None)),
        embedder: Arc::new(MockEmbedder::new(DIM)),
        extractor,
        dedup: Arc::new(PassthroughDedupAdapter),
        write_lock: Arc::new(RwLock::new(())),
        sink,
        db_path: "test.db".to_string(),
        wal_root: None,
        wal_max_events_per_file: 10_000,
        wal_max_bytes_per_file: 5 * 1024 * 1024,
        embedding_model: "test".to_string(),
        wal_writers: Arc::new(Mutex::new(HashMap::new())),
        active_writes: Arc::new(AtomicUsize::new(0)),
        rebuild_jobs: Arc::new(Mutex::new(HashMap::new())),
        ingest_jobs: Default::default(),
        workspace_root: None,
        indices_built: Arc::new(AtomicBool::new(false)),
        cancel_token: CancellationToken::new(),
        cancelled_chunks: Arc::new(AtomicUsize::new(0)),
        ontology: Some(Arc::new(ontology())),
        ontology_drift: Arc::new(Mutex::new(OntologyDriftState::default())),
        group_ontologies: Arc::new(Mutex::new(HashMap::new())),
        search_stages: Default::default(),
        chunk_inflight: Default::default(),
        embedding_cache: Arc::new(lcg_core::EmbeddingCache::new()),
    });
    (state, dir)
}

async fn call(state: &Arc<AppState>, method: &str, params: Value) -> Value {
    let req = IpcRequest {
        jsonrpc: "2.0".to_string(),
        id: json!(1),
        method: method.to_string(),
        params,
    };
    serde_json::to_value(handlers::dispatch(req, Arc::clone(state), None).await).unwrap()
}

pub(crate) async fn ok(state: &Arc<AppState>, method: &str, params: Value) -> Value {
    let v = call(state, method, params).await;
    assert!(v.get("error").is_none(), "{method} errored: {v}");
    v["result"].clone()
}

pub(crate) async fn snapshot(state: &Arc<AppState>) -> GraphSnapshot {
    let nodes = ok(
        state,
        "knowledge_get_nodes_by_group",
        json!({"group_ids": [G]}),
    )
    .await;
    let edges = ok(
        state,
        "knowledge_get_edges_by_group",
        json!({"group_ids": [G]}),
    )
    .await;
    let episodes = ok(
        state,
        "knowledge_get_episodes",
        json!({"group_id": G, "last_n": 500}),
    )
    .await;
    GraphSnapshot::from_reads(&nodes, &edges, &episodes).unwrap()
}

// ── The extractor: content-deterministic, with a per-body latency ───────────

fn ent(name: &str, ty: &str, summary: &str) -> ExtractedEntity {
    ExtractedEntity {
        name: name.to_string(),
        entity_type: ty.to_string(),
        summary: summary.to_string(),
        original_entity_type: None,
    }
}

fn edge(src: &str, dst: &str, fact: &str) -> ExtractedEdge {
    ExtractedEdge {
        source_name: src.to_string(),
        target_name: dst.to_string(),
        fact: fact.to_string(),
        relation_type: Some("KNOWS".to_string()),
        ..Default::default()
    }
}

/// What the "model" extracts from `body`, by content only.
pub(crate) fn script(body: &str) -> ExtractionResult {
    let (entities, edges) = if body.contains("founded Acme") {
        (
            vec![
                ent("Dana Whitfield", "Person", "Dana Whitfield founded Acme."),
                ent("Acme Corp", "Organization", "Acme Corp, founded by Dana."),
            ],
            vec![edge(
                "Dana Whitfield",
                "Acme Corp",
                "Dana Whitfield founded Acme Corp",
            )],
        )
    } else if body.contains("met Bob") {
        (
            vec![
                ent("Dana", "Person", "Dana met Bob."),
                ent("Bob Stone", "Person", "Bob Stone met Dana."),
                // The cited note's own id: dropped by the citation filter once note-0 is ingested.
                ent("note-0", "Thing", "a note"),
            ],
            vec![
                edge("Dana", "Bob Stone", "Dana met Bob Stone"),
                edge("Bob Stone", "note-0", "Bob cites note-0"),
            ],
        )
    } else if body.contains("hired Eve") {
        (
            vec![
                ent("Acme Corp", "Organization", "Acme Corp hires."),
                ent("Eve", "Person", "Eve joined Acme."),
            ],
            vec![edge("Acme Corp", "Eve", "Acme Corp hired Eve")],
        )
    } else if body.contains("works with Zed") {
        // Dana Whitfield is not in this extraction's entity list: an off-list endpoint that the
        // salvage probe resolves against the stored entity.
        (
            vec![ent("Zed", "Person", "Zed works with Dana.")],
            vec![edge(
                "Dana Whitfield",
                "Zed",
                "Dana Whitfield works with Zed",
            )],
        )
    } else if body.contains("Zed also knows") {
        (
            vec![
                ent("Zed", "Person", "Zed knows Eve."),
                ent("Eve", "Person", "Eve is known by Zed."),
            ],
            vec![edge("Zed", "Eve", "Zed knows Eve")],
        )
    } else if body.contains("Acme grew") {
        (
            vec![ent("Acme Corp", "Organization", "Acme Corp grew.")],
            vec![],
        )
    } else {
        (vec![], vec![])
    };
    ExtractionResult { entities, edges }
}

/// Peak concurrent extractions and the order they finished in.
#[derive(Default)]
struct Trace {
    inflight: AtomicUsize,
    peak: AtomicUsize,
    finished: Mutex<Vec<String>>,
}

impl Trace {
    fn enter(&self) {
        let n = self.inflight.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(n, Ordering::SeqCst);
    }
    fn exit(&self, body: &str) {
        self.inflight.fetch_sub(1, Ordering::SeqCst);
        self.finished.lock().unwrap().push(body.to_string());
    }
    fn peak(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }
}

/// Latency by position in `order` (a substring of the body per item): the earlier an item is in
/// the list the longer it takes, so with several in flight the last finishes first.
fn latency_ms(body: &str, order: &[&str], step: u64) -> u64 {
    match order.iter().position(|k| body.contains(k)) {
        Some(i) => step * (order.len() - i) as u64,
        None => 0,
    }
}

const CHUNK_ORDER: [&str; 6] = [
    "founded Acme",
    "met Bob",
    "hired Eve",
    "works with Zed",
    "Zed also knows",
    "Acme grew",
];

struct Stub {
    trace: Arc<Trace>,
    step_ms: u64,
}

impl Extractor for Stub {
    fn extract<'a>(
        &'a self,
        opts: ExtractOptions<'a>,
    ) -> BoxFuture<'a, Result<ExtractionOutcome, Error>> {
        let body = opts.episode_body.to_string();
        Box::pin(async move {
            self.trace.enter();
            tokio::time::sleep(Duration::from_millis(latency_ms(
                &body,
                &CHUNK_ORDER,
                self.step_ms,
            )))
            .await;
            self.trace.exit(&body);
            if body.contains("BOOM") {
                return Err(Error::Ipc("extractor exploded".to_string()));
            }
            Ok(script(&body).into())
        })
    }
    fn classify_entities<'a>(
        &'a self,
        entities: &'a [(&'a str, &'a str)],
        _a: Option<&'a [String]>,
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        Box::pin(async move { Ok(vec![String::new(); entities.len()]) })
    }
    fn classify_relations<'a>(
        &'a self,
        edges: &'a [(&'a str, &'a str)],
        _a: &'a [(String, Option<String>)],
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        Box::pin(async move { Ok(vec![String::new(); edges.len()]) })
    }
    /// Order-sensitive on purpose: the result embeds the committed summary, so the cassette key
    /// of a consolidation depends on what was committed before it.
    fn consolidate_summary<'a>(
        &'a self,
        _n: &'a str,
        existing: &'a str,
        incoming: &'a str,
    ) -> BoxFuture<'a, Result<String, Error>> {
        Box::pin(async move { Ok(format!("{existing} | {incoming}")) })
    }
}

/// Replays a cassette with the same per-body latency, tracing concurrency. Misses are counted by
/// the inner [`ReplayingExtractor`].
struct DelayedReplay {
    inner: Arc<ReplayingExtractor>,
    trace: Arc<Trace>,
    step_ms: u64,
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
        let body = opts.episode_body.to_string();
        Box::pin(async move {
            self.trace.enter();
            tokio::time::sleep(Duration::from_millis(latency_ms(
                &body,
                &CHUNK_ORDER,
                self.step_ms,
            )))
            .await;
            self.trace.exit(&body);
            self.inner.extract(opts).await
        })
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
        self.inner.consolidate_summary(n, e, i)
    }
    fn judge_duplicates<'a>(
        &'a self,
        p: &'a [DuplicatePair],
    ) -> BoxFuture<'a, Result<Vec<DedupVerdict>, Error>> {
        self.inner.judge_duplicates(p)
    }
}

// ── Batch corpus ────────────────────────────────────────────────────────────

/// `(chunk_id, source_file, doc_id, text)`.
pub(crate) fn corpus() -> Vec<(&'static str, &'static str, &'static str, &'static str)> {
    vec![
        (
            "note-0#0",
            "notes/note-0.md",
            "note-0",
            "Dana Whitfield founded Acme Corp.",
        ),
        (
            "note-1#0",
            "notes/note-1.md",
            "note-1",
            "Dana met Bob Stone. Sources: [[note-0]]",
        ),
        (
            "note-2#0",
            "notes/note-2.md",
            "note-2",
            "Acme Corp hired Eve.",
        ),
        (
            "note-3#0",
            "notes/note-3.md",
            "note-3",
            "Dana Whitfield works with Zed.",
        ),
        (
            "note-3#1",
            "notes/note-3.md",
            "note-3",
            "Zed also knows Eve.",
        ),
        ("note-4#0", "notes/note-4.md", "note-4", "Acme grew."),
    ]
}

pub(crate) fn chunk_params(c: &(&str, &str, &str, &str)) -> Value {
    json!({
        "chunk_id": c.0, "source_file": c.1, "doc_id": c.2, "chunk_text": c.3,
        "group_id": G, "reference_time": REF_TIME,
    })
}

pub(crate) fn batch_params(items: &[Value], n: usize) -> Value {
    json!({
        "items": items.iter().map(|p| json!({"kind": "chunk", "params": p})).collect::<Vec<_>>(),
        "extraction_concurrency": n,
    })
}

/// Records the corpus serially through `knowledge_process_chunk`: the N = 1 graph and its cassette.
async fn record_serial(cassette: &std::path::Path) -> GraphSnapshot {
    let writer = Arc::new(CassetteWriter::open(cassette).unwrap());
    let rec = RecordingExtractor::new(
        Arc::new(Stub {
            trace: Default::default(),
            step_ms: 0,
        }),
        "test",
        "stub",
        writer,
    );
    let (state, _dir) = make_state(Arc::new(rec));
    for c in corpus() {
        ok(&state, "knowledge_process_chunk", chunk_params(&c)).await;
    }
    snapshot(&state).await
}

/// Replays the cassette through the batch method at `n`; returns the graph, the result, the
/// miss counters and the peak extraction concurrency.
async fn replay_batch(
    cassette: &std::path::Path,
    n: usize,
) -> (
    GraphSnapshot,
    Value,
    lcg_core::cassette::MissCounts,
    usize,
    Arc<Trace>,
) {
    let rex = Arc::new(ReplayingExtractor::load(cassette).unwrap());
    let trace: Arc<Trace> = Default::default();
    let replay = DelayedReplay {
        inner: Arc::clone(&rex),
        trace: Arc::clone(&trace),
        step_ms: 60,
    };
    let (state, _dir) = make_state(Arc::new(replay));
    let items: Vec<Value> = corpus().iter().map(chunk_params).collect();
    let result = ok(&state, "knowledge_process_batch", batch_params(&items, n)).await;
    let snap = snapshot(&state).await;
    let misses = rex.misses().snapshot();
    // The eval's machine-checked gate reads the same counts from `knowledge_status`.
    let status = ok(&state, "knowledge_status", json!({})).await;
    assert_eq!(
        status["cassette_misses"],
        serde_json::to_value(misses).unwrap(),
        "knowledge_status reports this state's replay misses: {status}"
    );
    (snap, result, misses, trace.peak(), trace)
}

#[tokio::test]
async fn batch_replay_at_n4_and_n8_equals_the_serial_graph_with_zero_misses() {
    let dir = TempDir::new().unwrap();
    let cassette = dir.path().join("serial.jsonl");
    let serial = record_serial(&cassette).await;

    // The fixture must exercise what it claims to: the citation entity was dropped, the salvaged
    // edge landed, and the shared entity exists once.
    assert!(
        !serial.entities.iter().any(|e| e.name == "note-0"),
        "citation filter dropped the cited note id"
    );
    assert!(
        serial
            .edges
            .iter()
            .any(|e| e.source == "Dana Whitfield" && e.target == "Zed"),
        "off-list endpoint was salvaged onto the stored entity: {:#?}",
        serial.edges
    );
    assert_eq!(
        serial
            .entities
            .iter()
            .filter(|e| e.name == "Acme Corp")
            .count(),
        1
    );
    assert!(
        serial
            .entities
            .iter()
            .any(|e| e.name == "Acme Corp" && e.summary.contains('|')),
        "the shared entity's summary was consolidated"
    );
    let (entities, edges, dups) = serial.summary_counts();
    assert!(entities >= 5 && edges >= 4 && dups == 0);

    for n in [1usize, 4, 8] {
        let (snap, result, misses, peak, _t) = replay_batch(&cassette, n).await;
        assert_eq!(result["success"], true, "N={n}: {result}");
        assert_eq!(
            misses.total, 0,
            "N={n}: cassette misses of any kind (including consolidate_summary and \
             judge_duplicates): {misses:?}"
        );
        if let Some(d) = serial.diff(&snap) {
            panic!("N={n}: graph differs from the N=1 graph:\n{d}");
        }
        assert_eq!(serial.fingerprint(), snap.fingerprint(), "N={n}");
        if n == 1 {
            assert_eq!(peak, 1, "N=1 is strictly serial");
        } else {
            assert!(peak >= 2, "N={n}: extractions overlapped (peak {peak})");
        }
    }
}

#[tokio::test]
async fn batch_extractions_finish_out_of_order_but_commit_in_list_order() {
    let dir = TempDir::new().unwrap();
    let cassette = dir.path().join("serial.jsonl");
    record_serial(&cassette).await;
    let (_snap, result, _m, _peak, trace) = replay_batch(&cassette, 6).await;
    let finished = trace.finished.lock().unwrap().clone();
    let first = &finished[0];
    assert!(
        !first.contains("founded Acme"),
        "the slowest (first) item must not finish first: {finished:?}"
    );
    // Items are reported in list order with every one `ok`.
    let items = result["items"].as_array().unwrap();
    assert_eq!(items.len(), 6);
    for (i, it) in items.iter().enumerate() {
        assert_eq!(it["index"], i);
        assert_eq!(it["status"], "ok", "{it}");
    }
}

#[tokio::test]
async fn a_failed_item_blocks_its_same_chunk_followers_but_not_unrelated_items() {
    let (state, _dir) = make_state(Arc::new(Stub {
        trace: Default::default(),
        step_ms: 20,
    }));
    let c = corpus();
    let mut boom = chunk_params(&c[2]);
    boom["chunk_text"] = json!("Acme Corp hired Eve. BOOM");
    // Same chunk_id as the failing item, behind it.
    let behind_same_chunk = chunk_params(&c[2]);
    // Same document (doc_id), different chunk: independent of the failed chunk.
    let mut same_doc_other_chunk = chunk_params(&c[2]);
    same_doc_other_chunk["chunk_id"] = json!("note-2#1");
    same_doc_other_chunk["chunk_text"] = json!("Acme grew.");
    let items = vec![
        chunk_params(&c[0]),
        boom,
        behind_same_chunk,
        chunk_params(&c[1]),
        same_doc_other_chunk,
    ];
    let r = ok(&state, "knowledge_process_batch", batch_params(&items, 4)).await;
    let st: Vec<&str> = r["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["status"].as_str().unwrap())
        .collect();
    assert_eq!(st, ["ok", "error", "blocked", "ok", "ok"], "{r}");
    assert_eq!(r["items"][2]["blocked_by_item"], 1);
    assert_eq!(r["success"], false);
    assert_eq!(r["counts"]["ok"], 3);
    // The blocked item wrote nothing: no episode exists for the failed chunk_id.
    let snap = snapshot(&state).await;
    assert!(
        !snap.episodes.iter().any(|e| e.name == "note-2#0"),
        "{:#?}",
        snap.episodes
    );
}

#[tokio::test]
async fn invalid_items_are_reported_per_item() {
    let (state, _dir) = make_state(Arc::new(Stub {
        trace: Default::default(),
        step_ms: 0,
    }));
    let c = corpus();
    let items = vec![
        json!({"kind": "chunk", "params": chunk_params(&c[0])}),
        json!({"kind": "sticker", "params": {}}),
        json!({"kind": "chunk", "params": {"chunk_id": "x"}}),
        json!({"kind": "document", "params": {"doc_id": "d", "content": "# T\n\nbody\n", "deadline_ms": 5}}),
    ];
    let r = ok(
        &state,
        "knowledge_process_batch",
        json!({"items": items, "extraction_concurrency": 2}),
    )
    .await;
    let st: Vec<&str> = r["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["status"].as_str().unwrap())
        .collect();
    assert_eq!(st, ["ok", "error", "error", "error"], "{r}");
    assert!(r["items"][3]["error"]["message"]
        .as_str()
        .unwrap()
        .contains("deadline_ms"));
    // Request-level validation stays a JSON-RPC error.
    let v = call(&state, "knowledge_process_batch", json!({"items": []})).await;
    assert!(v.get("error").is_some(), "{v}");
}

#[tokio::test]
async fn a_batch_deadline_reports_the_interrupted_item_with_the_deadline_code() {
    // The first item's extraction takes 6 × 2 s, far past the 300 ms deadline, so the deadline
    // interrupts it mid-extraction and the rest never start.
    let (state, _dir) = make_state(Arc::new(Stub {
        trace: Default::default(),
        step_ms: 2_000,
    }));
    let items: Vec<Value> = corpus().iter().take(2).map(chunk_params).collect();
    let mut params = batch_params(&items, 1);
    params["deadline_ms"] = json!(300);
    let r = ok(&state, "knowledge_process_batch", params).await;
    assert_eq!(r["deadline_exceeded"], true, "{r}");
    assert_eq!(r["items"][0]["status"], "error", "{r}");
    // The code `knowledge_process_chunk` itself would return at a deadline, not `-32001`.
    assert_eq!(r["items"][0]["error"]["code"], -32006, "{r}");
    // ...with the same structured data, too.
    assert_eq!(
        r["items"][0]["error"]["data"]["reason"], "deadline_exceeded",
        "{r}"
    );
    assert_eq!(r["items"][1]["status"], "not_run", "{r}");
    assert!(snapshot(&state).await.episodes.is_empty());
}

// ── Within one document ─────────────────────────────────────────────────────

const SECTIONS: [&str; 6] = [
    "Dana Whitfield founded Acme Corp.",
    "Dana met Bob Stone.",
    "Acme Corp hired Eve.",
    "Dana Whitfield works with Zed.",
    "Zed also knows Eve.",
    "Acme grew.",
];

fn doc_content(n: usize) -> String {
    SECTIONS[..n]
        .iter()
        .enumerate()
        .map(|(i, s)| format!("## Section {i}\n\n{s}\n"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn doc_params(content: &str, n: Option<usize>, deadline_ms: Option<u64>) -> Value {
    let mut p = json!({
        "doc_id": "doc-1", "group_id": G, "content": content,
        "title": "Doc", "source_path": "notes/doc.md", "reference_time": REF_TIME,
    });
    if let Some(n) = n {
        p["extraction_concurrency"] = json!(n);
    }
    if let Some(d) = deadline_ms {
        p["deadline_ms"] = json!(d);
    }
    p
}

#[tokio::test]
async fn a_document_at_n4_builds_the_n1_graph() {
    let content = doc_content(6);
    let mut snaps = Vec::new();
    for n in [1usize, 4] {
        let trace: Arc<Trace> = Default::default();
        let (state, _dir) = make_state(Arc::new(DocStub {
            trace: Arc::clone(&trace),
            step_ms: 40,
            fail_on: None,
        }));
        let r = ok(
            &state,
            "knowledge_process_document",
            doc_params(&content, Some(n), None),
        )
        .await;
        assert_eq!(r["status"], "committed", "{r}");
        assert_eq!(r["extraction_calls"], 6);
        if n == 1 {
            assert_eq!(trace.peak(), 1, "N=1 extracts one unit at a time");
            let order: Vec<_> = trace.finished.lock().unwrap().clone();
            assert!(order[0].contains("founded Acme"), "document order at N=1");
        } else {
            assert!(trace.peak() >= 2, "N=4 overlapped extractions");
        }
        snaps.push(snapshot(&state).await);
    }
    if let Some(d) = snaps[0].diff(&snaps[1]) {
        panic!("N=4 document graph differs from N=1:\n{d}");
    }
    // The short name "Dana" (ADR-0973) resolved to the full name in a later section, at both N.
    assert!(
        !snaps[1].entities.iter().any(|e| e.name == "Dana"),
        "{:#?}",
        snaps[1].entities
    );
}

/// Extracts by section content with a latency that makes earlier sections slower.
struct DocStub {
    trace: Arc<Trace>,
    step_ms: u64,
    /// A body substring whose extraction fails (immediately).
    fail_on: Option<&'static str>,
}

impl Extractor for DocStub {
    fn extraction_identity(&self) -> Option<String> {
        Some("doc-stub:v1".to_string())
    }
    fn extract<'a>(
        &'a self,
        opts: ExtractOptions<'a>,
    ) -> BoxFuture<'a, Result<ExtractionOutcome, Error>> {
        let body = opts.episode_body.to_string();
        Box::pin(async move {
            if self.fail_on.is_some_and(|f| body.contains(f)) {
                return Err(Error::Ipc("extractor exploded".to_string()));
            }
            self.trace.enter();
            tokio::time::sleep(Duration::from_millis(latency_ms(
                &body,
                &CHUNK_ORDER,
                self.step_ms,
            )))
            .await;
            self.trace.exit(&body);
            Ok(script(&body).into())
        })
    }
    fn classify_entities<'a>(
        &'a self,
        entities: &'a [(&'a str, &'a str)],
        _a: Option<&'a [String]>,
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        Box::pin(async move { Ok(vec![String::new(); entities.len()]) })
    }
    fn classify_relations<'a>(
        &'a self,
        edges: &'a [(&'a str, &'a str)],
        _a: &'a [(String, Option<String>)],
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        Box::pin(async move { Ok(vec![String::new(); edges.len()]) })
    }
    fn consolidate_summary<'a>(
        &'a self,
        _n: &'a str,
        existing: &'a str,
        incoming: &'a str,
    ) -> BoxFuture<'a, Result<String, Error>> {
        Box::pin(async move { Ok(format!("{existing} | {incoming}")) })
    }
}

/// A document that cannot finish inside `deadline_ms` one extraction at a time finishes in a
/// single call at N = 4 under the same `deadline_ms`.
#[tokio::test]
async fn a_large_document_needing_several_calls_at_n1_finishes_in_one_at_n4() {
    // Section i takes STEP * (6 - i) ms: serial sum 21 * STEP = 8400 ms of extraction alone, so
    // N = 1 can never fit the deadline whatever the host load. At N = 4 the extraction critical
    // path is ~8 * STEP = 3.2 s, leaving ~4.8 s for commit work on a loaded CI host (the full
    // `it` run measured ~1.6 s of it). Real time, not a paused clock: the commits run on the
    // blocking pool against a real database.
    let content = doc_content(6);
    let deadline = 8_000u64;
    let step = 400u64;

    // N = 1: needs more than one call.
    let (state, _dir) = make_state(Arc::new(DocStub {
        trace: Default::default(),
        step_ms: step,
        fail_on: None,
    }));
    let mut calls_n1 = 0;
    loop {
        calls_n1 += 1;
        assert!(calls_n1 <= 6, "N=1 never converged");
        let v = call(
            &state,
            "knowledge_process_document",
            doc_params(&content, Some(1), Some(deadline)),
        )
        .await;
        if v.get("error").is_none() {
            assert_eq!(v["result"]["status"], "committed");
            break;
        }
        assert_eq!(v["error"]["data"]["reason"], "deadline_exceeded", "{v}");
    }
    assert!(
        calls_n1 >= 2,
        "the document must not fit one N=1 call under {deadline} ms (took {calls_n1})"
    );

    // N = 4: one call.
    let (state, _dir) = make_state(Arc::new(DocStub {
        trace: Default::default(),
        step_ms: step,
        fail_on: None,
    }));
    let started = Instant::now();
    let v = call(
        &state,
        "knowledge_process_document",
        doc_params(&content, Some(4), Some(deadline)),
    )
    .await;
    assert!(
        v.get("error").is_none(),
        "N=4 must finish in one call under {deadline} ms (took {:?}): {v}",
        started.elapsed()
    );
    assert_eq!(v["result"]["status"], "committed");
}

/// Extractions that finished but could not yet commit when the deadline hit are discarded: not
/// counted in `units_done`, not in the graph; a retry extracts them again.
#[tokio::test]
async fn finished_but_uncommitted_extractions_are_discarded_at_the_deadline() {
    let content = doc_content(4);
    let (state, _dir) = make_state(Arc::new(DocStub {
        trace: Default::default(),
        step_ms: 500,
        fail_on: None,
    }));
    let v = call(
        &state,
        "knowledge_process_document",
        doc_params(&content, Some(4), Some(1_700)),
    )
    .await;
    // Latencies of the four sections: 3000, 2500, 2000, 1500 ms. Section 3 has finished by the
    // 1700 ms deadline, but sections 0..2 have not, so it cannot commit: nothing is committed.
    assert_eq!(v["error"]["data"]["reason"], "deadline_exceeded", "{v}");
    assert_eq!(v["error"]["data"]["units_done"], 0, "{v}");
    let db = state.db.load_full().unwrap();
    let conn = db.connect().unwrap();
    assert!(
        conn.document_pending_episodes(G, "doc-1")
            .unwrap()
            .is_empty(),
        "no pending row was written for a discarded extraction"
    );
    drop(conn);
    let snap = snapshot(&state).await;
    assert!(snap.episodes.is_empty() && snap.entities.is_empty());
}

/// A document call counts as an active write while its units are still extracting, so
/// `knowledge_rebuild_from_wal` refuses to clear the group under it.
#[tokio::test]
async fn a_document_call_is_an_active_write_while_it_extracts() {
    let content = doc_content(4);
    let (state, _dir) = make_state(Arc::new(DocStub {
        trace: Default::default(),
        step_ms: 1_000,
        fail_on: None,
    }));
    let s = Arc::clone(&state);
    let call_task = tokio::spawn(async move {
        call(
            &s,
            "knowledge_process_document",
            doc_params(&content, Some(4), Some(700)),
        )
        .await
    });
    // Every section takes at least 1 s to extract, so at 300 ms nothing has reached commit.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        state.active_writes.load(Ordering::SeqCst) > 0,
        "an extracting document call must hold the active-write guard"
    );
    let v = call_task.await.unwrap();
    assert_eq!(v["error"]["data"]["reason"], "deadline_exceeded", "{v}");
    assert_eq!(state.active_writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn cancelling_a_document_stops_the_extractions_and_commits_nothing_more() {
    let content = doc_content(6);
    let trace: Arc<Trace> = Default::default();
    let (state, _dir) = make_state(Arc::new(DocStub {
        trace: Arc::clone(&trace),
        step_ms: 1_000,
        fail_on: None,
    }));
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        c2.cancel();
    });
    let req = DocumentRequest {
        doc_id: "doc-1".to_string(),
        group_id: G.to_string(),
        content,
        reference_time: REF_TIME.to_string(),
        attributes: "{}".to_string(),
        extraction_concurrency: Some(4),
        ..Default::default()
    };
    let r = process_document(Arc::clone(&state), req, None, cancel).await;
    assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
    assert!(trace.peak() >= 2, "extractions were in flight");
    assert!(trace.finished.lock().unwrap().is_empty());
    let db = state.db.load_full().unwrap();
    let conn = db.connect().unwrap();
    assert!(conn
        .document_pending_episodes(G, "doc-1")
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn the_reported_failure_is_the_earliest_unit_in_document_order() {
    let content = doc_content(4);
    // Unit 1 ("met Bob") fails at once, long before unit 0 finishes. Unit 0 still commits (it is
    // earlier), then the call fails naming chunk 1.
    let (state, _dir) = make_state(Arc::new(DocStub {
        trace: Default::default(),
        step_ms: 100,
        fail_on: Some("met Bob"),
    }));
    let v = call(
        &state,
        "knowledge_process_document",
        doc_params(&content, Some(4), None),
    )
    .await;
    let msg = v["error"]["message"].as_str().unwrap_or("");
    assert!(msg.contains("failed at chunk 1"), "{v}");
    let db = state.db.load_full().unwrap();
    let conn = db.connect().unwrap();
    let pending = conn.document_pending_episodes(G, "doc-1").unwrap();
    assert_eq!(pending.len(), 1, "only unit 0 was written, as at N=1");
    // Nothing committed: no revision, so nothing is believed.
    assert!(conn.latest_doc_revision(G, "doc-1").unwrap().is_none());
}
