//! #976: `knowledge_process_document` reports the per-extraction counters `knowledge_process_chunk`
//! reports, summed over the units the call extracted. Deterministic: canned extractor output
//! (FIFO, one extraction per unit), no live model.
//!
//! The summing is defined once on `ExtractionCounters` / `DedupPathCounts` (`AddAssign`, exhaustive
//! destructures), so a counter added later — e.g. `short_name_document` (#973) — is summed with no
//! change to the summing in document ingest. `counter_keys_match_the_chunk_result_schema` guards the key
//! set against both the chunk schema and the published document schema (which, with the docs, is
//! hand-maintained and must gain the new key too).

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwapOption;
use lcg_core::{
    app_state::{AppState, OntologyDriftState},
    db::Db,
    dedup_adapter::PassthroughDedupAdapter,
    embedder::NameMapEmbedder,
    episode::{self, ExtractionCounters},
    extractor::ConfigurableExtractor,
    handlers,
    ipc::IpcRequest,
    ontology::{compute_ancestor_map, EntityTypeDef, Ontology, OntologyMode, RelationTypeDef},
    telemetry::{NoopSink, TelemetrySink},
    types::{ExtractedEdge, ExtractedEntity, ExtractionResult, SourceType},
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

const DIM: usize = 16;
const G: &str = "grp";
const NAMES: [&str; 8] = [
    "Alice",
    "Bob",
    "Tomas Kowalski",
    "Lena Moreau",
    "Marlin Core",
    "Dana Whitfield",
    "Dana",
    "Mira Okafor",
];
const GROUP: [&str; 4] = ["Alice", "Bob", "Tomas Kowalski", "Lena Moreau"];
const GROUP_FACT: &str = "They discussed the Marlin Core budget";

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

fn rtype(name: &str, literal_object: bool) -> RelationTypeDef {
    RelationTypeDef {
        name: name.to_string(),
        description: None,
        source_types: vec![],
        target_types: vec![],
        inverse_aliases: vec![],
        symmetric: false,
        aliases: vec![],
        keywords: vec![],
        extract: true,
        literal_object,
        literal_target: false,
    }
}

fn ontology() -> Ontology {
    let entity_types = vec![etype("Person", true), etype("Project", false)];
    let ancestor_map = compute_ancestor_map(&entity_types);
    Ontology {
        mode: OntologyMode::Open,
        entity_types,
        relation_types: vec![
            rtype("DISCUSSED", false),
            rtype("RELATED_TO", true),
            rtype("KNOWS", true),
        ],
        ancestor_map,
    }
}

fn vectors() -> HashMap<String, Vec<f32>> {
    NAMES
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let mut v = vec![0.0; DIM];
            v[i] = 1.0;
            (n.to_string(), v)
        })
        .collect()
}

fn make_state(db: Arc<Db>, extractions: Vec<ExtractionResult>) -> Arc<AppState> {
    let sink: Arc<dyn TelemetrySink> = Arc::new(NoopSink);
    Arc::new(AppState {
        db: ArcSwapOption::from(Some(db)),
        degraded_reason: Arc::new(Mutex::new(None)),
        embedder: Arc::new(NameMapEmbedder::new(DIM, vectors())),
        extractor: Arc::new(ConfigurableExtractor::new(extractions)),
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
    })
}

fn fresh_db() -> (Arc<Db>, TempDir) {
    let dir = TempDir::new().unwrap();
    let db = Arc::new(Db::open(dir.path().join("dc.db").to_str().unwrap()).unwrap());
    db.connect().unwrap().init_schema(DIM).unwrap();
    (db, dir)
}

fn ent(name: &str) -> ExtractedEntity {
    let ty = if name == "Marlin Core" {
        "Project"
    } else {
        "Person"
    };
    ExtractedEntity {
        name: name.to_string(),
        entity_type: ty.to_string(),
        summary: format!("{name} is a {ty}"),
        original_entity_type: None,
    }
}

fn edge(src: &str, dst: &str, rt: &str, fact: &str) -> ExtractedEdge {
    ExtractedEdge {
        source_name: src.to_string(),
        target_name: dst.to_string(),
        fact: fact.to_string(),
        relation_type: Some(rt.to_string()),
        ..Default::default()
    }
}

fn extraction(names: &[&str], edges: Vec<ExtractedEdge>) -> ExtractionResult {
    ExtractionResult {
        entities: names.iter().map(|n| ent(n)).collect(),
        edges,
    }
}

