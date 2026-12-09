//! Short-name resolution (#958, ADR-0958): within one episode, a first-name mention merges into
//! the one same-type full-name entity of that episode, before anything index-aligned or any graph
//! lookup is built. Deterministic: canned extractor output, no live model.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwapOption;
use lcg_core::{
    app_state::{AppState, OntologyDriftState},
    db::Db,
    dedup_adapter::PassthroughDedupAdapter,
    embedder::NameMapEmbedder,
    episode::{self, AddEpisodeResult},
    extractor::ConfigurableExtractor,
    ontology::{compute_ancestor_map, EntityTypeDef, Ontology, OntologyMode, RelationTypeDef},
    telemetry::{NoopSink, TelemetrySink},
    types::{ExtractedEdge, ExtractedEntity, ExtractionResult, SourceType},
};
use tempfile::TempDir;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

const DIM: usize = 8;
const G: &str = "grp";

fn make_db() -> (Arc<Db>, TempDir) {
    let dir = TempDir::new().unwrap();
    let db = Arc::new(Db::open(dir.path().join("sn.db").to_str().unwrap()).unwrap());
    db.connect().unwrap().init_schema(DIM).unwrap();
    (db, dir)
}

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

fn knows() -> RelationTypeDef {
    RelationTypeDef {
        name: "KNOWS".to_string(),
        description: None,
        source_types: vec![],
        target_types: vec![],
        inverse_aliases: vec![],
        symmetric: false,
        aliases: vec![],
        keywords: vec![],
        extract: true,
        literal_object: true,
        literal_target: false,
    }
}

/// `Person` flagged (unless `person_flag` is false), `Organization` flagged when `org_flag`.
fn ontology(mode: OntologyMode, person_flag: bool, org_flag: bool) -> Ontology {
    let entity_types = vec![
        etype("Person", person_flag),
        etype("Organization", org_flag),
    ];
    let ancestor_map = compute_ancestor_map(&entity_types);
    Ontology {
        mode,
        entity_types,
        relation_types: vec![knows()],
        ancestor_map,
    }
}

/// Orthogonal vectors for every name used, so nothing dedup-merges unless it should.
fn vectors() -> HashMap<String, Vec<f32>> {
    let names = [
        "Dana Whitfield",
        "Dana Brandt",
        "Dana",
        "Dana W.",
        "Dana W. Smith",
        "Mira Okafor",
        "Acme",
        "Acme Corp",
    ];
    names
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let mut v = vec![0.0f32; DIM];
            v[i] = 1.0;
            (n.to_string(), v)
        })
        .collect()
}

fn make_state(
    db: Arc<Db>,
    onto: Option<Ontology>,
    extractions: Vec<ExtractionResult>,
) -> Arc<AppState> {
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
        ontology: onto.map(Arc::new),
        ontology_drift: Arc::new(Mutex::new(OntologyDriftState::default())),
        group_ontologies: Arc::new(Mutex::new(HashMap::new())),
        search_stages: Default::default(),
        chunk_inflight: Default::default(),
        embedding_cache: Arc::new(lcg_core::EmbeddingCache::new()),
    })
}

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

async fn ingest(state: &Arc<AppState>, ep: &str) -> AddEpisodeResult {
    episode::add_episode(
        Arc::clone(state),
        ep,
        "Dana Whitfield met Mira Okafor. Later Dana waved.",
        "test",
        "test source",
        "2026-01-01T00:00:00Z",
        G,
        SourceType::Text,
        None,
        "",
    )
    .await
    .unwrap()
}

/// `(name, summary)` of every stored entity, sorted by name.
fn entities(db: &Arc<Db>) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = db
        .connect()
        .unwrap()
        .get_entities_by_group_ids(Some(&[G]))
        .unwrap()
        .into_iter()
        .map(|e| (e.name, e.summary))
        .collect();
    v.sort();
    v
}

fn names(db: &Arc<Db>) -> Vec<String> {
    entities(db).into_iter().map(|(n, _)| n).collect()
}

/// Stored edges as `(source name, target name)`, sorted.
fn stored_edges(db: &Arc<Db>) -> Vec<(String, String)> {
    let conn = db.connect().unwrap();
    let by_uuid: HashMap<String, String> = conn
        .get_entities_by_group_ids(Some(&[G]))
        .unwrap()
        .into_iter()
        .map(|e| (e.uuid, e.name))
        .collect();
    let mut v: Vec<(String, String)> = conn
        .get_edges_by_group_ids(Some(&[G]))
        .unwrap()
        .into_iter()
        .map(|e| {
            (
                by_uuid[&e.source_node_uuid].clone(),
                by_uuid[&e.target_node_uuid].clone(),
            )
        })
        .collect();
    v.sort();
    v
}

async fn run(
    onto: Option<Ontology>,
    entities: Vec<ExtractedEntity>,
    edges: Vec<ExtractedEdge>,
) -> (AddEpisodeResult, Arc<Db>, TempDir) {
    let (db, dir) = make_db();
    let state = make_state(
        Arc::clone(&db),
        onto,
        vec![ExtractionResult { entities, edges }],
    );
    let r = ingest(&state, "ep-1").await;
    (r, db, dir)
}

