//! Issue #960: edges returned by `knowledge_list_relationships` and `knowledge_get_entity_neighbors`
//! carry `episodes` (provenance) and `episode_source_descriptions`, index-aligned with it, and keep
//! `episode_uuids` / `source_descriptions` as endpoint mentions.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwapOption;
use lcg_core::{
    app_state::{AppState, OntologyDriftState},
    dedup_adapter::PassthroughDedupAdapter,
    embedder::MockEmbedder,
    handlers,
    ipc::IpcRequest,
    telemetry::{NoopSink, TelemetrySink},
    ConfigurableExtractor, Db, ExtractedEdge, ExtractedEntity, ExtractionResult, Extractor,
    RelatesToEdge, WalWriter,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

const DIM: usize = 4;
const G: &str = "liminis";

fn make_db() -> (Arc<Db>, TempDir) {
    let dir = TempDir::new().unwrap();
    let db = Arc::new(Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap());
    {
        let conn = db.connect().unwrap();
        conn.init_schema(DIM).unwrap();
        // Indexes exist before any supersession `SET`: lbug cannot `SET` an indexed column, so
        // this proves the new (unindexed) columns are settable on an FTS/HNSW-indexed node.
        conn.create_vector_indexes().unwrap();
    }
    (db, dir)
}

fn make_state(
    db: Arc<Db>,
    wal_dir: Option<PathBuf>,
    extractor: Arc<dyn Extractor>,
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
        extractor,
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
        ontology: None,
        ontology_drift: Arc::new(Mutex::new(OntologyDriftState::default())),
        group_ontologies: Arc::new(Mutex::new(HashMap::new())),
        search_stages: Default::default(),
        chunk_inflight: Default::default(),
        embedding_cache: Arc::new(lcg_core::EmbeddingCache::new()),
    })
}

/// One extraction: `facts` are `(source, target, fact)` triples; entities are derived from them.
fn extraction(facts: &[(&str, &str, &str)]) -> ExtractionResult {
    let mut names: Vec<&str> = facts.iter().flat_map(|(s, t, _)| [*s, *t]).collect();
    names.sort();
    names.dedup();
    ExtractionResult {
        entities: names
            .into_iter()
            .map(|n| ExtractedEntity {
                name: n.to_string(),
                entity_type: "Thing".to_string(),
                summary: format!("{n} summary"),
                original_entity_type: None,
            })
            .collect(),
        edges: facts
            .iter()
            .map(|(s, t, f)| ExtractedEdge {
                source_name: s.to_string(),
                target_name: t.to_string(),
                fact: f.to_string(),
                relation_type: Some("RELATED_TO".to_string()),
                valid_at: None,
                invalid_at: None,
                original_relation_type: None,
            })
            .collect(),
    }
}

fn state_with(
    queue: Vec<ExtractionResult>,
    wal_dir: Option<PathBuf>,
) -> (Arc<AppState>, Arc<Db>, TempDir) {
    let (db, dir) = make_db();
    let state = make_state(
        Arc::clone(&db),
        wal_dir,
        Arc::new(ConfigurableExtractor::new(queue)),
    );
    (state, db, dir)
}

async fn try_call(method: &str, params: Value, state: &Arc<AppState>) -> Value {
    let req = IpcRequest {
        jsonrpc: "2.0".to_string(),
        id: json!(1),
        method: method.to_string(),
        params,
    };
    serde_json::to_value(handlers::dispatch(req, Arc::clone(state), None).await).unwrap()
}

async fn call(method: &str, params: Value, state: &Arc<AppState>) -> Value {
    let v = try_call(method, params, state).await;
    assert!(v.get("error").is_none(), "{method} errored: {v}");
    v["result"].clone()
}

/// Issue #858: an identical resubmission is a no-op, so each submission gets distinct text; a
/// repeat of a `chunk_id` here is then a genuine correction, as these tests intend.
fn next_submission() -> usize {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
}

async fn chunk(state: &Arc<AppState>, group: &str, chunk_id: &str, extra: Value) -> Value {
    let mut params = json!({
        "chunk_text": format!("text of {chunk_id} (submission {})", next_submission()), "chunk_id": chunk_id,
        "source_file": "doc.md", "group_id": group,
        "reference_time": "2026-08-04T00:00:00Z",
    });
    for (k, v) in extra.as_object().cloned().unwrap_or_default() {
        params[k] = v;
    }
    let r = call("knowledge_process_chunk", params, state).await;
    assert_eq!(r["success"], true, "{r}");
    r
}

