//! Issue #937: real responses of the graph methods validate against the committed result
//! schemas in `contract/`, and a deliberately broken copy of each is rejected.
//!
//! Fixtures: a corrected chunk (for the correction reads), seeded edges with a producing episode,
//! a scripted ontology and the usual empty/degraded variants.
#![allow(dead_code)]

use crate::common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwapOption;
use common::{assert_invalid, assert_valid, remove_key, rename_key, result_of, set};
use lcg_core::contract::Kind;
use lcg_core::{
    app_state::{AppState, OntologyDriftState},
    dedup_adapter::PassthroughDedupAdapter,
    embedder::MockEmbedder,
    handlers,
    ipc::IpcRequest,
    ontology::{EntityTypeDef, OntologyMode, RelationTypeDef},
    telemetry::{NoopSink, TelemetrySink},
    ConfigurableExtractor, Db, ExtractedEdge, ExtractedEntity, ExtractionResult, Ontology,
    RelatesToEdge,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

const DIM: usize = 4;
const G: &str = "liminis";

/// Methods that cannot be driven in a test, with the reason. (None: all thirteen are driven.)
const UNEXERCISED: &[(&str, &str)] = &[];

struct Fx {
    state: Arc<AppState>,
    db: Arc<Db>,
    _dir: TempDir,
}

fn make_state(
    db: Option<Arc<Db>>,
    queue: Vec<ExtractionResult>,
    ontology: Option<Arc<Ontology>>,
) -> Arc<AppState> {
    let sink: Arc<dyn TelemetrySink> = Arc::new(NoopSink);
    Arc::new(AppState {
        degraded_reason: Arc::new(Mutex::new(db.is_none().then(|| "corrupt wal".to_string()))),
        db: ArcSwapOption::from(db),
        embedder: Arc::new(MockEmbedder::new(DIM)),
        extractor: Arc::new(ConfigurableExtractor::new(queue)),
        dedup: Arc::new(PassthroughDedupAdapter),
        write_lock: Arc::new(tokio::sync::RwLock::new(())),
        sink,
        db_path: "test.db".to_string(),
        wal_root: None,
        wal_max_events_per_file: 10_000,
        wal_max_bytes_per_file: 5 * 1024 * 1024,
        embedding_model: "bge-base-en-v1.5".to_string(),
        wal_writers: Arc::new(Mutex::new(HashMap::new())),
        active_writes: Arc::new(AtomicUsize::new(0)),
        rebuild_jobs: Arc::new(Mutex::new(HashMap::new())),
        ingest_jobs: Default::default(),
        workspace_root: None,
        indices_built: Arc::new(AtomicBool::new(false)),
        cancel_token: CancellationToken::new(),
        cancelled_chunks: Arc::new(AtomicUsize::new(0)),
        ontology,
        ontology_drift: Arc::new(Mutex::new(OntologyDriftState::default())),
        group_ontologies: Arc::new(Mutex::new(HashMap::new())),
        search_stages: Default::default(),
        chunk_inflight: Default::default(),
        embedding_cache: Arc::new(lcg_core::EmbeddingCache::new()),
    })
}

fn fixture(queue: Vec<ExtractionResult>, ontology: Option<Arc<Ontology>>) -> Fx {
    let dir = TempDir::new().unwrap();
    let db = Arc::new(Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap());
    {
        let conn = db.connect().unwrap();
        conn.init_schema(DIM).unwrap();
        conn.create_vector_indexes().unwrap();
    }
    let state = make_state(Some(Arc::clone(&db)), queue, ontology);
    Fx {
        state,
        db,
        _dir: dir,
    }
}

/// `(source, target, fact, valid_at)` triples become entities plus edges.
fn extraction(facts: &[(&str, &str, &str, Option<&str>)]) -> ExtractionResult {
    let mut names: Vec<&str> = facts.iter().flat_map(|(s, t, _, _)| [*s, *t]).collect();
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
            .map(|(s, t, f, v)| ExtractedEdge {
                source_name: s.to_string(),
                target_name: t.to_string(),
                fact: f.to_string(),
                relation_type: Some("RELATED_TO".to_string()),
                valid_at: v.map(str::to_string),
                invalid_at: None,
                original_relation_type: None,
            })
            .collect(),
    }
}

async fn try_call(state: &Arc<AppState>, method: &str, params: Value) -> Value {
    let req = IpcRequest {
        jsonrpc: "2.0".to_string(),
        id: json!(1),
        method: method.to_string(),
        params,
    };
    serde_json::to_value(handlers::dispatch(req, Arc::clone(state), None).await).unwrap()
}

async fn call(state: &Arc<AppState>, method: &str, params: Value) -> Value {
    let v = try_call(state, method, params).await;
    assert!(v.get("error").is_none(), "{method} errored: {v}");
    result_of(&v)
}

fn next_submission() -> usize {
    static N: AtomicUsize = AtomicUsize::new(0);
    N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
}

async fn chunk(state: &Arc<AppState>, chunk_id: &str) -> Value {
    let params = json!({
        "chunk_text": format!("text of {chunk_id} (submission {})", next_submission()),
        "chunk_id": chunk_id, "source_file": "doc.md", "group_id": G,
        "reference_time": "2026-08-04T00:00:00Z",
    });
    let r = call(state, "knowledge_process_chunk", params).await;
    assert_eq!(r["success"], true, "{r}");
    r
}