/// Three canned units, consumed in order: (1) a literal self-loop re-pointed at the one other
/// entity its fact names, (2) a four-person clique with a topic fallback, collapsed, (3) a
/// first-name mention merged into the full-name entity.
fn canned() -> Vec<ExtractionResult> {
    let mut clique = Vec::new();
    for (i, a) in GROUP.iter().enumerate() {
        for b in &GROUP[i + 1..] {
            clique.push(edge(a, b, "DISCUSSED", GROUP_FACT));
        }
    }
    for p in GROUP {
        clique.push(edge(
            p,
            "Marlin Core",
            "DISCUSSED",
            &format!("{p} discussed Marlin Core"),
        ));
    }
    let mut names = GROUP.to_vec();
    names.push("Marlin Core");
    vec![
        extraction(
            &["Marlin Core", "Tomas Kowalski"],
            vec![edge(
                "Marlin Core",
                "Marlin Core",
                "RELATED_TO",
                "Marlin Core has Tomas Kowalski as a key stakeholder",
            )],
        ),
        extraction(&names, clique),
        extraction(
            &["Dana Whitfield", "Mira Okafor", "Dana"],
            vec![
                edge(
                    "Dana Whitfield",
                    "Mira Okafor",
                    "KNOWS",
                    "Dana Whitfield met Mira Okafor",
                ),
                edge("Dana", "Mira Okafor", "KNOWS", "Dana waved at Mira Okafor"),
            ],
        ),
    ]
}

const DOC: &str = "## Kickoff\n\nMarlin Core has a stakeholder.\n\n## Budget\n\nThe group discussed the budget.\n\n## People\n\nDana met Mira.\n";

async fn process_document(state: &Arc<AppState>, content: &str) -> Value {
    let req = IpcRequest {
        jsonrpc: "2.0".to_string(),
        id: json!(1),
        method: "knowledge_process_document".to_string(),
        params: json!({ "extraction_concurrency": 1,
            "doc_id": "doc-1",
            "group_id": G,
            "content": content,
            "reference_time": "2026-11-01T00:00:00Z",
        }),
    };
    let v = serde_json::to_value(handlers::dispatch(req, Arc::clone(state), None).await).unwrap();
    assert!(v.get("error").is_none(), "errored: {v}");
    v["result"].clone()
}

/// The counters of a document result, deserialized back into the shared sum type's JSON shape.
fn counters_of(result: &Value) -> Value {
    let mut out = serde_json::Map::new();
    let zero = serde_json::to_value(ExtractionCounters::default()).unwrap();
    for k in zero.as_object().unwrap().keys() {
        let v = result
            .get(k)
            .unwrap_or_else(|| panic!("result lacks counter `{k}`: {result}"));
        out.insert(k.clone(), v.clone());
    }
    Value::Object(out)
}

/// What the same canned queue yields as three separate chunk-mode extractions on a fresh graph.
async fn chunk_mode_sum() -> ExtractionCounters {
    let (db, _d) = fresh_db();
    let state = make_state(Arc::clone(&db), canned());
    let mut sum = ExtractionCounters::default();
    for i in 0..3 {
        let r = episode::add_episode(
            Arc::clone(&state),
            &format!("ep-{i}"),
            "body",
            "test",
            "test source",
            "2026-01-01T00:00:00Z",
            G,
            SourceType::Text,
            None,
            "",
        )
        .await
        .unwrap();
        sum += ExtractionCounters::from_result(&r);
    }
    sum
}

#[tokio::test]
async fn document_counters_equal_the_sum_of_the_units() {
    let (db, _d) = fresh_db();
    let state = make_state(Arc::clone(&db), canned());
    let result = process_document(&state, DOC).await;
    assert_eq!(result["extraction_calls"], 3, "{result}");

    // Fixed numbers for the three behaviours the units trigger.
    assert_eq!(result["edges_literal_repointed"], 1, "{result}");
    assert_eq!(result["edges_group_collapsed"], 6, "{result}");
    assert_eq!(result["dedup_paths"]["short_name"], 1, "{result}");

    // And every counter, and every `dedup_paths` key, equals the chunk-mode sum.
    let expected = serde_json::to_value(chunk_mode_sum().await).unwrap();
    assert_eq!(counters_of(&result), expected);
}