fn dana_whitfield_and_dana() -> (Vec<ExtractedEntity>, Vec<ExtractedEdge>) {
    (
        vec![
            ent("Dana Whitfield", "Person", "Dana Whitfield is a sculptor"),
            ent("Mira Okafor", "Person", "Mira Okafor is a curator"),
            ent("Dana", "Person", "Dana likes tea"),
        ],
        vec![
            edge(
                "Dana Whitfield",
                "Mira Okafor",
                "Dana Whitfield met Mira Okafor",
            ),
            edge("Dana", "Mira Okafor", "Dana waved at Mira Okafor"),
        ],
    )
}

#[tokio::test]
async fn first_name_mention_merges_into_the_full_name_entity() {
    let (ents, edges) = dana_whitfield_and_dana();
    let (r, db, _d) = run(Some(ontology(OntologyMode::Open, true, false)), ents, edges).await;

    assert_eq!(r.dedup_paths.short_name, 1);
    assert_eq!(r.dedup_paths.short_name_ambiguous, 0);
    assert_eq!(names(&db), vec!["Dana Whitfield", "Mira Okafor"]);
    // Every edge points at the one Dana Whitfield entity.
    assert_eq!(
        stored_edges(&db),
        vec![
            ("Dana Whitfield".to_string(), "Mira Okafor".to_string()),
            ("Dana Whitfield".to_string(), "Mira Okafor".to_string()),
        ]
    );
    // The short mention's facts are folded into the full-name summary.
    let dana = entities(&db)
        .into_iter()
        .find(|(n, _)| n == "Dana Whitfield")
        .unwrap();
    assert!(dana.1.contains("sculptor"), "{}", dana.1);
    assert!(dana.1.contains("likes tea"), "{}", dana.1);
}

#[tokio::test]
async fn trailing_punctuation_belongs_to_the_token() {
    let ents = vec![
        ent("Dana W.", "Person", "Dana W. is a sculptor"),
        ent("Dana", "Person", ""),
        ent("Mira Okafor", "Person", ""),
    ];
    let edges = vec![edge("Dana", "Mira Okafor", "Dana waved")];
    let (r, db, _d) = run(Some(ontology(OntologyMode::Open, true, false)), ents, edges).await;
    assert_eq!(r.dedup_paths.short_name, 1);
    assert_eq!(names(&db), vec!["Dana W.", "Mira Okafor"]);
    assert_eq!(
        stored_edges(&db),
        vec![("Dana W.".to_string(), "Mira Okafor".to_string())]
    );
}

#[tokio::test]
async fn two_candidates_leave_everything_alone_and_count_ambiguous() {
    let ents = vec![
        ent("Dana Whitfield", "Person", ""),
        ent("Dana Brandt", "Person", ""),
        ent("Dana", "Person", ""),
    ];
    let edges = vec![
        edge(
            "Dana Whitfield",
            "Dana Brandt",
            "Dana Whitfield knows Dana Brandt",
        ),
        edge("Dana", "Dana Brandt", "Dana waved"),
    ];
    let (r, db, _d) = run(Some(ontology(OntologyMode::Open, true, false)), ents, edges).await;
    assert_eq!(r.dedup_paths.short_name, 0);
    assert_eq!(r.dedup_paths.short_name_ambiguous, 1);
    assert_eq!(names(&db), vec!["Dana", "Dana Brandt", "Dana Whitfield"]);
}

#[tokio::test]
async fn prefix_chain_merges_the_middle_and_flags_the_shortest() {
    let ents = vec![
        ent("Dana", "Person", ""),
        ent("Dana W.", "Person", ""),
        ent("Dana W. Smith", "Person", ""),
    ];
    let (r, db, _d) = run(
        Some(ontology(OntologyMode::Open, true, false)),
        ents,
        vec![],
    )
    .await;
    assert_eq!(r.dedup_paths.short_name, 1);
    assert_eq!(r.dedup_paths.short_name_ambiguous, 1);
    assert_eq!(names(&db), vec!["Dana", "Dana W. Smith"]);
}

#[tokio::test]
async fn unchanged_without_the_flag_or_on_another_type() {
    // Flag unset everywhere.
    let (ents, edges) = dana_whitfield_and_dana();
    let (r, db, _d) = run(
        Some(ontology(OntologyMode::Open, false, false)),
        ents,
        edges,
    )
    .await;
    assert_eq!(r.dedup_paths.short_name, 0);
    assert_eq!(r.dedup_paths.short_name_ambiguous, 0);
    assert_eq!(names(&db), vec!["Dana", "Dana Whitfield", "Mira Okafor"]);

    // No ontology at all.
    let (ents, edges) = dana_whitfield_and_dana();
    let (r, db, _d) = run(None, ents, edges).await;
    assert_eq!(r.dedup_paths.short_name, 0);
    assert_eq!(names(&db), vec!["Dana", "Dana Whitfield", "Mira Okafor"]);

    // Flag on Person only: Organization "Acme" / "Acme Corp" are not merged.
    let ents = vec![
        ent("Acme Corp", "Organization", ""),
        ent("Acme", "Organization", ""),
    ];
    let (r, db, _d) = run(
        Some(ontology(OntologyMode::Open, true, false)),
        ents,
        vec![],
    )
    .await;
    assert_eq!(r.dedup_paths.short_name, 0);
    assert_eq!(r.dedup_paths.short_name_ambiguous, 0);
    assert_eq!(names(&db), vec!["Acme", "Acme Corp"]);

    // ...but they merge when Organization opts in.
    let ents = vec![
        ent("Acme Corp", "Organization", ""),
        ent("Acme", "Organization", ""),
    ];
    let (r, db, _d) = run(
        Some(ontology(OntologyMode::Open, false, true)),
        ents,
        vec![],
    )
    .await;
    assert_eq!(r.dedup_paths.short_name, 1);
    assert_eq!(names(&db), vec!["Acme Corp"]);
}