fn edge_uuid(db: &Db, fact: &str) -> String {
    let conn = db.connect().unwrap();
    conn.get_edges_by_group_ids(None)
        .unwrap()
        .into_iter()
        .find(|e| e.fact == fact)
        .unwrap_or_else(|| panic!("no edge with fact {fact:?}"))
        .uuid
}

/// Validates a real result and checks it is a JSON object (so `warnings` can be merged in).
fn valid(method: &str, result: &Value) {
    assert!(
        result.is_object(),
        "{method} result is not an object: {result}"
    );
    assert_valid(Kind::Result, method, result);
}

fn bad(method: &str, what: &str, v: &Value) {
    assert_invalid(Kind::Result, method, what, v);
}

/// Alice joined Acme (2019) -> corrected by a revision; an unrelated chunk written inside the
/// belief window; a live chunk; and a removed chunk. Returns the fixture and the episode uuids
/// `(old, mid, new, live, gone)`.
async fn story() -> (Fx, [String; 5]) {
    let fx = fixture(
        vec![
            extraction(&[(
                "Alice",
                "Acme",
                "Alice joined Acme in 2019",
                Some("2019-03-01T00:00:00Z"),
            )]),
            extraction(&[("Alice", "Zed", "Alice advised Zed", None)]),
            extraction(&[("Alice", "Acme", "Alice runs Acme", None)]),
            extraction(&[("Quinn", "Rho", "Quinn met Rho", None)]),
            extraction(&[("Gus", "Hal", "gone fact", None)]),
        ],
        None,
    );
    let s = &fx.state;
    let old = chunk(s, "x").await["episode_uuid"]
        .as_str()
        .unwrap()
        .to_string();
    let mid = chunk(s, "mid").await["episode_uuid"]
        .as_str()
        .unwrap()
        .to_string();
    let new = chunk(s, "x").await["episode_uuid"]
        .as_str()
        .unwrap()
        .to_string();
    let live = chunk(s, "y").await["episode_uuid"]
        .as_str()
        .unwrap()
        .to_string();
    let gone = chunk(s, "z").await["episode_uuid"]
        .as_str()
        .unwrap()
        .to_string();
    call(
        s,
        "knowledge_mark_chunk_removed",
        json!({"chunk_id": "z", "group_ids": [G]}),
    )
    .await;
    (fx, [old, mid, new, live, gone])
}

fn entity_uuid(db: &Db, name: &str) -> String {
    entity_uuid_in(&db.connect().unwrap(), name)
}

fn entity_uuid_in(conn: &lcg_core::db::Conn<'_>, name: &str) -> String {
    conn.get_entities_by_group_ids(None)
        .unwrap()
        .into_iter()
        .find(|e| e.name == name)
        .unwrap_or_else(|| panic!("no entity {name}"))
        .uuid
}

// ── knowledge_get_nodes_by_group ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn nodes_by_group_validates() {
    let m = "knowledge_get_nodes_by_group";
    let (fx, _) = story().await;
    let s = &fx.state;

    let r = call(s, m, json!({"group_ids": [G]})).await;
    assert!(r["count"].as_u64().unwrap() >= 4, "{r}");
    valid(m, &r);
    // No group filter reads every group.
    valid(m, &call(s, m, json!({})).await);
    // Unknown group: empty list.
    let empty = call(s, m, json!({"group_ids": ["nobody"]})).await;
    assert_eq!(empty["nodes"], json!([]));
    valid(m, &empty);

    let mut x = r.clone();
    rename_key(&mut x, "/nodes/0", "uuid", "id");
    bad(m, "node.uuid renamed", &x);
    let mut x = r.clone();
    set(&mut x, "/nodes/0/labels", json!("Entity"));
    bad(m, "node.labels as a string", &x);
    let mut x = r.clone();
    remove_key(&mut x, "/nodes/0", "kind");
    bad(m, "node.kind dropped", &x);
    let mut x = r.clone();
    set(&mut x, "/nodes/0/created_at", json!("2026-08-04T00:00:00Z"));
    bad(m, "node.created_at with an offset", &x);
    let mut x = r.clone();
    remove_key(&mut x, "", "count");
    bad(m, "count dropped", &x);
}

// ── knowledge_get_edges_by_group / _by_uuids / list_relationships ────────────────────────────