/// `(source_file, chunk_id)` → edge JSON for the edge with this fact, from `edges`.
fn edge_by_fact<'a>(edges: &'a Value, fact: &str) -> &'a Value {
    edges
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["fact"] == fact)
        .unwrap_or_else(|| panic!("no edge with fact {fact:?} in {edges}"))
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_string())
        .collect()
}

async fn chunk_from(state: &Arc<AppState>, chunk_id: &str, source_file: &str) -> String {
    let r = chunk(state, G, chunk_id, json!({"source_file": source_file})).await;
    r["episode_uuid"].as_str().unwrap().to_string()
}

async fn both_reads(state: &Arc<AppState>, db: &Db, extra: Value) -> Vec<(&'static str, Value)> {
    let mut p = json!({"group_ids": [G]});
    for (k, v) in extra.as_object().cloned().unwrap_or_default() {
        p[k] = v;
    }
    let list = call("knowledge_list_relationships", p.clone(), state).await;
    let alice = db
        .connect()
        .unwrap()
        .get_entities_by_group_ids(None)
        .unwrap()
        .into_iter()
        .find(|e| e.name == "Alice")
        .unwrap()
        .uuid;
    p["entity_uuid"] = json!(alice);
    let nb = call("knowledge_get_entity_neighbors", p, state).await;
    vec![
        ("knowledge_list_relationships", list["edges"].clone()),
        ("knowledge_get_entity_neighbors", nb["edges"].clone()),
    ]
}

/// AC1, AC2, AC3: each edge reports only its own producing episode and description; an episode
/// that merely mentions an endpoint shows up in `episode_uuids` only.
#[tokio::test]
async fn edges_report_only_their_own_provenance() {
    let (state, db, _d) = state_with(
        vec![
            extraction(&[("Alice", "Bob", "F1")]),
            extraction(&[("Alice", "Bob", "F2")]),
            extraction(&[("Alice", "Carol", "F3")]),
        ],
        None,
    );
    let e1 = chunk_from(&state, "c1", "a.md").await;
    let e2 = chunk_from(&state, "c2", "b.md").await;
    let e3 = chunk_from(&state, "c3", "c.md").await;

    for (method, edges) in both_reads(&state, &db, json!({"include": ["endpoint_mentions"]})).await
    {
        let f1 = edge_by_fact(&edges, "F1");
        assert_eq!(strs(&f1["episodes"]), vec![e1.clone()], "{method}");
        assert_eq!(
            strs(&f1["episode_source_descriptions"]),
            vec!["a.md:c1".to_string()],
            "{method}"
        );
        let f2 = edge_by_fact(&edges, "F2");
        assert_eq!(strs(&f2["episodes"]), vec![e2.clone()], "{method}");
        assert_eq!(
            strs(&f2["episode_source_descriptions"]),
            vec!["b.md:c2".to_string()],
            "{method}"
        );
        // The endpoint-mention fields (opt-in since #1033) are unchanged: they include the unrelated
        // episode c3.
        let mentions = strs(&f1["episode_uuids"]);
        assert!(mentions.contains(&e3), "{method}: {f1}");
        assert!(!strs(&f1["episodes"]).contains(&e3), "{method}");
        assert!(
            strs(&f1["source_descriptions"]).contains(&"c.md:c3".to_string()),
            "{method}: {f1}"
        );
        assert_eq!(
            f1["episode_uuids"].as_array().unwrap().len(),
            f1["source_descriptions"].as_array().unwrap().len(),
            "{method}"
        );
    }
}

/// Issue #1033: without the include, an edge carries its own provenance and no endpoint mentions.
#[tokio::test]
async fn endpoint_mentions_are_omitted_by_default() {
    let (state, db, _d) = state_with(vec![extraction(&[("Alice", "Bob", "F1")])], None);
    let e1 = chunk_from(&state, "c1", "a.md").await;
    for (method, edges) in both_reads(&state, &db, json!({})).await {
        let f1 = edge_by_fact(&edges, "F1");
        assert_eq!(strs(&f1["episodes"]), vec![e1.clone()], "{method}");
        assert!(f1.get("episode_source_descriptions").is_some(), "{method}");
        assert!(f1.get("episode_uuids").is_none(), "{method}: {f1}");
        assert!(f1.get("source_descriptions").is_none(), "{method}: {f1}");
    }
}

