// Integration tests for commit-time re-resolution of new entities (issue #1005, ADR-1005).
//
// Two chunks that both mention the same *new* entity are held until both have finished their
// lock-free Phase B (each reports `awaiting_write_lock`), then released to commit one after the
// other. Without the commit-time re-check both insert the entity; with it the second binds to the
// first's. The test takes `write_lock` itself to hold both at the gate, so no new hook is needed.
//
// Which chunk commits first is up to the lock, so assertions are on totals, not on which chunk
// reports the rebind.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arc_swap::ArcSwapOption;
use lcg_core::{
    app_state::{AppState, OntologyDriftState},
    db::Db,
    deadline::PhaseCell,
    dedup_adapter::PassthroughDedupAdapter,
    embedder::MockEmbedder,
    episode::{self, AddEpisodeResult, EpisodeOpts},
    extractor::ConfigurableExtractor,
    telemetry::{NoopSink, TelemetrySink},
    types::{ExtractedEdge, ExtractedEntity, ExtractionResult, SourceType},
    EntityRow, WalReplayer, WalWriter,
};
use tempfile::TempDir;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

const DIM: usize = 4;
const REF_TIME: &str = "2026-01-01T00:00:00Z";
const GRP: &str = "liminis";

struct Fixture {
    db: Arc<Db>,
    write_lock: Arc<RwLock<()>>,
    wal_writers: Arc<Mutex<HashMap<String, WalWriter>>>,
    wal_dir: TempDir,
    _db_dir: TempDir,
}

fn fixture() -> Fixture {
    let db_dir = TempDir::new().unwrap();
    let wal_dir = TempDir::new().unwrap();
    let db = Arc::new(Db::open(db_dir.path().join("test.db").to_str().unwrap()).unwrap());
    {
        let conn = db.connect().unwrap();
        conn.init_schema(DIM).unwrap();
        conn.create_entity_lookup_key_index().unwrap();
    }
    let writer = WalWriter::new(wal_dir.path(), 10_000, 0).unwrap();
    Fixture {
        db,
        write_lock: Arc::new(RwLock::new(())),
        wal_writers: Arc::new(Mutex::new(HashMap::from([(GRP.to_string(), writer)]))),
        wal_dir,
        _db_dir: db_dir,
    }
}