#[tokio::test]
async fn edge_reads_validate_with_and_without_belief() {
    let (fx, _) = story().await;
    let s = &fx.state;
    let uuid = edge_uuid(&fx.db, "Alice joined Acme in 2019");

    // A warranted (asserted) edge, so `belief.warrant` is exercised.
    {
        let conn = fx.db.connect().unwrap();
        let ents = conn.get_entities_by_group_ids(Some(&[G])).unwrap();
        conn.insert_relates_to_edge(&RelatesToEdge {
            uuid: "warranted".into(),
            name: "ASSERTED".into(),
            source_node_uuid: ents[0].uuid.clone(),
            target_node_uuid: ents[1].uuid.clone(),
            group_id: G.into(),
            fact: "asserted fact".into(),
            fact_embedding: vec![1.0, 0.0, 0.0, 0.0],
            created_at: "2026-01-01 00:00:00".into(),
            attributes: "{}".into(),
            warrant: Some("assertion".into()),
            ..Default::default()
        })
        .unwrap();
    }

    for (m, params) in [
        ("knowledge_get_edges_by_group", json!({"group_ids": [G]})),
        ("knowledge_get_edges_by_uuids", json!({"uuids": [uuid]})),
        ("knowledge_list_relationships", json!({"group_ids": [G]})),
    ] {
        let plain = call(s, m, params.clone()).await;
        assert!(plain["count"].as_u64().unwrap() >= 1, "{m}: {plain}");
        assert!(
            plain["edges"][0].get("expired_at").is_none(),
            "{m}: {plain}"
        );
        assert!(plain["edges"][0].get("belief").is_none());
        valid(m, &plain);
        if m == "knowledge_list_relationships" {
            assert!(assert_provenance_aligned(m, &plain) >= 1, "{plain}");
        }

        // Belief annotation, unfiltered: superseded, believed and warranted facts together.
        let mut p = params.clone();
        p["believed_only"] = json!(false);
        let believed = call(s, m, p).await;
        let states: Vec<&str> = believed["edges"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["belief"]["state"].as_str())
            .collect();
        if m != "knowledge_get_edges_by_uuids" {
            assert!(states.contains(&"superseded"), "{m}: {believed}");
            assert!(states.contains(&"believed"), "{m}: {believed}");
        }
        valid(m, &believed);
        // The superseded fact carries a supersession block.
        let sup = believed["edges"]
            .as_array()
            .unwrap()
            .iter()
            .position(|e| e["belief"]["supersession"].is_object());
        if m != "knowledge_get_edges_by_uuids" {
            assert!(sup.is_some(), "{m}: {believed}");
        }

        // Filtered: only believed facts remain.
        let mut p = params.clone();
        p["believed_only"] = json!(true);
        valid(m, &call(s, m, p).await);
        let mut p = params.clone();
        p["as_of"] = json!("2030-01-01T00:00:00Z");
        valid(m, &call(s, m, p).await);

        // Drift on the annotated shape.
        let first = believed["edges"]
            .as_array()
            .unwrap()
            .iter()
            .position(|e| e["belief"].is_object())
            .unwrap();
        let ptr = format!("/edges/{first}");
        let mut x = believed.clone();
        remove_key(&mut x, &ptr, "fact");
        bad(m, "edge.fact dropped", &x);
        let mut x = believed.clone();
        rename_key(&mut x, &ptr, "valid_at", "validAt");
        bad(m, "edge.valid_at renamed", &x);
        let mut x = believed.clone();
        set(&mut x, &format!("{ptr}/invalid_at"), json!(5));
        bad(m, "edge.invalid_at retyped", &x);
        let mut x = believed.clone();
        set(&mut x, &format!("{ptr}/belief/believed"), json!("yes"));
        bad(m, "belief.believed retyped", &x);
        let mut x = believed.clone();
        remove_key(&mut x, &format!("{ptr}/belief"), "in_force");
        bad(m, "belief.in_force dropped", &x);
        let mut x = believed.clone();
        set(&mut x, &format!("{ptr}/relation_type"), json!(3));
        bad(m, "edge.relation_type retyped", &x);
        let mut x = plain.clone();
        remove_key(&mut x, "", "edges");
        bad(m, "edges dropped", &x);
    }

    // The warranted fact's annotation carries `warrant`.
    let r = call(
        s,
        "knowledge_get_edges_by_uuids",
        json!({"uuids": ["warranted"], "as_of": "2030-01-01T00:00:00Z"}),
    )
    .await;
    assert_eq!(r["edges"][0]["belief"]["warrant"], "assertion", "{r}");
    valid("knowledge_get_edges_by_uuids", &r);

    // Empty / unknown inputs.
    for (m, params) in [
        (
            "knowledge_get_edges_by_group",
            json!({"group_ids": ["nobody"]}),
        ),
        ("knowledge_get_edges_by_uuids", json!({"uuids": []})),
        ("knowledge_get_edges_by_uuids", json!({"uuids": ["nope"]})),
        (
            "knowledge_list_relationships",
            json!({"group_ids": ["nobody"]}),
        ),
    ] {
        let r = call(s, m, params).await;
        assert_eq!(r["edges"], json!([]), "{m}");
        valid(m, &r);
    }
}

// ── knowledge_list_entities ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn list_entities_validates_plain_paged_and_projected() {
    let m = "knowledge_list_entities";
    let (fx, _) = story().await;
    let s = &fx.state;

    let plain = call(s, m, json!({"group_ids": [G]})).await;
    assert!(plain.get("next_cursor").is_none(), "{plain}");
    assert!(!plain["nodes"][0]["episode_uuids"]
        .as_array()
        .unwrap()
        .is_empty());
    valid(m, &plain);

    // A page that is not the last one: `next_cursor` is a string.
    let page1 = call(
        s,
        m,
        json!({"group_ids": [G], "num_results": 1, "cursor": null}),
    )
    .await;
    assert!(page1["next_cursor"].is_string(), "{page1}");
    valid(m, &page1);
    // The last page of a paged read: `next_cursor` is present and null.
    let last = call(s, m, json!({"group_ids": [G], "name_prefix": "Al"})).await;
    assert!(
        last["next_cursor"].is_null() && last.get("next_cursor").is_some(),
        "{last}"
    );
    assert!(last["count"].as_u64().unwrap() >= 1);
    valid(m, &last);
    // Projection: only the requested keys.
    let proj = call(s, m, json!({"group_ids": [G], "fields": ["uuid", "name"]})).await;
    assert_eq!(proj["nodes"][0].as_object().unwrap().len(), 2, "{proj}");
    valid(m, &proj);
    // Kind filter and empty result.
    valid(
        m,
        &call(s, m, json!({"group_ids": [G], "kind": "Entity"})).await,
    );
    let empty = call(s, m, json!({"group_ids": ["nobody"]})).await;
    assert_eq!(empty["nodes"], json!([]));
    valid(m, &empty);

    let mut x = plain.clone();
    set(&mut x, "/nodes/0/name", json!(7));
    bad(m, "node.name retyped", &x);
    let mut x = plain.clone();
    set(&mut x, "/nodes/0/labels", json!("Entity"));
    bad(m, "node.labels as a string", &x);
    let mut x = plain.clone();
    set(&mut x, "/nodes/0/created_at", json!("yesterday"));
    bad(m, "node.created_at not a timestamp", &x);
    let mut x = plain.clone();
    remove_key(&mut x, "", "count");
    bad(m, "count dropped", &x);
    let mut x = page1.clone();
    set(&mut x, "/next_cursor", json!(5));
    bad(m, "next_cursor retyped", &x);
    let mut x = plain.clone();
    x["next_cursor"] = json!(5);
    bad(m, "next_cursor as a number", &x);
}