#[tokio::test]
async fn unchanged_resubmission_reports_all_counters_as_zero() {
    let (db, _d) = fresh_db();
    let state = make_state(Arc::clone(&db), canned());
    let first = process_document(&state, DOC).await;
    assert_eq!(first["status"], "committed");

    let again = process_document(&state, DOC).await;
    assert_eq!(again["status"], "unchanged", "{again}");
    assert_eq!(
        counters_of(&again),
        serde_json::to_value(ExtractionCounters::default()).unwrap()
    );
    assert!(again["dedup_paths"]
        .as_object()
        .unwrap()
        .values()
        .all(|v| v == 0));
}

/// Only the units actually extracted contribute: editing one section extracts one unit.
#[tokio::test]
async fn partially_changed_document_counts_only_extracted_units() {
    let (db, _d) = fresh_db();
    let mut queue = canned();
    // The re-extraction of the edited "People" section.
    queue.push(extraction(
        &["Dana Whitfield", "Mira Okafor", "Dana"],
        vec![
            edge(
                "Dana Whitfield",
                "Mira Okafor",
                "KNOWS",
                "Dana Whitfield met Mira Okafor",
            ),
            edge("Dana", "Mira Okafor", "KNOWS", "Dana waved at Mira Okafor"),
        ],
    ));
    let state = make_state(Arc::clone(&db), queue);
    process_document(&state, DOC).await;

    let edited = DOC.replace("Dana met Mira.", "Dana met Mira again.");
    let r = process_document(&state, &edited).await;
    assert_eq!(r["extraction_calls"], 1, "{r}");
    assert_eq!(r["edges_literal_repointed"], 0, "{r}");
    assert_eq!(r["edges_group_collapsed"], 0, "{r}");
    assert_eq!(r["dedup_paths"]["short_name"], 1, "{r}");
}

/// The document result's counter keys are exactly the integer counters (plus `dedup_paths`) of
/// the chunk result — so a counter added to the chunk result without being summed here, or the
/// reverse, fails this test. Non-counter chunk fields are listed explicitly.
#[test]
fn counter_keys_match_the_chunk_result_schema() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../contract/knowledge_process_chunk.schema.json"
    );
    let schema: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let props = schema["definitions"]["IngestedChunkResult"]["properties"]
        .as_object()
        .unwrap();
    // Not counters: identifiers, lists, advisories, timings. `nodes_extracted` and
    // `edges_extracted` are totalled by document ingest itself.
    let non_counters: BTreeSet<&str> = [
        "success",
        "chunk_id",
        "superseded_episode_uuids",
        "source_file",
        "episode_uuid",
        "nodes_extracted",
        "edges_extracted",
        "dropped_edges",
        "duration_seconds",
        "joined",
        "deadline_exceeded",
        "left_alone_episode_uuids",
        "warning",
        "warnings",
    ]
    .into_iter()
    .collect();
    let chunk_keys: BTreeSet<String> = props
        .keys()
        .filter(|k| !non_counters.contains(k.as_str()))
        .cloned()
        .collect();
    let ours: BTreeSet<String> = serde_json::to_value(ExtractionCounters::default())
        .unwrap()
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(ours, chunk_keys);

    let dedup_keys =
        |v: &Value| -> BTreeSet<String> { v.as_object().unwrap().keys().cloned().collect() };
    let chunk_dedup = dedup_keys(&schema["definitions"]["DedupPaths"]["properties"]);
    let ours_dedup =
        dedup_keys(&serde_json::to_value(ExtractionCounters::default()).unwrap()["dedup_paths"]);
    assert_eq!(ours_dedup, chunk_dedup);

    // The summed keys reach the wire from `ExtractionCounters`' serialization, but the published
    // `ProcessDocumentResult` is hand-maintained. A counter added to `ExtractionCounters` must
    // also be added there (and to the docs); this fails until it is.
    let doc_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../contract/knowledge_process_document.schema.json"
    );
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(doc_path).unwrap()).unwrap();
    let doc_props = doc["properties"].as_object().unwrap();
    let doc_required: BTreeSet<&str> = doc["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    for key in &ours {
        assert!(
            doc_props.contains_key(key),
            "`{key}` is summed by document ingest but missing from the published \
             knowledge_process_document schema (ProcessDocumentResult)"
        );
        assert!(doc_required.contains(key.as_str()), "`{key}` not required");
    }
    assert_eq!(
        dedup_keys(&doc["definitions"]["DedupPaths"]["properties"]),
        ours_dedup,
        "document schema `dedup_paths` keys drifted from DedupPathCounts"
    );
}
