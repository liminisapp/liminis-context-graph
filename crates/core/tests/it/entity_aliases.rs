//! Entity aliases (#959, ADR-0959; part B of #952): aliases are stored on entities, recorded by
//! `knowledge_merge_entities` and `same_as` corrections and by the host (`knowledge_assert_entity`)
//! — never by a short-name merge (#972) — and matched by the exact-match step of entity
//! resolution. Deterministic: canned extractor
//! output, orthogonal-or-zero name embeddings, no live model.

use std::collections::{BTreeMap, HashMap};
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
    handlers,
    ipc::IpcRequest,
    ontology::{compute_ancestor_map, EntityTypeDef, Ontology, OntologyMode},
    telemetry::{NoopSink, TelemetrySink},
    types::{ExtractedEntity, ExtractionResult, SourceType},
    WalReplayer, WalWriter,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

const DIM: usize = 4;
const G: &str = "grp";

// ── Fixture ──────────────────────────────────────────────────────────────────

fn person_ontology() -> Ontology {
    let entity_types = vec![EntityTypeDef {
        name: "Person".to_string(),
        description: None,
        parent: None,
        identity: false,
        extract: true,
        short_name_resolution: true,
    }];
    let ancestor_map = compute_ancestor_map(&entity_types);
    Ontology {
        mode: OntologyMode::Open,
        entity_types,
        relation_types: vec![],
        ancestor_map,
    }
}

fn make_state(
    wal_dir: Option<std::path::PathBuf>,
    onto: Option<Ontology>,
    extractions: Vec<Vec<(&str, &str)>>,
) -> (Arc<AppState>, Arc<Db>, TempDir) {
    let dir = TempDir::new().unwrap();
    let db = Arc::new(Db::open(dir.path().join("a.db").to_str().unwrap()).unwrap());
    {
        let conn = db.connect().unwrap();
        conn.init_schema(DIM).unwrap();
        conn.create_vector_indexes().unwrap();
    }
    let writers: HashMap<String, WalWriter> = wal_dir
        .as_ref()
        .and_then(|d| WalWriter::new(d, 10_000, 5 * 1024 * 1024).ok())
        .map(|w| (G.to_string(), w))
        .into_iter()
        .collect();
    let queue: Vec<ExtractionResult> = extractions
        .into_iter()
        .map(|ents| ExtractionResult {
            entities: ents
                .into_iter()
                .map(|(n, t)| ExtractedEntity {
                    name: n.to_string(),
                    entity_type: t.to_string(),
                    summary: format!("{n} summary"),
                    original_entity_type: None,
                })
                .collect(),
            edges: vec![],
        })
        .collect();
    let sink: Arc<dyn TelemetrySink> = Arc::new(NoopSink);
    let state = Arc::new(AppState {
        db: ArcSwapOption::from(Some(Arc::clone(&db))),
        degraded_reason: Arc::new(Mutex::new(None)),
        // Every name embeds to the zero vector, so nothing dedups by similarity: any merge in
        // these tests is by name or alias.
        embedder: Arc::new(NameMapEmbedder::new(DIM, HashMap::new())),
        extractor: Arc::new(ConfigurableExtractor::new(queue)),
        dedup: Arc::new(PassthroughDedupAdapter),
        write_lock: Arc::new(RwLock::new(())),
        sink,
        db_path: "test.db".to_string(),
        wal_root: wal_dir,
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
        ontology: onto.map(Arc::new),
        ontology_drift: Arc::new(Mutex::new(OntologyDriftState::default())),
        group_ontologies: Arc::new(Mutex::new(HashMap::new())),
        search_stages: Default::default(),
        chunk_inflight: Default::default(),
        embedding_cache: Arc::new(lcg_core::EmbeddingCache::new()),
    });
    (state, db, dir)
}