// ── knowledge_resolve_entity ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn resolve_entity_validates_found_and_not_found() {
    let m = "knowledge_resolve_entity";
    let (fx, _) = story().await;
    let s = &fx.state;

    let found = call(s, m, json!({"name": "Alice", "group_id": G})).await;
    assert_eq!(found["found"], true);
    valid(m, &found);
    let missing = call(s, m, json!({"name": "Nobody", "group_id": G})).await;
    assert_eq!(missing["found"], false);
    assert!(missing["node"].is_null());
    valid(m, &missing);

    let mut x = found.clone();
    remove_key(&mut x, "/node", "uuid");
    bad(m, "node.uuid dropped", &x);
    let mut x = found.clone();
    x["found"] = json!(false);
    bad(m, "found:false with a node", &x);
    let mut x = missing.clone();
    x["found"] = json!(true);
    bad(m, "found:true with a null node", &x);
    let mut x = found.clone();
    remove_key(&mut x, "", "node");
    bad(m, "node dropped", &x);
    let mut x = found.clone();
    set(&mut x, "/node/labels", json!([1]));
    bad(m, "node.labels retyped", &x);
}

/// Issue #960: every edge that returns `episodes` returns `episode_source_descriptions` of the same
/// length, and the response (which `valid` checks against the schema) carries at least one.
fn assert_provenance_aligned(m: &str, resp: &Value) -> usize {
    let mut with = 0;
    for e in resp["edges"].as_array().unwrap() {
        match e.get("episodes") {
            Some(eps) => {
                with += 1;
                assert_eq!(
                    eps.as_array().unwrap().len(),
                    e["episode_source_descriptions"].as_array().unwrap().len(),
                    "{m}: {e}"
                );
            }
            None => assert!(e.get("episode_source_descriptions").is_none(), "{m}: {e}"),
        }
    }
    with
}

// ── knowledge_get_entity_neighbors ───────────────────────────────────────────────────────────

#[tokio::test]
async fn entity_neighbors_validates() {
    let m = "knowledge_get_entity_neighbors";
    let (fx, _) = story().await;
    let s = &fx.state;
    let acme = entity_uuid(&fx.db, "Acme");

    let plain = call(s, m, json!({"entity_uuid": acme, "group_ids": [G]})).await;
    assert!(plain["edge_count"].as_u64().unwrap() >= 1, "{plain}");
    assert!(plain["node_count"].as_u64().unwrap() >= 1, "{plain}");
    valid(m, &plain);
    assert!(assert_provenance_aligned(m, &plain) >= 1, "{plain}");

    let believed = call(
        s,
        m,
        json!({"entity_uuid": acme, "group_ids": [G], "as_of": "2030-01-01T00:00:00Z"}),
    )
    .await;
    assert!(believed["edges"][0]["belief"].is_object(), "{believed}");
    valid(m, &believed);

    // An entity with no edges (unknown uuid): everything empty.
    let none = call(s, m, json!({"entity_uuid": "no-such-entity"})).await;
    assert_eq!(none["edges"], json!([]));
    assert_eq!(none["nodes"], json!([]));
    valid(m, &none);

    let mut x = plain.clone();
    rename_key(&mut x, "", "center_uuid", "center");
    bad(m, "center_uuid renamed", &x);
    let mut x = plain.clone();
    remove_key(&mut x, "", "edge_count");
    bad(m, "edge_count dropped", &x);
    let mut x = plain.clone();
    set(&mut x, "/nodes", json!({}));
    bad(m, "nodes as an object", &x);
    let mut x = plain.clone();
    remove_key(&mut x, "/edges/0", "fact");
    bad(m, "edge.fact dropped", &x);
    let mut x = plain.clone();
    set(&mut x, "/nodes/0/uuid", json!(1));
    bad(m, "node.uuid retyped", &x);
}