/// A state over the fixture's shared database, write lock and WAL writer, with its own extractor.
fn state_for(fx: &Fixture, extraction: ExtractionResult) -> Arc<AppState> {
    let sink: Arc<dyn TelemetrySink> = Arc::new(NoopSink);
    Arc::new(AppState {
        db: ArcSwapOption::from(Some(Arc::clone(&fx.db))),
        degraded_reason: Arc::new(Mutex::new(None)),
        embedder: Arc::new(MockEmbedder::new(DIM)),
        extractor: Arc::new(ConfigurableExtractor::new(vec![extraction])),
        dedup: Arc::new(PassthroughDedupAdapter),
        write_lock: Arc::clone(&fx.write_lock),
        sink,
        db_path: "test.db".to_string(),
        wal_root: Some(fx.wal_dir.path().to_path_buf()),
        wal_max_events_per_file: 10_000,
        wal_max_bytes_per_file: 5 * 1024 * 1024,
        embedding_model: "test".to_string(),
        wal_writers: Arc::clone(&fx.wal_writers),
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

fn extraction(entities: &[(&str, &str)], edges: &[(&str, &str, &str)]) -> ExtractionResult {
    ExtractionResult {
        entities: entities
            .iter()
            .map(|(n, s)| ExtractedEntity {
                name: n.to_string(),
                entity_type: "Entity".to_string(),
                summary: s.to_string(),
                original_entity_type: None,
            })
            .collect(),
        edges: edges
            .iter()
            .map(|(src, dst, fact)| ExtractedEdge {
                source_name: src.to_string(),
                target_name: dst.to_string(),
                fact: fact.to_string(),
                relation_type: None,
                valid_at: None,
                invalid_at: None,
                original_relation_type: None,
            })
            .collect(),
    }
}

type Handle = tokio::task::JoinHandle<Result<AddEpisodeResult, lcg_core::Error>>;

/// Starts one ingest in the background and returns it with its phase cell.
fn spawn_ingest(state: Arc<AppState>, name: &'static str) -> (Handle, PhaseCell) {
    let cell = PhaseCell::default();
    let opts = EpisodeOpts {
        phase: Some(cell.clone()),
        ..Default::default()
    };
    let handle = tokio::spawn(episode::add_episode_with_opts(
        state,
        name,
        "body",
        "test",
        "test source",
        REF_TIME,
        GRP,
        SourceType::Text,
        None,
        "",
        opts,
    ));
    (handle, cell)
}

/// Waits (bounded) until every cell reads `awaiting_write_lock`: Phase B is done for each.
async fn wait_until_awaiting_lock(cells: &[&PhaseCell]) {
    for _ in 0..600 {
        if cells.iter().all(|c| c.get() == "awaiting_write_lock") {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("chunks never reached awaiting_write_lock");
}

async fn join(h: Handle) -> AddEpisodeResult {
    tokio::time::timeout(Duration::from_secs(60), h)
        .await
        .expect("ingest timed out")
        .expect("ingest task panicked")
        .expect("ingest failed")
}

fn seeded_entity(uuid: &str, name: &str, aliases: &[&str]) -> EntityRow {
    EntityRow {
        uuid: uuid.to_string(),
        name: name.to_string(),
        group_id: GRP.to_string(),
        kind: "Entity".to_string(),
        labels: vec!["Entity".to_string()],
        created_at: REF_TIME.to_string(),
        name_embedding: vec![0.0; DIM],
        summary_embedding: vec![0.0; DIM],
        summary: String::new(),
        attributes: "{}".to_string(),
        aliases: aliases.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    }
}

fn count_named(db: &Db, name: &str) -> usize {
    db.connect()
        .unwrap()
        .count_entities_by_name_ci(name, GRP)
        .unwrap()
}

/// Two chunks, each holding a new `Quill Project`, both past Phase B before either commits.
#[tokio::test]
async fn concurrent_chunks_converge_on_one_entity() {
    let fx = fixture();
    let s1 = state_for(
        &fx,
        extraction(
            &[
                ("Quill Project", "Quill Project is a writing tool."),
                ("Alice", "Alice leads."),
            ],
            &[("Alice", "Quill Project", "Alice leads Quill Project")],
        ),
    );
    let s2 = state_for(
        &fx,
        extraction(
            &[
                ("quill project", "A different summary of the project."),
                ("Bob", "Bob reviews."),
            ],
            &[("Bob", "quill project", "Bob reviews Quill Project")],
        ),
    );

    let gate = fx.write_lock.write().await;
    let (h1, c1) = spawn_ingest(s1, "chunk-1");
    let (h2, c2) = spawn_ingest(s2, "chunk-2");
    wait_until_awaiting_lock(&[&c1, &c2]).await;
    drop(gate);
    let (r1, r2) = (join(h1).await, join(h2).await);

    // Exactly one Quill Project, both episodes mention it, the rebind is counted once in total.
    assert_eq!(
        count_named(&fx.db, "Quill Project"),
        1,
        "exact-name duplicate"
    );
    assert_eq!(
        r1.dedup_paths.commit_rebind + r2.dedup_paths.commit_rebind,
        1,
        "commit_rebind must total 1 (r1={:?}, r2={:?})",
        r1.dedup_paths,
        r2.dedup_paths
    );
    assert_eq!(
        r1.dedup_paths.commit_rebind_ambiguous + r2.dedup_paths.commit_rebind_ambiguous,
        0
    );

    let conn = fx.db.connect().unwrap();
    let qp = conn
        .get_entity_by_name_ci("Quill Project", GRP, "Entity")
        .unwrap()
        .unwrap();
    let mentioning: HashSet<String> = conn
        .entity_mention_rows(std::slice::from_ref(&qp.uuid))
        .unwrap()
        .into_iter()
        .map(|m| m.episode_uuid)
        .collect();
    assert_eq!(
        mentioning,
        HashSet::from([r1.episode_uuid.clone(), r2.episode_uuid.clone()]),
        "both episodes must MENTION the single entity"
    );

    // No LLM/embedder call under the lock: both summaries were non-empty, so the second commit
    // links only and the stored summary is exactly one of the two extracted ones.
    assert!(
        qp.summary == "Quill Project is a writing tool."
            || qp.summary == "A different summary of the project.",
        "summary must be one chunk's text, got {:?}",
        qp.summary
    );

    // Edges from both chunks land on the single entity, each with its own episode as provenance.
    let alice = conn
        .get_entity_by_name_ci("Alice", GRP, "Entity")
        .unwrap()
        .unwrap();
    let bob = conn
        .get_entity_by_name_ci("Bob", GRP, "Entity")
        .unwrap()
        .unwrap();
    let edges = conn
        .sibling_edge_rows(
            &[GRP.to_string()],
            &[alice.uuid.clone(), bob.uuid.clone()],
            std::slice::from_ref(&qp.uuid),
        )
        .unwrap();
    assert_eq!(edges.len(), 2, "one edge per chunk onto the one entity");
    for e in &edges {
        assert_eq!(e.target_uuid, qp.uuid);
        let expected = if e.source_uuid == alice.uuid {
            &r1.episode_uuid
        } else {
            &r2.episode_uuid
        };
        assert_eq!(&e.episodes, &vec![expected.clone()], "edge provenance");
    }
    assert_eq!(conn.list_relationships(Some(&[GRP]), 100).unwrap().len(), 2);

    // A WAL rebuild reproduces the same entities and edges.
    let live_entities: HashSet<(String, String)> = conn
        .list_entities(Some(&[GRP]), 100)
        .unwrap()
        .into_iter()
        .map(|e| (e.uuid, e.name))
        .collect();
    let live_edges: HashSet<(String, String, String)> = conn
        .list_relationships(Some(&[GRP]), 100)
        .unwrap()
        .into_iter()
        .map(|e| (e.uuid, e.source_node_uuid, e.target_node_uuid))
        .collect();
    let replay_dir = TempDir::new().unwrap();
    let replay_db = Db::open(replay_dir.path().join("replay.db").to_str().unwrap()).unwrap();
    let rconn = replay_db.connect().unwrap();
    rconn.init_schema(DIM).unwrap();
    WalReplayer::new(fx.wal_dir.path())
        .replay(&rconn, lcg_core::zero_vector_embed_fn(DIM), DIM)
        .unwrap();
    let replayed_entities: HashSet<(String, String)> = rconn
        .list_entities(Some(&[GRP]), 100)
        .unwrap()
        .into_iter()
        .map(|e| (e.uuid, e.name))
        .collect();
    let replayed_edges: HashSet<(String, String, String)> = rconn
        .list_relationships(Some(&[GRP]), 100)
        .unwrap()
        .into_iter()
        .map(|e| (e.uuid, e.source_node_uuid, e.target_node_uuid))
        .collect();
    assert_eq!(live_entities, replayed_entities, "WAL rebuild entities");
    assert_eq!(live_edges, replayed_edges, "WAL rebuild edges");
}

/// A name that is an alias of an entity a concurrent ingest committed is bound to it.
#[tokio::test]
async fn alias_of_concurrently_committed_entity_rebinds() {
    let fx = fixture();
    let s = state_for(
        &fx,
        extraction(&[("Q Project", "Q Project is short for Quill.")], &[]),
    );
    let gate = fx.write_lock.write().await;
    let (h, c) = spawn_ingest(s, "chunk-alias");
    wait_until_awaiting_lock(&[&c]).await;
    // The "other ingest" commits an entity holding the alias after our Phase B.
    fx.db
        .connect()
        .unwrap()
        .insert_entity(&seeded_entity("quill-1", "Quill Project", &["Q Project"]))
        .unwrap();
    drop(gate);
    let r = join(h).await;

    assert_eq!(r.dedup_paths.commit_rebind, 1);
    assert_eq!(r.dedup_paths.commit_rebind_ambiguous, 0);
    assert_eq!(
        count_named(&fx.db, "Q Project"),
        0,
        "no entity named by the alias"
    );
    assert_eq!(count_named(&fx.db, "Quill Project"), 1);
    let conn = fx.db.connect().unwrap();
    let mentions = conn.entity_mention_rows(&["quill-1".to_string()]).unwrap();
    assert_eq!(mentions.len(), 1);
    assert_eq!(mentions[0].episode_uuid, r.episode_uuid);
    // The seeded entity had no summary, so the incoming one is used verbatim.
    let quill = conn
        .get_entity_by_name_ci("Quill Project", GRP, "Entity")
        .unwrap()
        .unwrap();
    assert_eq!(quill.summary, "Q Project is short for Quill.");
}

/// Two committed holders of the name: no guess — insert as before and count it.
#[tokio::test]
async fn ambiguous_holders_insert_and_count() {
    let fx = fixture();
    let s = state_for(&fx, extraction(&[("Quill Project", "A summary.")], &[]));
    let gate = fx.write_lock.write().await;
    let (h, c) = spawn_ingest(s, "chunk-ambiguous");
    wait_until_awaiting_lock(&[&c]).await;
    let conn = fx.db.connect().unwrap();
    conn.insert_entity(&seeded_entity("quill-a", "Quill Project", &[]))
        .unwrap();
    conn.insert_entity(&seeded_entity("quill-b", "Quill Project", &[]))
        .unwrap();
    drop(gate);
    let r = join(h).await;

    assert_eq!(r.dedup_paths.commit_rebind, 0);
    assert_eq!(r.dedup_paths.commit_rebind_ambiguous, 1);
    assert_eq!(count_named(&fx.db, "Quill Project"), 3, "inserted as today");
}

/// One request at a time never finds a new match: the new counters stay 0 and the second ingest
/// of a name is a plain Phase B `exact_name` merge.
#[tokio::test]
async fn sequential_ingest_leaves_new_counters_at_zero() {
    let fx = fixture();
    let s1 = state_for(&fx, extraction(&[("Quill Project", "Summary one.")], &[]));
    let s2 = state_for(&fx, extraction(&[("Quill Project", "Summary two.")], &[]));
    let (h1, _c1) = spawn_ingest(s1, "seq-1");
    let r1 = join(h1).await;
    let (h2, _c2) = spawn_ingest(s2, "seq-2");
    let r2 = join(h2).await;

    for r in [&r1, &r2] {
        assert_eq!(r.dedup_paths.commit_rebind, 0);
        assert_eq!(r.dedup_paths.commit_rebind_ambiguous, 0);
    }
    assert_eq!(r2.dedup_paths.exact_name, 1);
    assert_eq!(count_named(&fx.db, "Quill Project"), 1);
}

/// A name Phase B already counted as `alias_ambiguous` is not counted again at commit, and the
/// same name twice within one extraction keeps inserting both (intra-episode behaviour unchanged).
#[tokio::test]
async fn alias_ambiguous_is_not_double_counted_and_intra_episode_duplicates_unchanged() {
    let fx = fixture();
    {
        let conn = fx.db.connect().unwrap();
        conn.insert_entity(&seeded_entity("holder-a", "Alpha", &["Shared"]))
            .unwrap();
        conn.insert_entity(&seeded_entity("holder-b", "Beta", &["Shared"]))
            .unwrap();
    }
    let s = state_for(
        &fx,
        extraction(
            &[
                ("Shared", "An ambiguous alias."),
                ("Twin", "First twin."),
                ("Twin", "Second twin."),
            ],
            &[],
        ),
    );
    let (h, _c) = spawn_ingest(s, "seq-ambiguous-alias");
    let r = join(h).await;

    assert_eq!(r.dedup_paths.alias_ambiguous, 1);
    assert_eq!(r.dedup_paths.commit_rebind, 0);
    assert_eq!(r.dedup_paths.commit_rebind_ambiguous, 0);
    assert_eq!(count_named(&fx.db, "Twin"), 2);
}
