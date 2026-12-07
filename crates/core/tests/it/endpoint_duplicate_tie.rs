// Edge endpoints held more than once under ONE kind are tie-broken, not dropped (issue #1005,
// ADR-1005): same group, kind and case-insensitive name are one entity by the exact-match rule,
// so the edge goes on the earliest `ingested_at` (then lowest uuid) and
// `edges_endpoint_duplicate_tie` counts it. A name held under more than one KIND stays ambiguous
// and the edge is dropped (#414, ADR-0615).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwapOption;
use lcg_core::{
    app_state::{AppState, OntologyDriftState},
    db::Db,
    dedup_adapter::PassthroughDedupAdapter,
    embedder::MockEmbedder,
    episode::{self, AddEpisodeResult},
    extractor::ConfigurableExtractor,
    ontology::{compute_ancestor_map, EntityTypeDef, Ontology, OntologyMode},
    telemetry::{NoopSink, TelemetrySink},
    types::{ExtractedEdge, ExtractedEntity, ExtractionResult, SourceType},
    EntityRow,
};
use tempfile::TempDir;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

const DIM: usize = 4;
const G: &str = "grp";
const TS: &str = "2026-01-01T00:00:00Z";

fn make_db() -> (Arc<Db>, TempDir) {
    let dir = TempDir::new().unwrap();
    let db = Arc::new(Db::open(dir.path().join("tie.db").to_str().unwrap()).unwrap());
    db.connect().unwrap().init_schema(DIM).unwrap();
    (db, dir)
}

fn person_identity_ontology() -> Ontology {
    let entity_types = vec![EntityTypeDef {
        name: "Person".to_string(),
        description: None,
        parent: None,
        identity: true,
        extract: true,
        short_name_resolution: false,
    }];
    let ancestor_map = compute_ancestor_map(&entity_types);
    Ontology {
        mode: OntologyMode::Open,
        entity_types,
        relation_types: vec![],
        ancestor_map,
    }
}

fn state(db: &Arc<Db>, ontology: Option<Ontology>, ex: Vec<ExtractionResult>) -> Arc<AppState> {
    let sink: Arc<dyn TelemetrySink> = Arc::new(NoopSink);
    Arc::new(AppState {
        db: ArcSwapOption::from(Some(Arc::clone(db))),
        degraded_reason: Arc::new(Mutex::new(None)),
        embedder: Arc::new(MockEmbedder::new(DIM)),
        extractor: Arc::new(ConfigurableExtractor::new(ex)),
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
        ontology: ontology.map(Arc::new),
        ontology_drift: Arc::new(Mutex::new(OntologyDriftState::default())),
        group_ontologies: Arc::new(Mutex::new(HashMap::new())),
        search_stages: Default::default(),
        chunk_inflight: Default::default(),
        embedding_cache: Arc::new(lcg_core::EmbeddingCache::new()),
    })
}

fn ent(name: &str, ty: &str) -> ExtractedEntity {
    ExtractedEntity {
        name: name.to_string(),
        entity_type: ty.to_string(),
        summary: format!("{name} summary"),
        original_entity_type: None,
    }
}

/// An extraction whose only entity is `Alice`, with an edge to `target` that is NOT in the list.
fn alice_to(target: &str) -> ExtractionResult {
    ExtractionResult {
        entities: vec![ent("Alice", "Entity")],
        edges: vec![ExtractedEdge {
            source_name: "Alice".to_string(),
            target_name: target.to_string(),
            fact: format!("Alice works on {target}"),
            relation_type: Some("WORKS_ON".to_string()),
            ..Default::default()
        }],
    }
}

async fn ingest(state: &Arc<AppState>, n: usize) -> AddEpisodeResult {
    episode::add_episode(
        Arc::clone(state),
        &format!("ep-{n}"),
        "body",
        "test",
        "test source",
        TS,
        G,
        SourceType::Text,
        None,
        "",
    )
    .await
    .unwrap()
}

fn holder(uuid: &str, name: &str, kind: &str) -> EntityRow {
    let mut labels = vec!["Entity".to_string()];
    if kind != "Entity" {
        labels.push(kind.to_string());
    }
    EntityRow {
        uuid: uuid.to_string(),
        name: name.to_string(),
        group_id: G.to_string(),
        kind: kind.to_string(),
        labels,
        created_at: TS.to_string(),
        name_embedding: vec![0.0; DIM],
        summary_embedding: vec![0.0; DIM],
        attributes: "{}".to_string(),
        ..Default::default()
    }
}