// ── correction reads ─────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn correction_changes_validates_every_status() {
    let m = "knowledge_get_correction_changes";
    let (fx, [old, _mid, new, _live, gone]) = story().await;
    let s = &fx.state;

    let superseded = call(s, m, json!({"episode_uuid": old})).await;
    assert_eq!(superseded["status"], "superseded");
    assert_eq!(superseded["replacement"]["superseded_by"], json!(new));
    assert_eq!(superseded["removed_count"], 1);
    assert_eq!(superseded["added_count"], 1);
    valid(m, &superseded);

    // Never superseded: nothing to compare.
    let live = call(s, m, json!({"episode_uuid": new})).await;
    assert_eq!(live["status"], "not_superseded");
    assert!(live["replacement"].is_null());
    assert!(live["episode"]["superseded_at"].is_null());
    assert!(live["episode"]["reason"].is_null());
    valid(m, &live);

    // Removed with no replacement.
    let removed = call(s, m, json!({"episode_uuid": gone})).await;
    assert_eq!(removed["status"], "superseded");
    assert!(removed["replacement"].is_null());
    assert_eq!(removed["episode"]["reason"], "chunk_removed");
    assert_eq!(removed["added"], json!([]));
    valid(m, &removed);

    let mut x = superseded.clone();
    remove_key(&mut x, "/removed/0", "still_believed");
    bad(m, "removed[].still_believed dropped", &x);
    let mut x = superseded.clone();
    rename_key(&mut x, "", "removed_count", "removed_total");
    bad(m, "removed_count renamed", &x);
    let mut x = superseded.clone();
    set(&mut x, "/replacement/unit_episode_uuids", json!("a"));
    bad(m, "replacement.unit_episode_uuids retyped", &x);
    let mut x = superseded.clone();
    remove_key(&mut x, "/episode", "group_id");
    bad(m, "episode.group_id dropped", &x);
    let mut x = superseded.clone();
    set(&mut x, "/episode/ingested_at", json!("2026-11-30 04:15:50"));
    bad(m, "episode.ingested_at without an offset", &x);
    let mut x = superseded.clone();
    remove_key(&mut x, "", "status");
    bad(m, "status dropped", &x);
    let mut x = live.clone();
    remove_key(&mut x, "", "replacement");
    bad(m, "replacement dropped", &x);
    let mut x = superseded.clone();
    set(&mut x, "/added/0/episodes", json!(3));
    bad(m, "added[].episodes retyped", &x);
}

#[tokio::test]
async fn affected_work_validates_every_interval_state() {
    let m = "knowledge_get_affected_work";
    let (fx, [_old, mid, ..]) = story().await;
    let s = &fx.state;

    // Closed, with a candidate written inside the window.
    let closed = call(
        s,
        m,
        json!({"edge_uuid": edge_uuid(&fx.db, "Alice joined Acme in 2019")}),
    )
    .await;
    assert_eq!(closed["interval"]["state"], "closed");
    assert_eq!(closed["candidates"][0]["uuid"], json!(mid), "{closed}");
    assert!(
        closed["candidates"][0]["source_file"].is_string(),
        "{closed}"
    );
    valid(m, &closed);

    // Open: a producing episode is still live.
    let open = call(
        s,
        m,
        json!({"edge_uuid": edge_uuid(&fx.db, "Alice runs Acme")}),
    )
    .await;
    assert_eq!(open["interval"]["state"], "open");
    valid(m, &open);

    // no_record (legacy, support deleted) and not_defined (warranted).
    let conn = fx.db.connect().unwrap();
    let ents = conn.get_entities_by_group_ids(Some(&[G])).unwrap();
    let mk = |uuid: &str, fact: &str, episodes: Vec<String>, warrant: Option<&str>| RelatesToEdge {
        uuid: uuid.into(),
        name: "X".into(),
        source_node_uuid: ents[0].uuid.clone(),
        target_node_uuid: ents[1].uuid.clone(),
        group_id: G.into(),
        fact: fact.into(),
        fact_embedding: vec![1.0, 0.0, 0.0, 0.0],
        created_at: "2026-01-01 00:00:00".into(),
        attributes: "{}".into(),
        episodes,
        warrant: warrant.map(str::to_string),
        ..Default::default()
    };
    conn.insert_relates_to_edge(&mk("legacy", "legacy fact", vec![], None))
        .unwrap();
    conn.insert_relates_to_edge(&mk("warranted", "asserted", vec![], Some("assertion")))
        .unwrap();
    conn.insert_relates_to_edge(&mk("orphan", "orphan", vec!["gone-ep".into()], None))
        .unwrap();
    let mut shapes = Vec::new();
    for (uuid, state, cause) in [
        ("legacy", "no_record", "legacy"),
        ("orphan", "no_record", "support_deleted"),
        ("warranted", "not_defined", "warranted"),
    ] {
        let r = call(s, m, json!({"edge_uuid": uuid})).await;
        assert_eq!(r["interval"]["state"], state, "{r}");
        assert_eq!(r["interval"]["cause"], cause, "{r}");
        assert_eq!(r["candidates"], json!([]));
        valid(m, &r);
        shapes.push(r);
    }

    let mut x = closed.clone();
    remove_key(&mut x, "/interval", "start");
    bad(m, "closed interval without start", &x);
    let mut x = closed.clone();
    set(&mut x, "/interval/end", json!("2026-11-30 04:15:50"));
    bad(m, "closed interval end without an offset", &x);
    let mut x = closed.clone();
    set(&mut x, "/interval/state", json!("half_open"));
    bad(m, "unknown interval state", &x);
    let mut x = open.clone();
    remove_key(&mut x, "/interval", "detail");
    bad(m, "open interval without detail", &x);
    let mut x = shapes[0].clone();
    remove_key(&mut x, "/interval", "cause");
    bad(m, "no_record interval without cause", &x);
    let mut x = closed.clone();
    remove_key(&mut x, "/candidates/0", "matched_entity_uuids");
    bad(m, "candidate.matched_entity_uuids dropped", &x);
    let mut x = closed.clone();
    rename_key(&mut x, "", "basis", "kind");
    bad(m, "basis renamed", &x);
    let mut x = closed.clone();
    set(&mut x, "/count", json!("1"));
    bad(m, "count retyped", &x);
}

