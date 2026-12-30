//! Document-scoped short-name resolution (#973, ADR-0973): a first-name mention in a later section
//! of a document resolves to the one full-name entity the document's live episodes already
//! mention. Deterministic: canned extractor output (FIFO, one extraction per unit / episode), one-
//! hot name embeddings so nothing dedup-merges unless the document scope says so.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwapOption;
use lcg_core::{
    app_state::{AppState, OntologyDriftState},
    db::Db,
    dedup_adapter::PassthroughDedupAdapter,
    embedder::NameMapEmbedder,
    episode::{self, AddEpisodeResult, EpisodeOpts},
    extractor::ConfigurableExtractor,
    handlers,
    ipc::IpcRequest,
    ontology::{compute_ancestor_map, EntityTypeDef, Ontology, OntologyMode, RelationTypeDef},
    origin::Origin,
    telemetry::{NoopSink, TelemetrySink},
    types::{ExtractedEdge, ExtractedEntity, ExtractionResult, SourceType},
    WalReplayer, WalWriter,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

const DIM: usize = 16;
const G: &str = "grp";
const NAMES: [&str; 8] = [
    "Dana Whitfield",
    "Dana Brandt",
    "Dana",
    "Bob Stone",
    "Acme Corp",
    "Acme",
    "Mira Okafor",
    "Eve",
];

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

fn ontology(person_flag: bool) -> Ontology {
    let entity_types = vec![etype("Person", person_flag), etype("Organization", false)];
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
            literal_object: true,
            literal_target: false,
        }],
        ancestor_map,
    }
}

fn vectors() -> HashMap<String, Vec<f32>> {
    NAMES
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
    wal: Option<&Path>,
    person_flag: bool,
    extractions: Vec<ExtractionResult>,
) -> Arc<AppState> {
    let sink: Arc<dyn TelemetrySink> = Arc::new(NoopSink);
    let writers: HashMap<String, WalWriter> = wal
        .and_then(|d| WalWriter::new(d, 10_000, 5 * 1024 * 1024).ok())
        .map(|w| (G.to_string(), w))
        .into_iter()
        .collect();
    Arc::new(AppState {
        db: ArcSwapOption::from(Some(db)),
        degraded_reason: Arc::new(Mutex::new(None)),
        embedder: Arc::new(NameMapEmbedder::new(DIM, vectors())),
        extractor: Arc::new(ConfigurableExtractor::new(extractions)),
        dedup: Arc::new(PassthroughDedupAdapter),
        write_lock: Arc::new(RwLock::new(())),
        sink,
        db_path: "test.db".to_string(),
        wal_root: wal.map(Path::to_path_buf),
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
        ontology: Some(Arc::new(ontology(person_flag))),
        ontology_drift: Arc::new(Mutex::new(OntologyDriftState::default())),
        group_ontologies: Arc::new(Mutex::new(HashMap::new())),
        search_stages: Default::default(),
        chunk_inflight: Default::default(),
        embedding_cache: Arc::new(lcg_core::EmbeddingCache::new()),
    })
}

fn fresh_db() -> (Arc<Db>, TempDir) {
    let dir = TempDir::new().unwrap();
    let db = Arc::new(Db::open(dir.path().join("sd.db").to_str().unwrap()).unwrap());
    db.connect().unwrap().init_schema(DIM).unwrap();
    (db, dir)
}

fn ent(name: &str, ty: &str, summary: &str) -> ExtractedEntity {
    ExtractedEntity {
        name: name.to_string(),
        entity_type: ty.to_string(),
        summary: summary.to_string(),
        original_entity_type: None,
    }
}