#[tokio::test]
async fn open_mode_raw_type_labels_are_normalized_before_the_flag_lookup() {
    let ents = vec![
        ent("Dana Whitfield", "person", ""),
        ent("Dana", "PERSON", ""),
    ];
    let (r, db, _d) = run(
        Some(ontology(OntologyMode::Open, true, false)),
        ents,
        vec![],
    )
    .await;
    assert_eq!(r.dedup_paths.short_name, 1);
    assert_eq!(names(&db), vec!["Dana Whitfield"]);
}

#[tokio::test]
async fn works_in_strict_mode() {
    let (ents, edges) = dana_whitfield_and_dana();
    let (r, db, _d) = run(
        Some(ontology(OntologyMode::Strict, true, false)),
        ents,
        edges,
    )
    .await;
    assert_eq!(r.dedup_paths.short_name, 1);
    assert_eq!(names(&db), vec!["Dana Whitfield", "Mira Okafor"]);
}

#[tokio::test]
async fn name_shared_with_another_type_is_not_attributable_so_nothing_merges() {
    let ents = vec![
        ent("Dana Whitfield", "Person", ""),
        ent("Dana", "Person", ""),
        ent("Dana", "Organization", ""),
    ];
    let (r, db, _d) = run(
        Some(ontology(OntologyMode::Open, true, false)),
        ents,
        vec![],
    )
    .await;
    assert_eq!(r.dedup_paths.short_name, 0);
    assert_eq!(r.dedup_paths.short_name_ambiguous, 1);
    assert_eq!(names(&db).len(), 3);
}

#[tokio::test]
async fn edge_between_two_mentions_of_one_entity_is_dropped() {
    let ents = vec![
        ent("Dana Whitfield", "Person", ""),
        ent("Dana", "Person", ""),
        ent("Mira Okafor", "Person", ""),
    ];
    let edges = vec![
        edge("Dana", "Dana Whitfield", "Dana is Dana Whitfield"),
        edge(
            "Dana Whitfield",
            "Mira Okafor",
            "Dana Whitfield met Mira Okafor",
        ),
    ];
    let (r, db, _d) = run(Some(ontology(OntologyMode::Open, true, false)), ents, edges).await;
    assert_eq!(r.dedup_paths.short_name, 1);
    assert_eq!(
        stored_edges(&db),
        vec![("Dana Whitfield".to_string(), "Mira Okafor".to_string())]
    );
}

#[tokio::test]
async fn merged_full_name_entity_still_resolves_against_the_graph() {
    let (db, _d) = make_db();
    let first = ExtractionResult {
        entities: vec![ent(
            "Dana Whitfield",
            "Person",
            "Dana Whitfield is a sculptor",
        )],
        edges: vec![],
    };
    let second = ExtractionResult {
        entities: vec![
            ent("Dana Whitfield", "Person", "Dana Whitfield returned"),
            ent("Dana", "Person", "Dana waved"),
            ent("Mira Okafor", "Person", ""),
        ],
        edges: vec![edge("Dana", "Mira Okafor", "Dana waved at Mira Okafor")],
    };
    let state = make_state(
        Arc::clone(&db),
        Some(ontology(OntologyMode::Open, true, false)),
        vec![first, second],
    );
    let r1 = ingest(&state, "ep-1").await;
    assert_eq!(r1.dedup_paths.short_name, 0);
    let r2 = ingest(&state, "ep-2").await;
    assert_eq!(r2.dedup_paths.short_name, 1);
    // The full-name entity took the normal exact-name path against the graph.
    assert_eq!(r2.dedup_paths.exact_name, 1);
    assert_eq!(names(&db), vec!["Dana Whitfield", "Mira Okafor"]);
    assert_eq!(
        stored_edges(&db),
        vec![("Dana Whitfield".to_string(), "Mira Okafor".to_string())]
    );
}

#[tokio::test]
async fn counters_appear_in_the_serialized_dedup_paths() {
    let (ents, edges) = dana_whitfield_and_dana();
    let (r, _db, _d) = run(Some(ontology(OntologyMode::Open, true, false)), ents, edges).await;
    let v = serde_json::to_value(&r.dedup_paths).unwrap();
    assert_eq!(v["short_name"], 1);
    assert_eq!(v["short_name_ambiguous"], 0);
}
