//! Group-statement cliques collapsed or flagged at commit (#957, ADR-0957).
//!
//! In ontology mode a statement about a group of people ("A, B, C and D discussed X") is
//! sometimes extracted as every pairwise person-to-person edge, all with one fact text. When an
//! episode's edges contain such a clique — one relation, one normalised fact, every pair of at
//! least three participants — it is dropped if every participant also has an edge to an entity
//! outside the group, and stored flagged `group_statement` otherwise. Deterministic canned
//! extractor output; no live model.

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
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

/// One-hot name vectors need a dimension at least as large as the entity count (a four-person
/// clique plus a topic and a meeting is more than `literal_object_edges`' `DIM = 4`).
const DIM: usize = 8;
const G: &str = "grp";
const NAMES: [&str; 7] = [
    "Alice",
    "Bob",
    "Tomas Kowalski",
    "Lena Moreau",
    "Marlin Core",
    "Carol Ng",
    "Kickoff Meeting",
];
const GROUP: [&str; 4] = ["Alice", "Bob", "Tomas Kowalski", "Lena Moreau"];
const GROUP_FACT: &str = "They discussed the Marlin Core budget";

fn make_db() -> (Arc<Db>, TempDir) {
    let dir = TempDir::new().unwrap();
    let db = Arc::new(Db::open(dir.path().join("grp.db").to_str().unwrap()).unwrap());
    db.connect().unwrap().init_schema(DIM).unwrap();
    (db, dir)
}

fn etype(name: &str) -> EntityTypeDef {
    EntityTypeDef {
        name: name.to_string(),
        description: None,
        parent: None,
        identity: false,
        extract: true,
        short_name_resolution: false,
    }
}

fn rtype(name: &str, src: &[&str], tgt: &[&str]) -> RelationTypeDef {
    RelationTypeDef {
        name: name.to_string(),
        description: None,
        source_types: src.iter().map(|s| s.to_string()).collect(),
        target_types: tgt.iter().map(|s| s.to_string()).collect(),
        inverse_aliases: vec![],
        symmetric: false,
        aliases: vec![],
        keywords: vec![],
        extract: true,
        literal_object: false,
        literal_target: false,
    }
}