/// The belief path attaches the same fields (after truncation).
#[tokio::test]
async fn belief_reads_carry_provenance_descriptions() {
    let (state, db, _d) = state_with(vec![extraction(&[("Alice", "Bob", "F1")])], None);
    let e1 = chunk_from(&state, "c1", "a.md").await;
    for (method, edges) in both_reads(&state, &db, json!({"believed_only": true})).await {
        let f1 = edge_by_fact(&edges, "F1");
        assert_eq!(strs(&f1["episodes"]), vec![e1.clone()], "{method}");
        assert_eq!(
            strs(&f1["episode_source_descriptions"]),
            vec!["a.md:c1".to_string()],
            "{method}"
        );
        assert!(f1.get("belief").is_some(), "{method}");
    }
}

/// AC4: a direct assertion and a legacy row with empty `episodes` carry neither key.
#[tokio::test]
async fn edges_without_producing_episodes_carry_neither_key() {
    let (state, db, _d) = state_with(vec![extraction(&[("Alice", "Bob", "F1")])], None);
    chunk_from(&state, "c1", "a.md").await;
    call(
        "knowledge_assert_relationship",
        json!({"source_name": "Alice", "target_name": "Bob", "predicate": "KNOWS",
               "group_id": G, "fact": "ASSERTED"}),
        &state,
    )
    .await;
    for (method, edges) in both_reads(&state, &db, json!({"include": ["endpoint_mentions"]})).await
    {
        let a = edge_by_fact(&edges, "ASSERTED");
        assert!(a.get("episodes").is_none(), "{method}: {a}");
        assert!(
            a.get("episode_source_descriptions").is_none(),
            "{method}: {a}"
        );
        // Endpoint mentions are still reported, as before.
        assert!(!strs(&a["episode_uuids"]).is_empty(), "{method}: {a}");
        let f1 = edge_by_fact(&edges, "F1");
        assert!(f1.get("episode_source_descriptions").is_some(), "{method}");
    }
}

/// A missing producing episode and an empty description give `""`, keeping the arrays aligned.
#[tokio::test]
async fn missing_episode_and_empty_description_fill_with_empty_string() {
    let (state, db, _d) = state_with(vec![extraction(&[("Alice", "Bob", "F1")])], None);
    let e1 = chunk_from(&state, "c1", "a.md").await;
    {
        let conn = db.connect().unwrap();
        let ents = conn.get_entities_by_group_ids(None).unwrap();
        let uuid_of = |n: &str| ents.iter().find(|e| e.name == n).unwrap().uuid.clone();
        // Provenance: [existing, hard-deleted, existing again] — duplicates stay one-to-one.
        let mut edge = RelatesToEdge {
            uuid: "edge-missing-ep".to_string(),
            name: "KNOWS".to_string(),
            source_node_uuid: uuid_of("Alice"),
            target_node_uuid: uuid_of("Bob"),
            group_id: G.to_string(),
            fact: "F-MISSING".to_string(),
            fact_embedding: vec![1.0, 0.0, 0.0, 0.0],
            created_at: "2026-01-01 00:00:00".to_string(),
            attributes: "{}".to_string(),
            ..Default::default()
        };
        edge.episodes = vec![e1.clone(), "no-such-episode".to_string(), e1.clone()];
        conn.insert_relates_to_edge(&edge).unwrap();
    }
    for (method, edges) in both_reads(&state, &db, json!({})).await {
        let f = edge_by_fact(&edges, "F-MISSING");
        assert_eq!(
            strs(&f["episodes"]),
            vec![e1.clone(), "no-such-episode".to_string(), e1.clone()],
            "{method}"
        );
        assert_eq!(
            strs(&f["episode_source_descriptions"]),
            vec!["a.md:c1".to_string(), String::new(), "a.md:c1".to_string()],
            "{method}"
        );
    }
}

/// The lean lookup: absent uuids are absent from the map; stored ones keep their description.
#[tokio::test]
async fn get_episode_source_descriptions_lookup() {
    let (state, db, _d) = state_with(vec![extraction(&[("Alice", "Bob", "F1")])], None);
    let e1 = chunk_from(&state, "c1", "a.md").await;
    let conn = db.connect().unwrap();
    let m = conn
        .get_episode_source_descriptions(&[e1.clone(), "nope".to_string()])
        .unwrap();
    assert_eq!(m.len(), 1);
    assert_eq!(m[&e1], "a.md:c1");
    assert!(conn
        .get_episode_source_descriptions(&[])
        .unwrap()
        .is_empty());
}