/// Inserts holders one after another so `ingested_at` (stamped at insert) strictly increases.
fn insert_in_order(db: &Db, rows: &[EntityRow]) {
    let conn = db.connect().unwrap();
    for r in rows {
        conn.insert_entity(r).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
}

fn edge_targets(db: &Db) -> Vec<String> {
    db.connect()
        .unwrap()
        .list_relationships(Some(&[G]), 100)
        .unwrap()
        .into_iter()
        .map(|e| e.target_node_uuid)
        .collect()
}

/// Two committed same-kind holders; the lexically LOWER uuid was ingested LATER. The edge must go
/// on the earlier-ingested one, not on whichever sorts first by `created_at, uuid`.
#[tokio::test]
async fn same_kind_duplicates_take_the_edge_on_the_earliest_ingested_holder() {
    let (db, _d) = make_db();
    insert_in_order(
        &db,
        &[
            holder("zzz-first", "Quill Project", "Entity"),
            holder("aaa-second", "quill project", "Entity"),
        ],
    );
    let s = state(&db, None, vec![alice_to("Quill Project")]);
    let r = ingest(&s, 1).await;

    assert_eq!(r.edges_dropped_unresolvable, 0, "{:?}", r.dropped_edges);
    assert_eq!(r.edges_extracted, 1);
    assert_eq!(r.edges_endpoint_duplicate_tie, 1);
    assert_eq!(edge_targets(&db), vec!["zzz-first".to_string()]);
}

/// The same rule for an identity-bearing kind (ontology → multi-kind endpoint lookup).
#[tokio::test]
async fn same_identity_kind_duplicates_are_tie_broken_too() {
    let (db, _d) = make_db();
    insert_in_order(
        &db,
        &[
            holder("zzz-first", "Aurora", "Person"),
            holder("aaa-second", "Aurora", "Person"),
        ],
    );
    let s = state(
        &db,
        Some(person_identity_ontology()),
        vec![alice_to("Aurora")],
    );
    let r = ingest(&s, 1).await;

    assert_eq!(r.edges_dropped_unresolvable, 0, "{:?}", r.dropped_edges);
    assert_eq!(r.edges_endpoint_duplicate_tie, 1);
    assert_eq!(edge_targets(&db), vec!["zzz-first".to_string()]);
}

/// A name held under two kinds is still ambiguous: the edge is dropped and no tie is counted.
#[tokio::test]
async fn cross_kind_holders_still_drop_the_edge() {
    let (db, _d) = make_db();
    insert_in_order(
        &db,
        &[
            holder("tech-1", "Aurora", "Entity"),
            holder("person-1", "Aurora", "Person"),
        ],
    );
    let s = state(
        &db,
        Some(person_identity_ontology()),
        vec![alice_to("Aurora")],
    );
    let r = ingest(&s, 1).await;

    assert_eq!(r.edges_dropped_unresolvable, 1);
    assert_eq!(r.edges_endpoint_duplicate_tie, 0);
    assert_eq!(r.edges_extracted, 0);
    assert!(edge_targets(&db).is_empty());
}

/// Same-kind duplicates plus a holder of another kind: still cross-kind, still dropped.
#[tokio::test]
async fn same_kind_duplicates_plus_another_kind_still_drop() {
    let (db, _d) = make_db();
    insert_in_order(
        &db,
        &[
            holder("p-1", "Aurora", "Person"),
            holder("p-2", "Aurora", "Person"),
            holder("e-1", "Aurora", "Entity"),
        ],
    );
    let s = state(
        &db,
        Some(person_identity_ontology()),
        vec![alice_to("Aurora")],
    );
    let r = ingest(&s, 1).await;

    assert_eq!(r.edges_dropped_unresolvable, 1);
    assert_eq!(r.edges_endpoint_duplicate_tie, 0);
}

/// One holder: unchanged, nothing counted. A `Merged` tombstone sharing the key is no duplicate.
#[tokio::test]
async fn single_holder_and_tombstone_are_not_ties() {
    let (db, _d) = make_db();
    let mut tomb = holder("tomb", "Quill Project", "Entity");
    tomb.labels.push("Merged".to_string());
    insert_in_order(&db, &[holder("only", "Quill Project", "Entity"), tomb]);
    let s = state(&db, None, vec![alice_to("Quill Project")]);
    let r = ingest(&s, 1).await;

    assert_eq!(r.edges_dropped_unresolvable, 0);
    assert_eq!(r.edges_endpoint_duplicate_tie, 0);
    assert_eq!(edge_targets(&db), vec!["only".to_string()]);
}