/// Person, Project, Event; `DISCUSSED` / `DECIDED` (any → any), `REPORTS_TO (Person → Person)`,
/// `SETS_BUDGET (Person → Project)`.
fn ontology(mode: OntologyMode) -> Ontology {
    let entity_types = vec![etype("Person"), etype("Project"), etype("Event")];
    let ancestor_map = compute_ancestor_map(&entity_types);
    Ontology {
        mode,
        entity_types,
        relation_types: vec![
            rtype("DISCUSSED", &[], &[]),
            rtype("DECIDED", &[], &[]),
            rtype("REPORTS_TO", &["Person"], &["Person"]),
            rtype("SETS_BUDGET", &["Person"], &["Project"]),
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

fn make_state(
    db: Arc<Db>,
    onto: Option<Ontology>,
    extractions: Vec<ExtractionResult>,
    vectors: HashMap<String, Vec<f32>>,
) -> Arc<AppState> {
    let sink: Arc<dyn TelemetrySink> = Arc::new(NoopSink);
    Arc::new(AppState {
        db: ArcSwapOption::from(Some(db)),
        degraded_reason: Arc::new(Mutex::new(None)),
        embedder: Arc::new(NameMapEmbedder::new(DIM, vectors)),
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

fn ent(name: &str) -> ExtractedEntity {
    let ty = match name {
        "Marlin Core" => "Project",
        "Kickoff Meeting" => "Event",
        _ => "Person",
    };
    ExtractedEntity {
        name: name.to_string(),
        entity_type: ty.to_string(),
        summary: format!("{ty} {name}"),
        original_entity_type: None,
    }
}

fn edge(src: &str, dst: &str, rt: Option<&str>, fact: &str) -> ExtractedEdge {
    ExtractedEdge {
        source_name: src.to_string(),
        target_name: dst.to_string(),
        fact: fact.to_string(),
        relation_type: rt.map(str::to_string),
        ..Default::default()
    }
}

/// Every pairwise edge among `people`, one relation, one fact text.
fn clique(people: &[&str], rt: &str, fact: &str) -> Vec<ExtractedEdge> {
    let mut v = Vec::new();
    for (i, a) in people.iter().enumerate() {
        for b in &people[i + 1..] {
            v.push(edge(a, b, Some(rt), fact));
        }
    }
    v
}

/// One distinct-fact edge from each of `people` to `topic`.
fn to_topic(people: &[&str], topic: &str) -> Vec<ExtractedEdge> {
    people
        .iter()
        .map(|p| {
            edge(
                p,
                topic,
                Some("DISCUSSED"),
                &format!("{p} discussed {topic}"),
            )
        })
        .collect()
}

async fn ingest(state: &Arc<AppState>) -> AddEpisodeResult {
    episode::add_episode(
        Arc::clone(state),
        "ep-1",
        "Kickoff meeting. Alice, Bob, Tomas Kowalski and Lena Moreau discussed the Marlin Core budget.",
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

/// A stored edge resolved to names: `(source, relation_type, target, fact, attributes)`.
type Stored = (String, String, String, String, Value);

fn stored_edges(db: &Arc<Db>) -> Vec<Stored> {
    let conn = db.connect().unwrap();
    let names: HashMap<String, String> = conn
        .get_entities_by_group_ids(Some(&[G]))
        .unwrap()
        .into_iter()
        .map(|e| (e.uuid, e.name))
        .collect();
    conn.get_edges_by_group_ids(Some(&[G]))
        .unwrap()
        .into_iter()
        .map(|e| {
            (
                names[&e.source_node_uuid].clone(),
                e.relation_type.clone().unwrap_or_default(),
                names[&e.target_node_uuid].clone(),
                e.fact.clone(),
                serde_json::from_str(&e.attributes).unwrap_or(Value::Null),
            )
        })
        .collect()
}

async fn run(
    onto: Option<Ontology>,
    entities: &[&str],
    edges: Vec<ExtractedEdge>,
) -> (AddEpisodeResult, Vec<Stored>) {
    let (db, _d) = make_db();
    let extraction = ExtractionResult {
        entities: entities.iter().map(|n| ent(n)).collect(),
        edges,
    };
    let state = make_state(Arc::clone(&db), onto, vec![extraction], vectors());
    let r = ingest(&state).await;
    (r, stored_edges(&db))
}

fn flagged(attrs: &Value) -> bool {
    attrs
        .get("group_statement")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn count_fact(edges: &[Stored], fact: &str) -> usize {
    edges.iter().filter(|e| e.3 == fact).count()
}

const ALL: [&str; 6] = [
    "Alice",
    "Bob",
    "Tomas Kowalski",
    "Lena Moreau",
    "Marlin Core",
    "Kickoff Meeting",
];

// A 4-person clique where every participant also has an edge to the topic is collapsed: the six
// pairwise edges are not stored, the four participant→topic edges are.
#[tokio::test]
async fn four_person_clique_with_topic_fallback_is_collapsed() {
    for mode in [OntologyMode::Strict, OntologyMode::Open] {
        let mut edges = clique(&GROUP, "DISCUSSED", GROUP_FACT);
        edges.extend(to_topic(&GROUP, "Marlin Core"));
        let (r, stored) = run(Some(ontology(mode.clone())), &ALL, edges).await;
        assert_eq!(r.edges_group_collapsed, 6, "{mode}");
        assert_eq!(r.edges_group_flagged, 0, "{mode}");
        assert_eq!(r.edges_extracted, 4, "{mode}");
        assert_eq!(stored.len(), 4, "{mode}: {stored:?}");
        assert_eq!(count_fact(&stored, GROUP_FACT), 0, "{mode}");
        assert!(stored
            .iter()
            .all(|e| e.2 == "Marlin Core" && !flagged(&e.4)));
    }
}

// The same clique with no participant→topic edge is kept and flagged, never dropped.
#[tokio::test]
async fn clique_without_fallback_is_flagged_not_dropped() {
    let edges = clique(&GROUP, "DISCUSSED", GROUP_FACT);
    let (r, stored) = run(Some(ontology(OntologyMode::Strict)), &ALL, edges).await;
    assert_eq!(r.edges_group_collapsed, 0);
    assert_eq!(r.edges_group_flagged, 6);
    assert_eq!(r.edges_extracted, 6);
    assert_eq!(stored.len(), 6, "{stored:?}");
    assert!(stored.iter().all(|e| flagged(&e.4)), "{stored:?}");
}

// Only 3 of the 4 participants have an outside edge → flagged, not collapsed; the fallback edges
// that do exist are stored unflagged.
#[tokio::test]
async fn clique_with_partial_fallback_is_flagged() {
    let mut edges = clique(&GROUP, "DISCUSSED", GROUP_FACT);
    edges.extend(to_topic(&GROUP[..3], "Marlin Core"));
    let (r, stored) = run(Some(ontology(OntologyMode::Strict)), &ALL, edges).await;
    assert_eq!((r.edges_group_collapsed, r.edges_group_flagged), (0, 6));
    assert_eq!(stored.len(), 9, "{stored:?}");
    assert_eq!(stored.iter().filter(|e| flagged(&e.4)).count(), 6);
}

// An edge to another participant (not an outside entity) is not a fallback.
#[tokio::test]
async fn edge_to_another_participant_is_not_a_fallback() {
    let mut edges = clique(&GROUP, "DISCUSSED", GROUP_FACT);
    edges.push(edge(
        "Alice",
        "Bob",
        Some("DECIDED"),
        "Alice decided with Bob",
    ));
    edges.extend(to_topic(&GROUP[..2], "Marlin Core"));
    let (r, stored) = run(Some(ontology(OntologyMode::Strict)), &ALL, edges).await;
    assert_eq!((r.edges_group_collapsed, r.edges_group_flagged), (0, 6));
    assert_eq!(stored.len(), 9, "{stored:?}");
}

// A 3-person triangle qualifies.
#[tokio::test]
async fn three_person_triangle_qualifies() {
    let people = &GROUP[..3];
    let mut edges = clique(people, "DISCUSSED", GROUP_FACT);
    edges.extend(to_topic(people, "Kickoff Meeting"));
    let (r, stored) = run(Some(ontology(OntologyMode::Strict)), &ALL, edges).await;
    assert_eq!(r.edges_group_collapsed, 3);
    assert_eq!(stored.len(), 3, "{stored:?}");
}

// Two edges between two people with the same fact text are never a clique.
#[tokio::test]
async fn two_person_pair_is_left_alone() {
    let edges = vec![
        edge("Alice", "Bob", Some("DISCUSSED"), GROUP_FACT),
        edge("Bob", "Alice", Some("DISCUSSED"), GROUP_FACT),
    ];
    let (r, stored) = run(Some(ontology(OntologyMode::Strict)), &ALL, edges).await;
    assert_eq!((r.edges_group_collapsed, r.edges_group_flagged), (0, 0));
    assert_eq!(stored.len(), 2, "{stored:?}");
    assert!(stored.iter().all(|e| !flagged(&e.4)));
}

// Three same-fact edges over four people that are not a complete graph (a path) are untouched.
#[tokio::test]
async fn three_edge_non_complete_set_is_left_alone() {
    let edges = vec![
        edge("Alice", "Bob", Some("DISCUSSED"), GROUP_FACT),
        edge("Bob", "Tomas Kowalski", Some("DISCUSSED"), GROUP_FACT),
        edge(
            "Tomas Kowalski",
            "Lena Moreau",
            Some("DISCUSSED"),
            GROUP_FACT,
        ),
    ];
    let (r, stored) = run(Some(ontology(OntologyMode::Strict)), &ALL, edges).await;
    assert_eq!((r.edges_group_collapsed, r.edges_group_flagged), (0, 0));
    assert_eq!(stored.len(), 3, "{stored:?}");
    assert!(stored.iter().all(|e| !flagged(&e.4)));
}

// An explicit pairwise statement ("Bob reports to Lena Moreau") inside a meeting note whose group
// statement is collapsed is kept and counted in neither counter.
#[tokio::test]
async fn explicit_pairwise_statement_in_meeting_note_is_kept() {
    let mut edges = clique(&GROUP, "DISCUSSED", GROUP_FACT);
    edges.extend(to_topic(&GROUP, "Kickoff Meeting"));
    edges.push(edge(
        "Bob",
        "Lena Moreau",
        Some("REPORTS_TO"),
        "Bob reports to Lena Moreau",
    ));
    let (r, stored) = run(Some(ontology(OntologyMode::Strict)), &ALL, edges).await;
    assert_eq!((r.edges_group_collapsed, r.edges_group_flagged), (6, 0));
    assert_eq!(stored.len(), 5, "{stored:?}");
    let reports: Vec<_> = stored.iter().filter(|e| e.1 == "REPORTS_TO").collect();
    assert_eq!(reports.len(), 1);
    assert!(!flagged(&reports[0].4));
}

// Edges with different relations or fact texts never merge into one clique.
#[tokio::test]
async fn different_relation_or_fact_never_forms_a_clique() {
    let edges = vec![
        edge("Alice", "Bob", Some("DISCUSSED"), GROUP_FACT),
        edge("Bob", "Lena Moreau", Some("DECIDED"), GROUP_FACT),
        edge(
            "Alice",
            "Lena Moreau",
            Some("DISCUSSED"),
            "A different fact",
        ),
    ];
    let (r, stored) = run(Some(ontology(OntologyMode::Strict)), &ALL, edges).await;
    assert_eq!((r.edges_group_collapsed, r.edges_group_flagged), (0, 0));
    assert_eq!(stored.len(), 3, "{stored:?}");
}

// Fact texts differing only in case and whitespace are one fact.
#[tokio::test]
async fn case_and_whitespace_variants_form_one_clique() {
    let edges = vec![
        edge("Alice", "Bob", Some("DISCUSSED"), "They met"),
        edge("Bob", "Lena Moreau", Some("DISCUSSED"), "  they   MET "),
        edge("Alice", "Lena Moreau", Some("DISCUSSED"), "THEY MET"),
    ];
    let (r, stored) = run(Some(ontology(OntologyMode::Strict)), &ALL, edges).await;
    assert_eq!((r.edges_group_collapsed, r.edges_group_flagged), (0, 3));
    assert_eq!(stored.len(), 3);
}

// Two cliques in one episode are judged independently: one collapses, the other is flagged.
#[tokio::test]
async fn two_cliques_are_evaluated_independently() {
    let first = ["Alice", "Bob", "Lena Moreau"];
    let second = ["Tomas Kowalski", "Bob", "Lena Moreau"];
    let mut edges = clique(
        &first,
        "DISCUSSED",
        "Alice, Bob and Lena discussed the budget",
    );
    edges.extend(clique(
        &second,
        "DECIDED",
        "Tomas, Bob and Lena decided the scope",
    ));
    // Alice, Bob and Lena reach the topic; Tomas has no outside edge.
    edges.extend(to_topic(&first, "Marlin Core"));
    let (r, stored) = run(Some(ontology(OntologyMode::Strict)), &ALL, edges).await;
    assert_eq!((r.edges_group_collapsed, r.edges_group_flagged), (3, 3));
    assert_eq!(stored.len(), 6, "{stored:?}");
    assert_eq!(
        stored
            .iter()
            .filter(|e| e.1 == "DECIDED" && flagged(&e.4))
            .count(),
        3
    );
}

// A complete graph plus an extra same-fact edge that is not part of it: only the complete graph
// is the clique.
#[tokio::test]
async fn extra_edge_in_same_bucket_is_unaffected() {
    let mut edges = clique(&GROUP, "DISCUSSED", GROUP_FACT);
    edges.push(edge(
        "Tomas Kowalski",
        "Carol Ng",
        Some("DISCUSSED"),
        GROUP_FACT,
    ));
    let mut names = ALL.to_vec();
    names.push("Carol Ng");
    let (r, stored) = run(Some(ontology(OntologyMode::Strict)), &names, edges).await;
    // The extra edge is an outside edge for Tomas only; the others lack one → flagged.
    assert_eq!((r.edges_group_collapsed, r.edges_group_flagged), (0, 6));
    assert_eq!(stored.len(), 7, "{stored:?}");
    let carol: Vec<_> = stored.iter().filter(|e| e.2 == "Carol Ng").collect();
    assert_eq!(carol.len(), 1);
    assert!(!flagged(&carol[0].4));
}

// Attributes an edge already carries are kept alongside the flag.
#[tokio::test]
async fn flag_is_added_alongside_existing_attributes() {
    // SETS_BUDGET is (Person → Project): person-to-person edges fit neither direction.
    let edges = clique(&GROUP[..3], "SETS_BUDGET", GROUP_FACT);
    let (r, stored) = run(Some(ontology(OntologyMode::Strict)), &ALL, edges).await;
    assert_eq!(r.edges_group_flagged, 3);
    assert_eq!(r.edges_signature_mismatch, 3);
    for e in &stored {
        assert!(flagged(&e.4), "{:?}", e.4);
        assert_eq!(e.4["signature_mismatch"], Value::Bool(true), "{:?}", e.4);
    }
}

// Free-form extraction (no ontology) is untouched: the clique is stored as emitted.
#[tokio::test]
async fn free_form_extraction_is_untouched() {
    let mut edges: Vec<ExtractedEdge> = Vec::new();
    for (i, a) in GROUP.iter().enumerate() {
        for b in &GROUP[i + 1..] {
            edges.push(edge(a, b, None, GROUP_FACT));
        }
    }
    edges.extend(to_topic(&GROUP, "Marlin Core"));
    let (r, stored) = run(None, &ALL, edges).await;
    assert_eq!((r.edges_group_collapsed, r.edges_group_flagged), (0, 0));
    assert_eq!(stored.len(), 10, "{stored:?}");
    assert!(stored.iter().all(|e| !flagged(&e.4)));
}