// ── knowledge_query_cypher ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn query_cypher_validates() {
    let m = "knowledge_query_cypher";
    let (fx, _) = story().await;
    let s = &fx.state;

    let rows = call(
        s,
        m,
        json!({"query": "MATCH (e:Entity) RETURN e.name, e.created_at, size(e.labels)"}),
    )
    .await;
    assert!(rows["rows"].as_array().unwrap().len() >= 4, "{rows}");
    valid(m, &rows);
    let none = call(
        s,
        m,
        json!({"query": "MATCH (e:Entity) WHERE e.name = 'nobody' RETURN e.name"}),
    )
    .await;
    assert_eq!(none["rows"], json!([]));
    valid(m, &none);
    // A statement that mutates and returns nothing.
    let mutation = call(
        s,
        m,
        json!({"query": "MATCH (e:Entity) WHERE e.name = 'nobody' DELETE e"}),
    )
    .await;
    valid(m, &mutation);

    let mut x = rows.clone();
    rename_key(&mut x, "", "rows", "data");
    bad(m, "rows renamed", &x);
    let mut x = rows.clone();
    set(&mut x, "/rows", json!(["a"]));
    bad(m, "rows as a flat list", &x);
    let mut x = rows.clone();
    set(&mut x, "/rows/0/0", json!(1));
    bad(m, "cell as a number", &x);
}

// ── knowledge_walk ───────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn walk_validates_found_not_found_and_variants() {
    let m = "knowledge_walk";
    let (fx, _) = story().await;
    let s = &fx.state;
    {
        // An entity with no edges, to dead-end.
        let conn = fx.db.connect().unwrap();
        let mut e = lcg_core::EntityRow {
            uuid: "00000000-0000-0000-0000-000000000001".into(),
            name: "Loner".into(),
            group_id: G.into(),
            labels: vec!["Entity".into()],
            created_at: "2026-01-01 00:00:00".into(),
            name_embedding: vec![1.0, 0.0, 0.0, 0.0],
            ..Default::default()
        };
        e.kind = "Entity".into();
        conn.insert_entity(&e).unwrap();
        // A `Person` linked to Alice, so a completion hop towards a `Thing` has somewhere to go.
        let mut t = e.clone();
        t.uuid = "00000000-0000-0000-0000-000000000002".into();
        t.name = "Tagged".into();
        t.labels = vec!["Entity".into(), "Person".into()];
        conn.insert_entity(&t).unwrap();
        conn.insert_relates_to_edge(&RelatesToEdge {
            uuid: "tagged-edge".into(),
            name: "KNOWS".into(),
            source_node_uuid: t.uuid.clone(),
            target_node_uuid: entity_uuid_in(&conn, "Alice"),
            group_id: G.into(),
            fact: "Tagged knows Alice".into(),
            fact_embedding: vec![1.0, 0.0, 0.0, 0.0],
            created_at: "2026-01-01 00:00:00".into(),
            attributes: "{}".into(),
            relation_type: Some("KNOWS".into()),
            ..Default::default()
        })
        .unwrap();
    }
    let hop = json!([{"phrase": "joined", "direction": "out"}]);

    // Plain walk, then history with provenance.
    let plain = call(
        s,
        m,
        json!({"group_ids": [G], "start": "Alice", "hops": hop}),
    )
    .await;
    assert_eq!(plain["found"], true);
    assert!(plain["hops"][0]["edges"][0].get("episodes").is_none());
    valid(m, &plain);
    let prov = call(
        s,
        m,
        json!({"group_ids": [G], "start": "Alice", "hops": hop, "mode": "history",
               "include_provenance": true, "direction_mode": "hard"}),
    )
    .await;
    assert!(
        prov["hops"][0]["edges"][0]["episodes_truncated"].is_boolean(),
        "{prov}"
    );
    valid(m, &prov);
    // `any` direction: `direction_matched` is null.
    let any = call(
        s,
        m,
        json!({"group_ids": [G], "start": "Alice",
               "hops": [{"phrase": "joined", "direction": "any"}]}),
    )
    .await;
    assert!(
        any["hops"][0]["edges"][0]["direction_matched"].is_null(),
        "{any}"
    );
    valid(m, &any);
    // Completion hop (no planned hops, an answer type and a query).
    let completion = call(
        s,
        m,
        json!({"group_ids": [G], "start": "Tagged", "hops": [],
               "answer_type": "Thing", "query": "who"}),
    )
    .await;
    assert_eq!(completion["completion_hop_ran"], true, "{completion}");
    valid(m, &completion);
    // Dead end: the start has nothing to follow.
    let dead = call(
        s,
        m,
        json!({"group_ids": [G], "start": "Loner", "hops": hop}),
    )
    .await;
    assert_eq!(dead["found"], true);
    assert_eq!(dead["dead_end_at"], 1, "{dead}");
    valid(m, &dead);
    // A type-filtered hop whose filter matches nothing records a fallback.
    let fallback = call(
        s,
        m,
        json!({"group_ids": [G], "start": "Alice",
               "hops": [{"phrase": "joined", "direction": "out", "relation_types": ["NO_SUCH"]}]}),
    )
    .await;
    assert_eq!(
        fallback["fallbacks"]["relation_type"],
        json!([1]),
        "{fallback}"
    );
    valid(m, &fallback);
    // Start not found.
    let nf = call(
        s,
        m,
        json!({"group_ids": [G], "start": "Nobody", "hops": hop}),
    )
    .await;
    assert_eq!(nf["found"], false);
    valid(m, &nf);

    let mut x = plain.clone();
    remove_key(&mut x, "/hops/0/edges/0", "fact");
    bad(m, "edge.fact dropped", &x);
    let mut x = plain.clone();
    remove_key(&mut x, "/hops/0/edges/0/source", "name");
    bad(m, "edge.source.name dropped", &x);
    let mut x = plain.clone();
    set(&mut x, "/hops/0/edges/0/score", json!("high"));
    bad(m, "edge.score retyped", &x);
    let mut x = plain.clone();
    set(&mut x, "/dead_end_at", json!("one"));
    bad(m, "dead_end_at retyped", &x);
    let mut x = plain.clone();
    remove_key(&mut x, "", "facts_text");
    bad(m, "facts_text dropped", &x);
    let mut x = plain.clone();
    remove_key(&mut x, "/fallbacks", "answer_type");
    bad(m, "fallbacks.answer_type dropped", &x);
    let mut x = plain.clone();
    rename_key(&mut x, "/start_entities/0", "type", "entity_type");
    bad(m, "start_entities[].type renamed", &x);
    let mut x = plain.clone();
    remove_key(&mut x, "", "mode");
    bad(m, "found walk without mode", &x);
    let mut x = nf.clone();
    remove_key(&mut x, "", "message");
    bad(m, "not-found walk without message", &x);
    let mut x = plain.clone();
    x["found"] = json!(false);
    bad(m, "found:false with hops and no message", &x);
    let mut x = prov.clone();
    set(&mut x, "/hops/0/edges/0/episodes", json!("ep"));
    bad(m, "provenance episodes retyped", &x);
}