async fn ingest(state: &Arc<AppState>, ep: &str) -> AddEpisodeResult {
    episode::add_episode(
        Arc::clone(state),
        ep,
        "A document about people.",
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

async fn call(method: &str, params: Value, state: &Arc<AppState>) -> Value {
    let req = IpcRequest {
        jsonrpc: "2.0".to_string(),
        id: json!(1),
        method: method.to_string(),
        params,
    };
    let v = serde_json::to_value(handlers::dispatch(req, Arc::clone(state), None).await).unwrap();
    assert!(v.get("error").is_none(), "{method} errored: {v}");
    v["result"].clone()
}

async fn assert_entity(state: &Arc<AppState>, name: &str, aliases: Value) -> Value {
    call(
        "knowledge_assert_entity",
        json!({"name": name, "group_id": G, "labels": ["Entity", "Person"],
               "summary": format!("{name} asserted"), "aliases": aliases}),
        state,
    )
    .await
}

async fn merge(state: &Arc<AppState>, canonical: &str, merged: &[&str]) -> Value {
    call(
        "knowledge_merge_entities",
        json!({"canonical_name": canonical, "alias_names": merged, "group_id": G}),
        state,
    )
    .await
}

/// `name → (aliases, is_merged_tombstone)` for every entity of the group.
fn snapshot(db: &Db) -> BTreeMap<String, (Vec<String>, bool)> {
    db.connect()
        .unwrap()
        .get_entities_by_group_ids(Some(&[G]))
        .unwrap()
        .into_iter()
        .map(|e| (e.name, (e.aliases, e.labels.iter().any(|l| l == "Merged"))))
        .collect()
}

/// Names of the live (non-tombstone) entities.
fn live(db: &Db) -> Vec<String> {
    snapshot(db)
        .into_iter()
        .filter(|(_, (_, merged))| !merged)
        .map(|(n, _)| n)
        .collect()
}

fn aliases_of(db: &Db, name: &str) -> Vec<String> {
    snapshot(db)
        .get(name)
        .unwrap_or_else(|| panic!("no entity {name}"))
        .0
        .clone()
}

fn replayed(source: &std::path::Path) -> (Db, TempDir) {
    let dir = TempDir::new().unwrap();
    let db = Db::open(dir.path().join("r.db").to_str().unwrap()).unwrap();
    {
        let conn = db.connect().unwrap();
        conn.init_schema(DIM).unwrap();
        WalReplayer::new(source)
            .replay(&conn, lcg_core::zero_vector_embed_fn(DIM), DIM)
            .unwrap();
    }
    (db, dir)
}

// ── Recording and resolution ─────────────────────────────────────────────────

/// #972: a short-name merge records no alias. "Dana Whitfield" and "Dana" in episode 1 give one Person
/// with no aliases; a later bare "Dana" does not resolve through an alias and inserts its own
/// entity (document-scoped resolution is #971).
#[tokio::test]
async fn short_name_merge_records_no_alias() {
    let (state, db, _d) = make_state(
        None,
        Some(person_ontology()),
        vec![
            vec![("Dana Whitfield", "Person"), ("Dana", "Person")],
            vec![("Dana", "Person")],
        ],
    );
    let r1 = ingest(&state, "ep-1").await;
    assert_eq!(r1.dedup_paths.short_name, 1);
    assert_eq!(live(&db), vec!["Dana Whitfield"]);
    assert!(aliases_of(&db, "Dana Whitfield").is_empty());

    let r2 = ingest(&state, "ep-2").await;
    assert_eq!(r2.dedup_paths.alias, 0);
    assert_eq!(r2.dedup_paths.alias_ambiguous, 0);
    assert_eq!(r2.dedup_paths.exact_name, 0);
    assert_eq!(
        live(&db),
        vec!["Dana", "Dana Whitfield"],
        "a separate Person"
    );
    assert!(aliases_of(&db, "Dana Whitfield").is_empty());
    assert!(aliases_of(&db, "Dana").is_empty());
}

/// AC1 / SC-002: a second Person holding the same alias makes episode 2 ambiguous; nothing merges.
#[tokio::test]
async fn ambiguous_alias_merges_nothing() {
    let (state, db, _d) = make_state(None, None, vec![vec![("Dana", "Person")]]);
    assert_entity(&state, "Dana Whitfield", json!(["Dana"])).await;
    assert_entity(&state, "Dana Brandt", json!(["Dana"])).await;

    let r2 = ingest(&state, "ep-2").await;
    assert_eq!(r2.dedup_paths.alias, 0);
    assert_eq!(r2.dedup_paths.alias_ambiguous, 1);
    assert_eq!(live(&db), vec!["Dana", "Dana Brandt", "Dana Whitfield"]);
    // The new "Dana" is a plain insert: it holds no aliases, and nothing else changed.
    assert_eq!(aliases_of(&db, "Dana Whitfield"), vec!["Dana"]);
    assert_eq!(aliases_of(&db, "Dana Brandt"), vec!["Dana"]);
    assert!(aliases_of(&db, "Dana").is_empty());
}

/// US1 AC3: case and whitespace do not matter.
#[tokio::test]
async fn alias_match_is_case_and_whitespace_insensitive() {
    let (state, db, _d) = make_state(
        None,
        None,
        vec![vec![("DANA", "Person")], vec![("  dana  ", "Person")]],
    );
    assert_entity(&state, "Dana Whitfield", json!(["Dana"])).await;
    let r1 = ingest(&state, "ep-1").await;
    let r2 = ingest(&state, "ep-2").await;
    assert_eq!(r1.dedup_paths.alias, 1);
    assert_eq!(r2.dedup_paths.alias, 1);
    assert_eq!(live(&db), vec!["Dana Whitfield"]);
}

/// US2 / AC2 / SC-003: host-asserted aliases resolve later extractions, on any type.
#[tokio::test]
async fn host_asserted_aliases_resolve_extractions() {
    let (state, db, _d) = make_state(
        None,
        None,
        vec![vec![("Dana", "Person")], vec![("D. Whitfield", "Person")]],
    );
    assert_entity(&state, "Dana Whitfield", json!(["Dana", "D. Whitfield"])).await;
    assert_eq!(
        aliases_of(&db, "Dana Whitfield"),
        vec!["Dana", "D. Whitfield"]
    );
    let r1 = ingest(&state, "ep-1").await;
    let r2 = ingest(&state, "ep-2").await;
    assert_eq!(r1.dedup_paths.alias + r2.dedup_paths.alias, 2);
    assert_eq!(live(&db), vec!["Dana Whitfield"]);
}

/// US2 AC2/AC3: no `aliases` leaves behaviour unchanged; a re-assert adds to the set; `null`,
/// `[]`, blanks, duplicates and the entity's own name are no-ops.
#[tokio::test]
async fn assert_aliases_are_additive_and_normalised() {
    let (state, db, _d) = make_state(None, None, vec![]);
    call(
        "knowledge_assert_entity",
        json!({"name": "Plain", "group_id": G}),
        &state,
    )
    .await;
    assert!(aliases_of(&db, "Plain").is_empty());

    assert_entity(&state, "Dana Whitfield", json!(["Dana"])).await;
    assert_entity(
        &state,
        "Dana Whitfield",
        json!(["D. Whitfield", "dana", "  ", "DANA WHITFIELD"]),
    )
    .await;
    assert_eq!(
        aliases_of(&db, "Dana Whitfield"),
        vec!["Dana", "D. Whitfield"]
    );
    assert_entity(&state, "Dana Whitfield", json!([])).await;
    assert_entity(&state, "Dana Whitfield", Value::Null).await;
    assert_eq!(
        aliases_of(&db, "Dana Whitfield"),
        vec!["Dana", "D. Whitfield"]
    );

    // Invalid shapes are rejected, not silently dropped.
    let req = IpcRequest {
        jsonrpc: "2.0".to_string(),
        id: json!(1),
        method: "knowledge_assert_entity".to_string(),
        params: json!({"name": "Bad", "group_id": G, "aliases": "Dana"}),
    };
    let v = serde_json::to_value(handlers::dispatch(req, Arc::clone(&state), None).await).unwrap();
    assert!(v.get("error").is_some(), "{v}");
}

/// FR-012: a live entity with the primary name wins over another entity's alias.
#[tokio::test]
async fn primary_name_takes_precedence_over_alias() {
    let (state, db, _d) = make_state(None, None, vec![vec![("Dana", "Person")]]);
    assert_entity(&state, "Dana", json!([])).await;
    assert_entity(&state, "Dana Whitfield", json!(["Dana"])).await;
    let r = ingest(&state, "ep-1").await;
    assert_eq!(r.dedup_paths.exact_name, 1);
    assert_eq!(r.dedup_paths.alias, 0);
    assert_eq!(live(&db), vec!["Dana", "Dana Whitfield"]);
}

/// Aliases are scoped to the group.
#[tokio::test]
async fn alias_in_another_group_never_matches() {
    let (state, db, _d) = make_state(None, None, vec![vec![("Dana", "Person")]]);
    call(
        "knowledge_assert_entity",
        json!({"name": "Dana Whitfield", "group_id": "other", "aliases": ["Dana"]}),
        &state,
    )
    .await;
    let r = ingest(&state, "ep-1").await;
    assert_eq!(r.dedup_paths.alias, 0);
    assert_eq!(live(&db), vec!["Dana"]);
}

/// Aliases are scoped to the entity kind: an identity-bearing kind never matches the default
/// kind's alias (and vice versa), like the exact-name step.
#[tokio::test]
async fn alias_is_scoped_to_kind() {
    let (state, db, _d) = make_state(None, None, vec![vec![("Dana", "Person")]]);
    call(
        "knowledge_assert_entity",
        json!({"name": "Dana Whitfield", "group_id": G, "kind": "Hero", "aliases": ["Dana"]}),
        &state,
    )
    .await;
    // The extracted "Dana" is the default kind; the alias lives on a "Hero".
    let r = ingest(&state, "ep-1").await;
    assert_eq!(r.dedup_paths.alias, 0);
    assert_eq!(live(&db), vec!["Dana", "Dana Whitfield"]);
}

// ── Merged-away names ────────────────────────────────────────────────────────

/// US3 / AC3 / SC-004: after `knowledge_merge_entities` the merged-away name resolves to the
/// survivor, and the survivor carries the name and the merged entity's own aliases.
#[tokio::test]
async fn merged_away_name_resolves_to_survivor() {
    let (state, db, _d) = make_state(
        None,
        None,
        vec![
            vec![("Dana Whitfield", "Person"), ("Dana", "Person")],
            vec![("Dana", "Person")],
            vec![("Danny", "Person")],
        ],
    );
    ingest(&state, "ep-1").await;
    assert_entity(&state, "Dana", json!(["Danny"])).await;
    assert_eq!(live(&db), vec!["Dana", "Dana Whitfield"]);

    let m = merge(&state, "Dana Whitfield", &["Dana"]).await;
    assert_eq!(m["success"], true, "{m}");
    assert_eq!(live(&db), vec!["Dana Whitfield"]);
    assert_eq!(aliases_of(&db, "Dana Whitfield"), vec!["Dana", "Danny"]);

    // The tombstone keeps its name but is never an alias target: "Dana" resolves to the survivor
    // (counted `alias`, not `exact_name`), and so does the tombstone's own alias "Danny".
    let r2 = ingest(&state, "ep-2").await;
    assert_eq!(r2.dedup_paths.alias, 1);
    assert_eq!(r2.dedup_paths.exact_name, 0);
    let r3 = ingest(&state, "ep-3").await;
    assert_eq!(r3.dedup_paths.alias, 1);
    assert_eq!(r3.dedup_paths.alias_ambiguous, 0);
    assert_eq!(live(&db), vec!["Dana Whitfield"], "no duplicate re-created");
}

/// US3 AC3: A merged into C later — a name once B's still resolves, now to C.
#[tokio::test]
async fn merge_chain_stays_resolvable() {
    let (state, db, _d) = make_state(
        None,
        None,
        vec![
            vec![
                ("Dana A", "Person"),
                ("Dana B", "Person"),
                ("Dana C", "Person"),
            ],
            vec![("Dana B", "Person")],
        ],
    );
    ingest(&state, "ep-1").await;
    merge(&state, "Dana A", &["Dana B"]).await;
    merge(&state, "Dana C", &["Dana A"]).await;
    assert_eq!(live(&db), vec!["Dana C"]);
    assert_eq!(aliases_of(&db, "Dana C"), vec!["Dana A", "Dana B"]);
    let r = ingest(&state, "ep-2").await;
    assert_eq!(r.dedup_paths.alias, 1);
    assert_eq!(live(&db), vec!["Dana C"]);
}

/// A dry-run merge records nothing.
#[tokio::test]
async fn dry_run_merge_records_no_alias() {
    let (state, db, _d) = make_state(None, None, vec![]);
    assert_entity(&state, "Dana Whitfield", json!([])).await;
    assert_entity(&state, "Dana", json!([])).await;
    let m = call(
        "knowledge_merge_entities",
        json!({"canonical_name": "Dana Whitfield", "alias_names": ["Dana"], "group_id": G, "dry_run": true}),
        &state,
    )
    .await;
    assert_eq!(m["success"], true, "{m}");
    assert!(aliases_of(&db, "Dana Whitfield").is_empty());
}

// ── Replay, rebuild and dump (FR-003, FR-004, SC-006) ────────────────────────

/// Aliases from the host and from merges (a short-name merge records none), with merges and
/// assertions interleaved, are reproduced by a
/// rebuild from the WAL and by a rebuild from a dumped (compacted) WAL.
#[tokio::test]
async fn aliases_survive_wal_replay_and_dump() {
    let wal = TempDir::new().unwrap();
    let (state, db, _d) = make_state(
        Some(wal.path().to_path_buf()),
        Some(person_ontology()),
        vec![
            vec![("Dana Whitfield", "Person"), ("Dana", "Person")],
            vec![("Mira Okafor", "Person"), ("Mira", "Person")],
            vec![("Dana", "Person")],
        ],
    );
    ingest(&state, "ep-1").await; // short-name merge: records no alias
    assert_entity(&state, "Host Person", json!(["HP", "H. Person"])).await; // host, create
    assert_entity(&state, "Host Person", json!(["Hosty"])).await; // host, update (additive)
    ingest(&state, "ep-2").await;
    assert_entity(&state, "Old Name", json!(["Legacy"])).await;
    merge(&state, "Mira Okafor", &["Old Name"]).await; // merged-away name + its alias
    ingest(&state, "ep-3").await; // no alias to match: a plain insert
    let expected = snapshot(&db);
    assert_eq!(
        expected["Mira Okafor"].0,
        vec!["Old Name", "Legacy"],
        "{expected:?}"
    );
    assert!(expected["Dana Whitfield"].0.is_empty(), "{expected:?}");
    assert_eq!(expected["Host Person"].0, vec!["HP", "H. Person", "Hosty"]);

    let (db2, _d2) = replayed(wal.path());
    assert_eq!(snapshot(&db2), expected, "WAL rebuild");

    let out = TempDir::new().unwrap();
    let target = out.path().join("dump");
    let r = call(
        "knowledge_dump_wal",
        json!({"target_dir": target.to_str().unwrap()}),
        &state,
    )
    .await;
    assert_eq!(r["success"], true, "{r}");
    let (db3, _d3) = replayed(&target);
    assert_eq!(snapshot(&db3), expected, "dumped-WAL rebuild");
}

/// FR-003: a graph with no aliases logs exactly the statements it always did — no `aliases`
/// anywhere in its WAL — so an older binary can still rebuild from it.
#[tokio::test]
async fn aliasless_graph_wal_is_unchanged() {
    let wal = TempDir::new().unwrap();
    let (state, _db, _d) = make_state(
        Some(wal.path().to_path_buf()),
        None,
        vec![vec![("A", "Person")]],
    );
    ingest(&state, "ep-1").await;
    assert_entity(&state, "Plain", Value::Null).await;
    let mut stack = vec![wal.path().to_path_buf()];
    let mut scanned = 0;
    while let Some(p) = stack.pop() {
        if p.is_dir() {
            stack.extend(std::fs::read_dir(&p).unwrap().flatten().map(|e| e.path()));
        } else if let Ok(text) = std::fs::read_to_string(&p) {
            scanned += 1;
            assert!(!text.contains("aliases"), "{}: {text}", p.display());
        }
    }
    assert!(scanned > 0, "no WAL files found");
}

/// FR-003 / US4 AC2: a WAL written before #959 — no `aliases` in any template or params —
/// replays, and every entity reads with empty aliases.
#[tokio::test]
async fn pre_change_wal_replays_with_empty_aliases() {
    let wal = TempDir::new().unwrap();
    let (state, _db, _d) = make_state(
        Some(wal.path().to_path_buf()),
        None,
        vec![vec![("A", "Person"), ("B", "Person")]],
    );
    ingest(&state, "ep-1").await;
    let (db2, _d2) = replayed(wal.path());
    let snap = snapshot(&db2);
    assert_eq!(snap.len(), 2);
    assert!(snap.values().all(|(a, _)| a.is_empty()));
}

// ── Upgrade from 0.21.x (FR-002, SC-005) ─────────────────────────────────────

/// The `Entity` DDL of v0.21.1, verbatim from `git show v0.21.1:crates/core/src/schema.rs`
/// (dimension inlined): no `aliases` column.
const V0211_ENTITY_DDL: &str = "CREATE NODE TABLE IF NOT EXISTS Entity (\
     uuid STRING PRIMARY KEY, name STRING, group_id STRING, labels STRING[], \
     created_at TIMESTAMP, name_embedding FLOAT[4], summary STRING, attributes STRING, \
     summary_embedding FLOAT[4], lookup_key STRING, kind STRING, ingested_at TIMESTAMP)";

/// v0.21.1's `insert_entity` `CREATE` template (from `git show v0.21.1:crates/core/src/db.rs`),
/// with its parameters inlined as literals.
fn v0211_insert(uuid: &str, name: &str) -> String {
    format!(
        "CREATE (:Entity {{uuid: '{uuid}', name: '{name}', group_id: '{G}', \
         labels: ['Entity'], created_at: timestamp('2026-01-01'), \
         name_embedding: [0.0, 0.0, 0.0, 0.0], summary: 's', attributes: '{{}}', \
         summary_embedding: [0.0, 0.0, 0.0, 0.0], kind: 'Entity', \
         lookup_key: '{G}\u{1f}Entity\u{1f}{lower}', ingested_at: timestamp('2026-01-01')}})",
        lower = name.to_lowercase()
    )
}

/// v0.21.1's `get_entities_by_group_ids` read.
const V0211_READ: &str = "MATCH (e:Entity) WHERE e.group_id IN ['grp'] \
     RETURN e.uuid, e.name, e.group_id, e.labels, e.created_at, \
     e.summary, e.attributes, e.kind, e.ingested_at";

/// US4 AC1 / SC-005: a database in the v0.21.1 layout (an `Entity` table with its HNSW indexes
/// and no `aliases`, holding a v0.21.1-written row) opens under this release, the migration adds
/// the column as NULL with no data loss, and entities read with empty aliases. This release can
/// then record aliases on the old row, and v0.21.1's own statements — its `IF NOT EXISTS` DDL,
/// insert template and read — still bind and run against the upgraded database.
#[tokio::test]
async fn v0_21_1_database_upgrades_and_stays_readable_by_v0_21_1() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("old.db");
    {
        let db = Db::open(path.to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.run_cypher(V0211_ENTITY_DDL).unwrap();
        conn.create_entity_name_embedding_index().unwrap();
        conn.create_entity_summary_embedding_index().unwrap();
        conn.run_cypher(&v0211_insert("old-1", "Dana Whitfield"))
            .unwrap();
        assert!(
            conn.run_cypher("MATCH (n:Entity) RETURN n.aliases LIMIT 0")
                .is_err(),
            "precondition: the v0.21.1 layout has no aliases"
        );
    }

    // This release opens and migrates it.
    let db = Db::open(path.to_str().unwrap()).unwrap();
    {
        let conn = db.connect().unwrap();
        conn.init_schema(DIM).unwrap();
        let rows = conn
            .cypher_query(
                "MATCH (n:Entity {uuid: 'old-1'}) RETURN n.aliases IS NULL, n.name, n.summary",
            )
            .unwrap();
        assert_eq!(rows[0], vec!["True", "Dana Whitfield", "s"]);
        let read = conn.get_entities_by_group_ids(Some(&[G])).unwrap();
        assert_eq!(read.len(), 1);
        assert!(read[0].aliases.is_empty(), "NULL reads as empty");
        // Resolution still finds the old row by name (its lookup_key is untouched).
        assert!(conn
            .get_entity_by_name_ci("dana whitfield", G, "Entity")
            .unwrap()
            .is_some());

        // New writes: an aliased insert, and aliases recorded on the pre-existing row.
        conn.insert_entity(&lcg_core::EntityRow {
            uuid: "new-1".into(),
            name: "Mira".into(),
            group_id: G.into(),
            labels: vec!["Entity".into()],
            created_at: "2026-01-02 00:00:00".into(),
            name_embedding: vec![0.0; DIM],
            aliases: vec!["M.".into()],
            ..Default::default()
        })
        .unwrap();
        conn.update_entity_aliases("old-1", &["Dana".to_string()])
            .unwrap();
        let (_, stored) = conn.get_entity_alias_state("old-1").unwrap().unwrap();
        assert_eq!(stored, vec!["Dana"]);
        let with = conn.entities_with_aliases(G).unwrap();
        assert_eq!(with.len(), 2);
    }
    drop(db);

    // Reopening is idempotent (the probe sees the column; no second ALTER).
    let db = Db::open(path.to_str().unwrap()).unwrap();
    db.connect().unwrap().init_schema(DIM).unwrap();
    drop(db);

    // v0.21.1 opens the upgraded database and operates on it.
    let db = Db::open(path.to_str().unwrap()).unwrap();
    let conn = db.connect().unwrap();
    conn.run_cypher(V0211_ENTITY_DDL)
        .expect("v0.21.1's IF NOT EXISTS DDL is a no-op on the upgraded table");
    conn.run_cypher(&v0211_insert("old-2", "Mira Okafor"))
        .expect("v0.21.1's insert template binds, leaving aliases NULL");
    let rows = conn.cypher_query(V0211_READ).unwrap();
    let uuids: std::collections::BTreeSet<String> = rows.iter().map(|r| r[0].clone()).collect();
    assert_eq!(
        uuids,
        ["new-1", "old-1", "old-2"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    );
}

// ── Reads (FR-014) ───────────────────────────────────────────────────────────

/// Every entity read returns `aliases` (`[]` when none), and `knowledge_list_entities` can select
/// it in `fields`.
#[tokio::test]
async fn entity_reads_return_aliases() {
    let (state, _db, _d) = make_state(None, None, vec![]);
    let asserted = assert_entity(&state, "Dana Whitfield", json!(["Dana"])).await;
    let _ = asserted;
    call(
        "knowledge_assert_entity",
        json!({"name": "Plain", "group_id": G}),
        &state,
    )
    .await;
    let by_name = |nodes: &Value, key: &str| -> Vec<String> {
        nodes
            .as_array()
            .unwrap_or_else(|| panic!("not an array: {nodes}"))
            .iter()
            .find(|n| n["name"] == key)
            .unwrap_or_else(|| panic!("{key} missing in {nodes}"))["aliases"]
            .as_array()
            .unwrap_or_else(|| panic!("no aliases array on {key}"))
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    };

    let nodes = call(
        "knowledge_get_nodes_by_group",
        json!({"group_ids": [G]}),
        &state,
    )
    .await;
    let nodes = nodes.get("nodes").unwrap_or(&nodes).clone();
    assert_eq!(by_name(&nodes, "Dana Whitfield"), vec!["Dana"]);
    assert!(by_name(&nodes, "Plain").is_empty());

    let r = call(
        "knowledge_resolve_entity",
        json!({"group_id": G, "name": "Dana Whitfield"}),
        &state,
    )
    .await;
    assert!(
        r.to_string().contains(r#""aliases":["Dana"]"#),
        "resolve_entity lacks aliases: {r}"
    );

    let listed = call(
        "knowledge_list_entities",
        json!({"group_ids": [G], "fields": ["name", "aliases"]}),
        &state,
    )
    .await;
    let items = listed.get("nodes").unwrap_or(&listed).clone();
    assert_eq!(by_name(&items, "Dana Whitfield"), vec!["Dana"]);

    let found = call(
        "knowledge_find_entities",
        json!({"query": "Dana Whitfield", "group_ids": [G], "num_results": 5}),
        &state,
    )
    .await;
    assert!(
        found.to_string().contains(r#""aliases""#),
        "find_entities lacks aliases: {found}"
    );
}