fn person(name: &str) -> ExtractedEntity {
    ent(name, "Person", &format!("{name} is a person"))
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

fn ex(entities: Vec<ExtractedEntity>, edges: Vec<ExtractedEdge>) -> ExtractionResult {
    ExtractionResult { entities, edges }
}

/// One episode through `add_episode_with_opts`.
async fn episode_in(
    state: &Arc<AppState>,
    name: &str,
    doc_id: Option<&str>,
    origin: Option<Origin>,
) -> AddEpisodeResult {
    episode::add_episode_with_opts(
        Arc::clone(state),
        name,
        "body",
        "test",
        "test source",
        "2026-01-01T00:00:00Z",
        G,
        SourceType::Text,
        None,
        "",
        EpisodeOpts {
            doc_id: doc_id.map(str::to_string),
            origin,
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

async fn process_document(state: &Arc<AppState>, doc_id: &str, content: &str) -> Value {
    let req = IpcRequest {
        jsonrpc: "2.0".to_string(),
        id: json!(1),
        method: "knowledge_process_document".to_string(),
        params: json!({ "extraction_concurrency": 1,
            "doc_id": doc_id,
            "group_id": G,
            "content": content,
            "reference_time": "2026-11-01T00:00:00Z",
        }),
    };
    let v = serde_json::to_value(handlers::dispatch(req, Arc::clone(state), None).await).unwrap();
    assert!(v.get("error").is_none(), "errored: {v}");
    v["result"].clone()
}

/// `(name, summary, aliases)` of every stored entity, sorted.
fn entities(db: &Arc<Db>) -> Vec<(String, String, Vec<String>)> {
    let mut v: Vec<_> = db
        .connect()
        .unwrap()
        .get_entities_by_group_ids(Some(&[G]))
        .unwrap()
        .into_iter()
        .map(|e| (e.name, e.summary, e.aliases))
        .collect();
    v.sort();
    v
}

fn names(db: &Arc<Db>) -> Vec<String> {
    entities(db).into_iter().map(|(n, _, _)| n).collect()
}

/// Stored edges as `(source name, target name, fact)`, sorted.
fn stored_edges(db: &Arc<Db>) -> Vec<(String, String, String)> {
    let conn = db.connect().unwrap();
    let by_uuid: HashMap<String, String> = conn
        .get_entities_by_group_ids(Some(&[G]))
        .unwrap()
        .into_iter()
        .map(|e| (e.uuid, e.name))
        .collect();
    let mut v: Vec<_> = conn
        .get_edges_by_group_ids(Some(&[G]))
        .unwrap()
        .into_iter()
        .map(|e| {
            (
                by_uuid[&e.source_node_uuid].clone(),
                by_uuid[&e.target_node_uuid].clone(),
                e.fact,
            )
        })
        .collect();
    v.sort();
    v
}

fn dp(result: &Value, key: &str) -> u64 {
    result["dedup_paths"][key]
        .as_u64()
        .unwrap_or_else(|| panic!("dedup_paths.{key} missing: {result}"))
}

const THREE: &str = "## One\n\nDana Whitfield founded Acme Corp.\n\n## Two\n\nDana met Bob Stone.\n\n## Three\n\nDana left.\n";

/// Section 1 names "Dana Whitfield"; sections 2 and 3 only "Dana".
fn three_sections() -> Vec<ExtractionResult> {
    vec![
        ex(
            vec![person("Dana Whitfield"), person("Bob Stone")],
            vec![edge(
                "Dana Whitfield",
                "Bob Stone",
                "Dana Whitfield hired Bob",
            )],
        ),
        ex(
            vec![person("Dana"), person("Bob Stone")],
            vec![edge("Dana", "Bob Stone", "Dana met Bob")],
        ),
        ex(
            vec![person("Dana"), person("Bob Stone")],
            vec![edge("Dana", "Bob Stone", "Dana left Bob")],
        ),
    ]
}

/// AC1: one Person, every edge points at it, `short_name_document` is 2, `aliases` is `[]`.
#[tokio::test]
async fn first_name_in_later_sections_resolves_to_the_full_name() {
    let (db, _d) = fresh_db();
    let state = make_state(Arc::clone(&db), None, true, three_sections());
    let r = process_document(&state, "note-1", THREE).await;
    assert_eq!(r["extraction_calls"], 3, "{r}");

    assert_eq!(dp(&r, "short_name_document"), 2, "{r}");
    assert_eq!(dp(&r, "short_name_ambiguous"), 0, "{r}");
    assert_eq!(dp(&r, "short_name"), 0, "{r}");
    assert_eq!(names(&db), vec!["Bob Stone", "Dana Whitfield"]);
    let dana = entities(&db)
        .into_iter()
        .find(|(n, _, _)| n == "Dana Whitfield")
        .unwrap();
    assert!(dana.2.is_empty(), "no alias is recorded: {:?}", dana.2);
    assert!(
        stored_edges(&db)
            .iter()
            .all(|(s, t, _)| s == "Dana Whitfield" && t == "Bob Stone"),
        "{:?}",
        stored_edges(&db)
    );
    assert_eq!(stored_edges(&db).len(), 3);
}

/// AC2: two full names in the document and a bare "Dana" later: nothing merges.
#[tokio::test]
async fn two_full_names_make_the_first_name_ambiguous() {
    let (db, _d) = fresh_db();
    let state = make_state(
        Arc::clone(&db),
        None,
        true,
        vec![
            ex(vec![person("Dana Whitfield")], vec![]),
            ex(vec![person("Dana Brandt")], vec![]),
            ex(
                vec![person("Dana"), person("Bob Stone")],
                vec![edge("Dana", "Bob Stone", "Dana met Bob")],
            ),
        ],
    );
    let r = process_document(
        &state,
        "note-2",
        "## One\n\nDana Whitfield.\n\n## Two\n\nDana Brandt.\n\n## Three\n\nDana met Bob.\n",
    )
    .await;
    assert_eq!(dp(&r, "short_name_document"), 0, "{r}");
    assert_eq!(dp(&r, "short_name_ambiguous"), 1, "{r}");
    assert_eq!(
        names(&db),
        vec!["Bob Stone", "Dana", "Dana Brandt", "Dana Whitfield"]
    );
}

/// AC3: no flag, a type without the flag, and an episode with no `doc_id` behave as before.
#[tokio::test]
async fn unchanged_without_the_flag_on_other_types_and_without_a_doc_id() {
    // Flag unset on Person.
    let (db, _d) = fresh_db();
    let state = make_state(Arc::clone(&db), None, false, three_sections());
    let r = process_document(&state, "note-1", THREE).await;
    assert_eq!(dp(&r, "short_name_document"), 0, "{r}");
    assert_eq!(dp(&r, "short_name_ambiguous"), 0, "{r}");
    assert_eq!(names(&db), vec!["Bob Stone", "Dana", "Dana Whitfield"]);

    // A type without the flag (Organization), flag on for Person.
    let (db, _d) = fresh_db();
    let org = |n: &str| ent(n, "Organization", "an org");
    let state = make_state(
        Arc::clone(&db),
        None,
        true,
        vec![
            ex(vec![org("Acme Corp")], vec![]),
            ex(vec![org("Acme")], vec![]),
        ],
    );
    let r = process_document(
        &state,
        "note-3",
        "## One\n\nAcme Corp.\n\n## Two\n\nAcme.\n",
    )
    .await;
    assert_eq!(dp(&r, "short_name_document"), 0, "{r}");
    assert_eq!(names(&db), vec!["Acme", "Acme Corp"]);

    // No doc_id: two independent episodes never resolve to each other.
    let (db, _d) = fresh_db();
    let state = make_state(
        Arc::clone(&db),
        None,
        true,
        vec![
            ex(vec![person("Dana Whitfield")], vec![]),
            ex(vec![person("Dana")], vec![]),
        ],
    );
    episode_in(&state, "e1", None, None).await;
    let r = episode_in(&state, "e2", None, None).await;
    assert_eq!(r.dedup_paths.short_name_document, 0);
    assert_eq!(names(&db), vec!["Dana", "Dana Whitfield"]);
}

/// A leftover entity with exactly the short name is no candidate for it: the exact-name step
/// resolves it, as before.
#[tokio::test]
async fn a_leftover_entity_with_the_same_name_is_not_a_candidate() {
    let (db, _d) = fresh_db();
    let state = make_state(
        Arc::clone(&db),
        None,
        true,
        vec![
            ex(vec![person("Dana")], vec![]),
            ex(vec![person("Dana")], vec![]),
        ],
    );
    episode_in(&state, "leftover", None, None).await;
    let r = episode_in(&state, "e2", Some("note-4"), None).await;
    assert_eq!(r.dedup_paths.short_name_document, 0);
    assert_eq!(r.dedup_paths.exact_name, 1);
    assert_eq!(names(&db), vec!["Dana"]);
}

/// AC4a: a "Dana" in a different document does not resolve to the first document's full name.
#[tokio::test]
async fn other_documents_are_never_candidates() {
    let (db, _d) = fresh_db();
    let state = make_state(
        Arc::clone(&db),
        None,
        true,
        vec![
            ex(vec![person("Dana Whitfield")], vec![]),
            ex(vec![person("Dana")], vec![]),
        ],
    );
    episode_in(&state, "a1", Some("doc-a"), None).await;
    let r = episode_in(&state, "b1", Some("doc-b"), None).await;
    assert_eq!(r.dedup_paths.short_name_document, 0);
    assert_eq!(names(&db), vec!["Dana", "Dana Whitfield"]);
}

const REV1: &str = "## One\n\nDana Whitfield founded Acme Corp.\n\n## Two\n\nDana met Bob Stone.\n\n## Three\n\nEve.\n";

fn rev1_extractions() -> Vec<ExtractionResult> {
    vec![
        ex(vec![person("Dana Whitfield")], vec![]),
        ex(
            vec![person("Dana"), person("Bob Stone")],
            vec![edge("Dana", "Bob Stone", "Dana met Bob")],
        ),
        ex(vec![person("Eve")], vec![]),
    ]
}

/// AC4b: a revision that removes the full-name section and changes a "Dana" section must not
/// resolve "Dana" against the section it is retiring.
#[tokio::test]
async fn a_revision_does_not_resolve_against_episodes_it_retires() {
    let (db, _d) = fresh_db();
    let mut queue = rev1_extractions();
    // Revision 2 extracts only the changed "Two" section.
    queue.push(ex(
        vec![person("Dana"), person("Bob Stone")],
        vec![edge("Dana", "Bob Stone", "Dana met Bob again")],
    ));
    let state = make_state(Arc::clone(&db), None, true, queue);
    let r1 = process_document(&state, "note-5", REV1).await;
    assert_eq!(dp(&r1, "short_name_document"), 1, "{r1}");
    assert_eq!(names(&db), vec!["Bob Stone", "Dana Whitfield", "Eve"]);

    let rev2 = "## Two\n\nDana met Bob Stone again.\n\n## Three\n\nEve.\n";
    let r2 = process_document(&state, "note-5", rev2).await;
    assert_eq!(r2["extraction_calls"], 1, "{r2}");
    assert_eq!(dp(&r2, "short_name_document"), 0, "{r2}");
    assert!(names(&db).contains(&"Dana".to_string()), "{:?}", names(&db));
}

/// AC5: a revision that changes only a first-name section still resolves it to the full-name
/// entity, through the unchanged section's live episode.
#[tokio::test]
async fn a_revision_changing_only_a_first_name_section_still_resolves() {
    let (db, _d) = fresh_db();
    let mut queue = rev1_extractions();
    queue.push(ex(
        vec![person("Dana"), person("Bob Stone")],
        vec![edge("Dana", "Bob Stone", "Dana met Bob again")],
    ));
    let state = make_state(Arc::clone(&db), None, true, queue);
    process_document(&state, "note-6", REV1).await;

    let rev2 = REV1.replace("Dana met Bob Stone.", "Dana met Bob Stone again.");
    let r2 = process_document(&state, "note-6", &rev2).await;
    assert_eq!(r2["extraction_calls"], 1, "{r2}");
    assert_eq!(dp(&r2, "short_name_document"), 1, "{r2}");
    assert_eq!(names(&db), vec!["Bob Stone", "Dana Whitfield", "Eve"]);
}

/// ADR-0752: a derived document's first-name mention that resolves to an entity with a live
/// primary mention only links to it; the entity's summary is left alone.
#[tokio::test]
async fn origin_guard_links_without_rewriting_a_primary_entity() {
    let (db, _d) = fresh_db();
    let state = make_state(
        Arc::clone(&db),
        None,
        true,
        vec![
            ex(
                vec![ent("Dana Whitfield", "Person", "primary summary")],
                vec![],
            ),
            ex(
                vec![ent("Dana Whitfield", "Person", "derived summary")],
                vec![],
            ),
            ex(vec![ent("Dana", "Person", "Dana likes tea")], vec![]),
        ],
    );
    episode_in(&state, "p1", Some("doc-primary"), None).await;
    episode_in(&state, "d1", Some("doc-derived"), Some(Origin::Derived)).await;
    let r = episode_in(&state, "d2", Some("doc-derived"), Some(Origin::Derived)).await;
    assert_eq!(r.dedup_paths.short_name_document, 1);
    assert_eq!(
        entities(&db),
        vec![(
            "Dana Whitfield".to_string(),
            "primary summary".to_string(),
            vec![]
        )]
    );
}

fn replayed(source: &Path) -> (Arc<Db>, TempDir) {
    let dir = TempDir::new().unwrap();
    let db = Arc::new(Db::open(dir.path().join("r.db").to_str().unwrap()).unwrap());
    {
        let conn = db.connect().unwrap();
        conn.init_schema(DIM).unwrap();
        WalReplayer::new(source)
            .replay(&conn, lcg_core::zero_vector_embed_fn(DIM), DIM)
            .unwrap();
    }
    (db, dir)
}

/// AC6: WAL replay reproduces the same graph — the merge is baked into the logged statements.
#[tokio::test]
async fn wal_replay_reproduces_the_document_scope_merges() {
    let (db, _d) = fresh_db();
    let wal = TempDir::new().unwrap();
    let mut queue = rev1_extractions();
    queue.push(ex(
        vec![person("Dana"), person("Bob Stone")],
        vec![edge("Dana", "Bob Stone", "Dana met Bob again")],
    ));
    let state = make_state(Arc::clone(&db), Some(wal.path()), true, queue);
    process_document(&state, "note-7", REV1).await;
    process_document(
        &state,
        "note-7",
        &REV1.replace("Dana met Bob Stone.", "Dana met Bob Stone again."),
    )
    .await;

    let snap = (entities(&db), stored_edges(&db));
    assert_eq!(
        snap.0
            .iter()
            .map(|(n, _, _)| n.as_str())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["Bob Stone", "Dana Whitfield", "Eve"])
    );
    let (db2, _d2) = replayed(wal.path());
    assert_eq!((entities(&db2), stored_edges(&db2)), snap);
}

/// DB-level: the candidate query covers only the document's live episodes, pending ones included,
/// and returns one row per mention.
#[tokio::test]
async fn candidate_query_is_scoped_to_the_documents_live_episodes() {
    let (db, _d) = fresh_db();
    let state = make_state(
        Arc::clone(&db),
        None,
        true,
        vec![
            ex(vec![person("Dana Whitfield"), person("Bob Stone")], vec![]),
            ex(vec![person("Bob Stone")], vec![]),
            ex(vec![person("Mira Okafor")], vec![]),
        ],
    );
    let r1 = episode_in(&state, "a1", Some("doc-a"), None).await;
    let r2 = episode_in(&state, "a2", Some("doc-a"), None).await;
    episode_in(&state, "b1", Some("doc-b"), None).await;

    let conn = db.connect().unwrap();
    let rows = conn.document_mention_candidates(G, "doc-a").unwrap();
    let mut got: Vec<(String, String)> = rows
        .iter()
        .map(|(ep, e)| (ep.clone(), e.name.clone()))
        .collect();
    got.sort();
    let mut want = vec![
        (r1.episode_uuid.clone(), "Bob Stone".to_string()),
        (r1.episode_uuid.clone(), "Dana Whitfield".to_string()),
        (r2.episode_uuid.clone(), "Bob Stone".to_string()),
    ];
    want.sort();
    assert_eq!(got, want);

    // A superseded episode drops out.
    conn.supersede_episodes_by_uuids(
        std::slice::from_ref(&r1.episode_uuid),
        "2026-02-01 00:00:00",
        None,
        "revision",
    )
    .unwrap();
    let rows = conn.document_mention_candidates(G, "doc-a").unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0, r2.episode_uuid);
    assert!(conn
        .document_mention_candidates(G, "no-such-doc")
        .unwrap()
        .is_empty());
}