// ── knowledge_get_ontology ───────────────────────────────────────────────────────────────────

fn sample_ontology() -> Arc<Ontology> {
    Arc::new(Ontology {
        mode: OntologyMode::Strict,
        entity_types: vec![
            EntityTypeDef {
                name: "Person".into(),
                description: Some("A human".into()),
                parent: None,
                identity: true,
                extract: true,
                short_name_resolution: false,
            },
            EntityTypeDef {
                name: "Employee".into(),
                description: None,
                parent: Some("Person".into()),
                identity: false,
                extract: true,
                short_name_resolution: false,
            },
            EntityTypeDef {
                name: "Asserted".into(),
                description: None,
                parent: None,
                identity: false,
                extract: false,
                short_name_resolution: false,
            },
        ],
        relation_types: vec![
            RelationTypeDef {
                name: "REPORTS_TO".into(),
                description: Some("X reports to Y".into()),
                source_types: vec!["Employee".into()],
                target_types: vec!["Person".into()],
                aliases: vec!["MANAGED_BY".into()],
                inverse_aliases: vec!["MANAGES".into()],
                symmetric: true,
                keywords: vec!["report".into()],
                extract: true,
                literal_object: false,
                literal_target: false,
            },
            RelationTypeDef {
                name: "ASSERTED_REL".into(),
                description: None,
                source_types: vec![],
                target_types: vec![],
                aliases: vec![],
                inverse_aliases: vec![],
                symmetric: false,
                keywords: vec![],
                extract: false,
                literal_object: true,
                literal_target: false,
            },
        ],
        ancestor_map: HashMap::new(),
    })
}

#[tokio::test]
async fn ontology_validates_with_and_without_one() {
    let m = "knowledge_get_ontology";
    let free = fixture(vec![], None);
    let none = call(&free.state, m, json!({"group_id": G})).await;
    assert_eq!(none["has_ontology"], false);
    valid(m, &none);
    // The default group when `group_id` is omitted.
    valid(m, &call(&free.state, m, json!({})).await);

    let with = fixture(vec![], Some(sample_ontology()));
    let r = call(&with.state, m, json!({"group_id": G})).await;
    assert_eq!(r["has_ontology"], true);
    assert_eq!(r["entity_types"].as_array().unwrap().len(), 2);
    valid(m, &r);
    let all = call(
        &with.state,
        m,
        json!({"group_id": G, "include_asserted": true}),
    )
    .await;
    assert_eq!(all["relation_types"].as_array().unwrap().len(), 2);
    assert_eq!(all["include_asserted"], true);
    valid(m, &all);

    let mut x = r.clone();
    remove_key(&mut x, "", "ontology_hash");
    bad(m, "ontology_hash dropped", &x);
    let mut x = r.clone();
    set(&mut x, "/relation_types/0/source_type", json!("Employee"));
    bad(m, "relation_type.source_type as a string", &x);
    let mut x = r.clone();
    rename_key(&mut x, "/relation_types/0", "source_type", "source_types");
    bad(m, "relation_type.source_type renamed", &x);
    let mut x = r.clone();
    set(&mut x, "/entity_types/0/identity", json!("yes"));
    bad(m, "entity_type.identity retyped", &x);
    let mut x = r.clone();
    remove_key(&mut x, "/entity_types/1", "parent");
    bad(m, "entity_type.parent dropped", &x);
    let mut x = none.clone();
    remove_key(&mut x, "", "has_ontology");
    bad(m, "has_ontology dropped", &x);
    let mut x = r.clone();
    set(&mut x, "/entity_type_count", json!(-1));
    bad(m, "negative entity_type_count", &x);
    let mut x = r.clone();
    remove_key(&mut x, "", "group_id");
    bad(m, "group_id dropped", &x);
}

// ── knowledge_capabilities ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn capabilities_validates_open_and_degraded() {
    let m = "knowledge_capabilities";
    let open = fixture(vec![], None);
    let r = call(&open.state, m, json!({})).await;
    assert!(r["methods"].as_array().unwrap().len() > 40);
    valid(m, &r);
    // Static build info: answered even with the database down.
    let degraded = make_state(None, vec![], None);
    let d = call(&degraded, m, json!({})).await;
    valid(m, &d);

    let mut x = r.clone();
    set(&mut x, "/protocol_version", json!("1"));
    bad(m, "protocol_version retyped", &x);
    let mut x = r.clone();
    remove_key(&mut x, "", "features");
    bad(m, "features dropped", &x);
    let mut x = r.clone();
    set(&mut x, "/methods", json!("all"));
    bad(m, "methods retyped", &x);
    let mut x = r.clone();
    rename_key(&mut x, "", "server_version", "version");
    bad(m, "server_version renamed", &x);
}

// ── dispatch-level behaviour ─────────────────────────────────────────────────────────────────

/// Every method in this file answers an error (not a result) when the database is down, except
/// `knowledge_capabilities`; and every unexercised method is accounted for.
#[tokio::test]
async fn degraded_guard_and_coverage() {
    assert!(UNEXERCISED.is_empty());
    let degraded = make_state(None, vec![], None);
    for m in [
        "knowledge_resolve_entity",
        "knowledge_get_nodes_by_group",
        "knowledge_get_edges_by_group",
        "knowledge_get_edges_by_uuids",
        "knowledge_get_correction_changes",
        "knowledge_get_affected_work",
        "knowledge_query_cypher",
        "knowledge_list_entities",
        "knowledge_list_relationships",
        "knowledge_get_entity_neighbors",
        "knowledge_walk",
        "knowledge_get_ontology",
    ] {
        let v = try_call(&degraded, m, json!({})).await;
        assert!(
            v.get("error").is_some(),
            "{m} answered in degraded mode: {v}"
        );
    }
    let v = try_call(&degraded, "knowledge_capabilities", json!({})).await;
    assert!(v.get("result").is_some(), "{v}");

    // Unknown params only add `warnings`, which every result schema allows.
    let fx = fixture(vec![], None);
    let r = call(
        &fx.state,
        "knowledge_get_nodes_by_group",
        json!({"bogus": 1}),
    )
    .await;
    assert!(r["warnings"].is_array(), "{r}");
    valid("knowledge_get_nodes_by_group", &r);
}

/// Document supersession and retirement fill the optional `belief.supersession` members
/// (`superseded_by_document`, `in_force_until`, `recorded_at`).
#[tokio::test]
async fn belief_supersession_members_validate_for_documents() {
    let m = "knowledge_get_edges_by_group";
    let fx = fixture(
        vec![
            extraction(&[("A", "B", "fact of d1", None)]),
            extraction(&[("C", "D", "fact of d2", None)]),
            extraction(&[("E", "F", "fact of d3", None)]),
        ],
        None,
    );
    let s = &fx.state;
    for (chunk_id, doc) in [("c1", "d1"), ("c2", "d2"), ("c3", "d3")] {
        let params = json!({
            "chunk_text": format!("text of {chunk_id}"), "chunk_id": chunk_id,
            "source_file": format!("{doc}.md"), "group_id": G, "doc_id": doc,
            "reference_time": "2026-08-04T00:00:00Z",
        });
        let r = call(s, "knowledge_process_chunk", params).await;
        assert_eq!(r["success"], true, "{r}");
    }
    call(
        s,
        "knowledge_supersede_document",
        json!({"group_id": G, "superseded_doc_id": "d1", "superseding_doc_id": "d2",
               "effective_at": "2026-09-01T00:00:00Z"}),
    )
    .await;
    call(
        s,
        "knowledge_retire_document",
        json!({"group_id": G, "doc_id": "d3", "effective_at": "2026-09-02T00:00:00Z"}),
    )
    .await;

    let r = call(
        s,
        m,
        json!({"group_ids": [G], "as_of": "2030-01-01T00:00:00Z", "believed_only": false}),
    )
    .await;
    let sup = |fact: &str| {
        r["edges"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["fact"] == fact)
            .unwrap()["belief"]["supersession"]
            .clone()
    };
    let d1 = sup("fact of d1");
    assert_eq!(d1["cause"], "document_superseded", "{r}");
    assert!(d1["superseded_by_document"].is_string(), "{r}");
    assert!(d1["in_force_until"].is_string(), "{r}");
    assert!(d1["recorded_at"].is_string(), "{r}");
    let d3 = sup("fact of d3");
    assert_eq!(d3["cause"], "document_removed", "{r}");
    assert!(d3["in_force_until"].is_string(), "{r}");
    valid(m, &r);

    let i = r["edges"]
        .as_array()
        .unwrap()
        .iter()
        .position(|e| e["fact"] == "fact of d1")
        .unwrap();
    let mut x = r.clone();
    set(
        &mut x,
        &format!("/edges/{i}/belief/supersession/in_force_until"),
        json!(5),
    );
    bad(m, "supersession.in_force_until retyped", &x);
    let mut x = r.clone();
    remove_key(&mut x, &format!("/edges/{i}/belief/supersession"), "cause");
    bad(m, "supersession.cause dropped", &x);
    let mut x = r.clone();
    set(
        &mut x,
        &format!("/edges/{i}/belief/supersession/superseded_at"),
        json!("2026-09-01 00:00:00"),
    );
    bad(m, "supersession.superseded_at without an offset", &x);
}
