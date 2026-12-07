//! Issue #937 / ADR-0937: real responses of the mutation methods must validate against their
//! published result schemas in `contract/`, and a deliberately broken copy must not.
//!
//! Methods: knowledge_reload_ontology, knowledge_validate_corrections,
//! knowledge_apply_corrections, knowledge_merge_entities, knowledge_add_cross_group_edge,
//! knowledge_rebind_pointers, knowledge_assert_entity, knowledge_assert_relationship.
//!
//! Every response comes from `handlers::dispatch` against a real `Db`.
use crate::common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwapOption;
use common::{assert_invalid, assert_valid, call, remove_key, rename_key, result_of, set, Svc};
use lcg_core::contract::Kind;
use lcg_core::{
    app_state::{AppState, OntologyDriftState},
    dedup_adapter::PassthroughDedupAdapter,
    embedder::OaiEmbedder,
    extractor::MockExtractor,
    ontology::group_ontology_path,
    telemetry::{NoopSink, TelemetrySink},
    Db,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

/// Methods that cannot be driven here (method, reason). Everything in this file's scope is
/// driven by the mock embedder / on-disk fixtures, so this is empty.
const UNEXERCISED: &[(&str, &str)] = &[];

const METHODS: [&str; 8] = [
    "knowledge_reload_ontology",
    "knowledge_validate_corrections",
    "knowledge_apply_corrections",
    "knowledge_merge_entities",
    "knowledge_add_cross_group_edge",
    "knowledge_rebind_pointers",
    "knowledge_assert_entity",
    "knowledge_assert_relationship",
];

#[test]
fn every_method_is_covered_or_listed_unexercised() {
    for m in METHODS {
        assert!(lcg_core::contract::methods().contains(&m), "{m}");
    }
    assert!(UNEXERCISED.is_empty());
}

/// Calls `method`, validates the result and returns it. The result must be a JSON object.
async fn ok(s: &Svc, method: &str, params: Value) -> Value {
    let resp = call(s, method, params).await;
    let r = result_of(&resp);
    assert!(r.is_object(), "{method}: result is not an object: {r}");
    assert_valid(Kind::Result, method, &r);
    r
}

/// A service whose embedder is unreachable (nothing listens on port 1): create paths fall back to
/// zero vectors and report `embedding_warning`.
fn failing_embedder_svc() -> Svc {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("test.db").to_str().unwrap().to_string();
    let db = Db::open(&db_path).unwrap();
    db.connect().unwrap().init_schema(4).unwrap();
    let wal_dir = dir.path().join("wal");
    std::fs::create_dir_all(&wal_dir).unwrap();
    let sink: Arc<dyn TelemetrySink> = Arc::new(NoopSink);
    let state = Arc::new(AppState {
        db: ArcSwapOption::from(Some(Arc::new(db))),
        degraded_reason: Arc::new(Mutex::new(None)),
        embedder: Arc::new(
            OaiEmbedder::new_http("http://127.0.0.1:1/v1/embeddings", "unused-model", 4)
                .expect("valid embedder config"),
        ),
        extractor: Arc::new(MockExtractor),
        dedup: Arc::new(PassthroughDedupAdapter),
        write_lock: Arc::new(RwLock::new(())),
        sink,
        db_path,
        wal_root: Some(wal_dir),
        wal_max_events_per_file: 10_000,
        wal_max_bytes_per_file: 5 * 1024 * 1024,
        embedding_model: "bge-base-en-v1.5".to_string(),
        wal_writers: Arc::new(Mutex::new(HashMap::new())),
        active_writes: Arc::new(AtomicUsize::new(0)),
        rebuild_jobs: Arc::new(Mutex::new(HashMap::new())),
        ingest_jobs: Default::default(),
        workspace_root: Some(dir.path().to_path_buf()),
        indices_built: Arc::new(AtomicBool::new(false)),
        cancel_token: CancellationToken::new(),
        cancelled_chunks: Arc::new(AtomicUsize::new(0)),
        ontology: None,
        ontology_drift: Arc::new(Mutex::new(OntologyDriftState::default())),
        group_ontologies: Arc::new(Mutex::new(HashMap::new())),
        search_stages: Default::default(),
        chunk_inflight: Default::default(),
        embedding_cache: Arc::new(lcg_core::EmbeddingCache::new()),
    });
    Svc { dir, state }
}

async fn assert_entity(s: &Svc, name: &str, group: &str) -> String {
    let r = ok(
        s,
        "knowledge_assert_entity",
        json!({"name": name, "group_id": group, "summary": format!("{name} summary")}),
    )
    .await;
    r["entity_uuid"].as_str().unwrap().to_string()
}

async fn assert_edge(s: &Svc, src: &str, pred: &str, dst: &str, group: &str) -> String {
    let r = ok(
        s,
        "knowledge_assert_relationship",
        json!({"source_name": src, "target_name": dst, "predicate": pred, "group_id": group}),
    )
    .await;
    r["edge_uuid"].as_str().unwrap().to_string()
}

fn write_corrections(s: &Svc, yaml: &str) {
    let dir = s.dir.path().join(".liminis");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("knowledge-corrections.yaml"), yaml).unwrap();
}

// ── knowledge_assert_entity ──────────────────────────────────────────────────

#[tokio::test]
async fn assert_entity_create_update_and_kind() {
    let s = common::svc(true);
    let created = ok(
        &s,
        "knowledge_assert_entity",
        json!({"name": "Alice", "group_id": "g", "summary": "s", "attributes": {"a": 1}}),
    )
    .await;
    assert_eq!(created["created"], true);
    assert!(created["embedding_warning"].is_null());

    // Re-assert: update path.
    let updated = ok(
        &s,
        "knowledge_assert_entity",
        json!({"name": "Alice", "group_id": "g", "summary": "changed"}),
    )
    .await;
    assert_eq!(updated["created"], false);
    assert_eq!(updated["entity_uuid"], created["entity_uuid"]);

    // By uuid, with a kind on a new entity.
    let kinded = ok(
        &s,
        "knowledge_assert_entity",
        json!({"name": "Paris", "group_id": "g", "kind": "Place", "labels": ["Entity", "Place"]}),
    )
    .await;
    assert_eq!(kinded["created"], true);
    let by_uuid = ok(
        &s,
        "knowledge_assert_entity",
        json!({"name": "Paris", "group_id": "g", "entity_uuid": kinded["entity_uuid"]}),
    )
    .await;
    assert_eq!(by_uuid["created"], false);

    // Negatives.
    assert_invalid(
        Kind::Result,
        "knowledge_assert_entity",
        "entity_uuid renamed",
        &{
            let mut r = created.clone();
            rename_key(&mut r, "", "entity_uuid", "uuid");
            r
        },
    );
    assert_invalid(
        Kind::Result,
        "knowledge_assert_entity",
        "created retyped",
        &{
            let mut r = created.clone();
            set(&mut r, "/created", json!("yes"));
            r
        },
    );
    assert_invalid(
        Kind::Result,
        "knowledge_assert_entity",
        "embedding_warning dropped",
        &{
            let mut r = created.clone();
            remove_key(&mut r, "", "embedding_warning");
            r
        },
    );
}

#[tokio::test]
async fn assert_entity_embedder_unavailable_reports_a_warning_string() {
    let s = failing_embedder_svc();
    let r = ok(
        &s,
        "knowledge_assert_entity",
        json!({"name": "Offline Corp", "group_id": "g", "summary": "has a summary"}),
    )
    .await;
    assert_eq!(r["created"], true);
    assert!(r["embedding_warning"].is_string(), "{r}");
    let mut broken = r.clone();
    set(&mut broken, "/embedding_warning", json!(7));
    assert_invalid(
        Kind::Result,
        "knowledge_assert_entity",
        "embedding_warning retyped",
        &broken,
    );
}

// ── knowledge_assert_relationship ────────────────────────────────────────────

#[tokio::test]
async fn assert_relationship_create_update_and_warning() {
    let s = common::svc(true);
    assert_entity(&s, "Alice", "g").await;
    assert_entity(&s, "Bob", "g").await;
    let created = ok(
        &s,
        "knowledge_assert_relationship",
        json!({"source_name": "Alice", "target_name": "Bob", "predicate": "KNOWS",
               "group_id": "g", "valid_at": "2025-01-01T00:00:00Z", "attributes": {"k": "v"}}),
    )
    .await;
    assert_eq!(created["created"], true);
    assert!(created["embedding_warning"].is_null());

    let updated = ok(
        &s,
        "knowledge_assert_relationship",
        json!({"source_name": "Alice", "target_name": "Bob", "predicate": "KNOWS",
               "group_id": "g", "fact": "Alice really knows Bob"}),
    )
    .await;
    assert_eq!(updated["created"], false);
    assert_eq!(updated["edge_uuid"], created["edge_uuid"]);

    assert_invalid(
        Kind::Result,
        "knowledge_assert_relationship",
        "edge_uuid renamed",
        &{
            let mut r = created.clone();
            rename_key(&mut r, "", "edge_uuid", "uuid");
            r
        },
    );
    assert_invalid(
        Kind::Result,
        "knowledge_assert_relationship",
        "created dropped",
        &{
            let mut r = created.clone();
            remove_key(&mut r, "", "created");
            r
        },
    );
    assert_invalid(
        Kind::Result,
        "knowledge_assert_relationship",
        "edge_uuid retyped",
        &{
            let mut r = created.clone();
            set(&mut r, "/edge_uuid", json!(5));
            r
        },
    );

    // Embedder unavailable: the entities need an embedder too, so create them directly in a
    // working service's DB? Not possible across services; the failing embedder only warns on
    // create, so the endpoints are asserted (with their own warnings) first.
    let f = failing_embedder_svc();
    assert_entity(&f, "A", "g").await;
    assert_entity(&f, "B", "g").await;
    let w = ok(
        &f,
        "knowledge_assert_relationship",
        json!({"source_name": "A", "target_name": "B", "predicate": "KNOWS", "group_id": "g"}),
    )
    .await;
    assert!(w["embedding_warning"].is_string(), "{w}");
}

// ── knowledge_merge_entities ─────────────────────────────────────────────────

#[tokio::test]
async fn merge_entities_dry_run_real_and_failures() {
    let s = common::svc(true);
    let canon = assert_entity(&s, "Alice Smith", "g").await;
    // Two same-named aliases are not creatable by name (assert_entity upserts), so use
    // distinct alias names.
    let a1 = assert_entity(&s, "Alice S.", "g").await;
    let _a2 = assert_entity(&s, "A. Smith", "g").await;
    assert_entity(&s, "Bob", "g").await;
    assert_entity(&s, "Carol", "g").await;
    assert_edge(&s, "Alice S.", "KNOWS", "Bob", "g").await;
    assert_edge(&s, "Alice Smith", "KNOWS", "Bob", "g").await; // duplicate once merged
    assert_edge(&s, "A. Smith", "LIKES", "Carol", "g").await;

    // Dry run: carries `plan`.
    let dry = ok(
        &s,
        "knowledge_merge_entities",
        json!({"canonical_name": "Alice Smith", "alias_names": ["Alice S.", "A. Smith"],
               "group_id": "g", "dry_run": true}),
    )
    .await;
    assert_eq!(dry["success"], true, "{dry}");
    assert!(
        dry["plan"]["aliases"].as_array().unwrap().len() == 2,
        "{dry}"
    );
    assert_eq!(dry["canonical_uuid"], canon);

    // Real merge: no `plan`; a soft error for an unmatched alias name.
    let real = ok(
        &s,
        "knowledge_merge_entities",
        json!({"canonical_uuid": canon, "alias_uuids": [a1], "alias_names": ["A. Smith", "Nobody"],
               "group_id": "g", "kind": "Entity"}),
    )
    .await;
    assert!(real.get("plan").is_none(), "{real}");
    assert_eq!(real["success"], true, "{real}");
    assert_eq!(real["merged_count"], 2);
    assert!(
        !real["errors"].as_array().unwrap().is_empty(),
        "expected the unmatched alias to be reported: {real}"
    );

    // Already merged -> skipped.
    let again = ok(
        &s,
        "knowledge_merge_entities",
        json!({"canonical_uuid": canon, "alias_uuids": [a1], "group_id": "g"}),
    )
    .await;
    assert_eq!(again["skipped"], 1, "{again}");

    // merge_all_by_name with nothing to merge.
    let sweep = ok(
        &s,
        "knowledge_merge_entities",
        json!({"canonical_name": "Bob", "merge_all_by_name": true, "group_id": "g"}),
    )
    .await;
    assert_eq!(sweep["merged_count"], 0);

    // Hard failures are in-band: no canonical, no aliases, unknown canonical.
    let f1 = ok(
        &s,
        "knowledge_merge_entities",
        json!({"alias_names": ["Bob"], "group_id": "g"}),
    )
    .await;
    assert_eq!(f1["success"], false);
    assert_eq!(f1["canonical_uuid"], "");
    let f2 = ok(
        &s,
        "knowledge_merge_entities",
        json!({"canonical_name": "Bob", "group_id": "g"}),
    )
    .await;
    assert_eq!(f2["success"], false);
    let f3 = ok(
        &s,
        "knowledge_merge_entities",
        json!({"canonical_name": "Nobody", "alias_names": ["Bob"], "group_id": "g", "dry_run": true}),
    )
    .await;
    assert_eq!(f3["success"], false);
    assert!(f3.get("plan").is_none());

    // Foreign-group canonical.
    let other = assert_entity(&s, "Dave", "other").await;
    let f4 = ok(
        &s,
        "knowledge_merge_entities",
        json!({"canonical_uuid": other, "alias_names": ["Bob"], "group_id": "g"}),
    )
    .await;
    assert_eq!(f4["success"], false);
    assert_eq!(f4["canonical_uuid"], other);

    // Negatives.
    assert_invalid(
        Kind::Result,
        "knowledge_merge_entities",
        "merged_count renamed",
        &{
            let mut r = real.clone();
            rename_key(&mut r, "", "merged_count", "merged");
            r
        },
    );
    assert_invalid(
        Kind::Result,
        "knowledge_merge_entities",
        "success retyped",
        &{
            let mut r = real.clone();
            set(&mut r, "/success", json!("true"));
            r
        },
    );
    assert_invalid(
        Kind::Result,
        "knowledge_merge_entities",
        "plan alias field dropped",
        &{
            let mut r = dry.clone();
            remove_key(&mut r, "/plan/aliases/0", "active_edges");
            r
        },
    );
    assert_invalid(
        Kind::Result,
        "knowledge_merge_entities",
        "errors retyped",
        &{
            let mut r = real.clone();
            set(&mut r, "/errors", json!("boom"));
            r
        },
    );
}

// ── knowledge_add_cross_group_edge / knowledge_rebind_pointers ───────────────

#[tokio::test]
async fn cross_group_edge_and_rebind() {
    let s = common::svc(true);
    let src = assert_entity(&s, "Alice", "ga").await;
    assert_entity(&s, "Bob", "gb").await;

    // {uuid} source (own group) + foreign target -> src pointer null, dst pointer bound.
    let edge = ok(
        &s,
        "knowledge_add_cross_group_edge",
        json!({"name": "KNOWS", "group_id": "ga", "fact": "Alice knows Bob",
               "source": {"uuid": src},
               "target": {"source_group_id": "gb", "endpoint_name": "Bob"},
               "target_kind": "Entity"}),
    )
    .await;
    assert!(edge["cross_group_pointers"]["src"].is_null(), "{edge}");
    assert_eq!(
        edge["cross_group_pointers"]["dst"]["binding_state"],
        "bound"
    );
    assert!(edge["cross_group_pointers"]["dst"]["resolved_uuid"].is_string());

    // Both foreign; one endpoint does not exist: the edge is still created, with that pointer
    // `unbound` and an empty `target_node_uuid`.
    let both = ok(
        &s,
        "knowledge_add_cross_group_edge",
        json!({"name": "KNOWS", "group_id": "ga", "fact": "Bob knows Alice",
               "source": {"source_group_id": "gb", "endpoint_name": "Bob"},
               "target": {"source_group_id": "gb", "endpoint_name": "Nobody"}}),
    )
    .await;
    assert_eq!(both["target_node_uuid"], "");
    assert_eq!(
        both["cross_group_pointers"]["dst"]["binding_state"],
        "unbound"
    );
    assert!(both["cross_group_pointers"]["dst"]["resolved_uuid"].is_null());
    let both_ok = ok(
        &s,
        "knowledge_add_cross_group_edge",
        json!({"name": "KNOWS", "group_id": "ga", "fact": "Bob knows Alice, again",
               "source": {"source_group_id": "gb", "endpoint_name": "Bob"},
               "target": {"uuid": src}}),
    )
    .await;
    assert!(both_ok["cross_group_pointers"]["dst"].is_null());
    assert!(both_ok["cross_group_pointers"]["src"].is_object());

    // Rebind: a fresh pointer is skipped by the staleness gate or re-checked; either way the
    // counters validate.
    let rebind = ok(
        &s,
        "knowledge_rebind_pointers",
        json!({"source_group_id": "gb"}),
    )
    .await;
    assert!(rebind["checked"].is_u64() && rebind["staleness_skipped"].is_u64());
    // A group nobody points to.
    let none = ok(
        &s,
        "knowledge_rebind_pointers",
        json!({"source_group_id": "nobody"}),
    )
    .await;
    assert_eq!(none["checked"], 0);

    // Make a pointer unbound: purge the target group, then rebind.
    let del = call(
        &s,
        "knowledge_delete_by_group",
        json!({"group_ids": ["gb"], "confirm": true}),
    )
    .await;
    assert!(del.get("result").is_some(), "{del}");
    let after = ok(
        &s,
        "knowledge_rebind_pointers",
        json!({"source_group_id": "gb"}),
    )
    .await;
    assert!(after["checked"].as_u64().unwrap() >= 1, "{after}");
    assert!(after["unbound"].as_u64().unwrap() >= 1, "{after}");

    // An edge whose foreign endpoint no longer exists is still created, with an unbound pointer.
    let unbound = ok(
        &s,
        "knowledge_add_cross_group_edge",
        json!({"name": "KNOWS", "group_id": "ga", "fact": "dangling",
               "source": {"uuid": src},
               "target": {"source_group_id": "gb", "endpoint_name": "Bob"}}),
    )
    .await;
    assert_eq!(
        unbound["cross_group_pointers"]["dst"]["binding_state"],
        "unbound"
    );

    // Negatives.
    assert_invalid(
        Kind::Result,
        "knowledge_add_cross_group_edge",
        "cross_group_pointers dropped",
        &{
            let mut r = edge.clone();
            remove_key(&mut r, "", "cross_group_pointers");
            r
        },
    );
    assert_invalid(
        Kind::Result,
        "knowledge_add_cross_group_edge",
        "pointer binding_state out of range",
        &{
            let mut r = edge.clone();
            set(
                &mut r,
                "/cross_group_pointers/dst/binding_state",
                json!("maybe"),
            );
            r
        },
    );
    assert_invalid(
        Kind::Result,
        "knowledge_add_cross_group_edge",
        "src pointer absent",
        &{
            let mut r = edge.clone();
            remove_key(&mut r, "/cross_group_pointers", "src");
            r
        },
    );
    assert_invalid(
        Kind::Result,
        "knowledge_add_cross_group_edge",
        "source_node_uuid renamed",
        &{
            let mut r = edge.clone();
            rename_key(&mut r, "", "source_node_uuid", "source");
            r
        },
    );
    assert_invalid(
        Kind::Result,
        "knowledge_rebind_pointers",
        "bound renamed",
        &{
            let mut r = rebind.clone();
            rename_key(&mut r, "", "bound", "rebound");
            r
        },
    );
    assert_invalid(
        Kind::Result,
        "knowledge_rebind_pointers",
        "checked retyped",
        &{
            let mut r = rebind.clone();
            set(&mut r, "/checked", json!("3"));
            r
        },
    );
    assert_invalid(
        Kind::Result,
        "knowledge_rebind_pointers",
        "staleness_skipped dropped",
        &{
            let mut r = rebind.clone();
            remove_key(&mut r, "", "staleness_skipped");
            r
        },
    );
}

// ── knowledge_validate_corrections / knowledge_apply_corrections ─────────────

#[tokio::test]
async fn corrections_validate_and_apply() {
    let s = common::svc(true);

    // No file at all.
    let v0 = ok(&s, "knowledge_validate_corrections", json!({})).await;
    assert_eq!(v0["valid"], true);
    assert_eq!(v0["total_corrections"], 0);
    let a0 = ok(&s, "knowledge_apply_corrections", json!({})).await;
    assert_eq!(a0["message"], "No corrections file found");
    assert_eq!(a0["success"], true);

    assert_entity(&s, "Alice Smith", "g").await;
    assert_entity(&s, "Alice S.", "g").await;
    assert_entity(&s, "Bob", "g").await;
    let edge = assert_edge(&s, "Alice Smith", "KNOWS", "Bob", "g").await;

    // Empty file.
    write_corrections(&s, "corrections: []\n");
    let a_empty = ok(&s, "knowledge_apply_corrections", json!({})).await;
    assert_eq!(a_empty["message"], "Corrections file is empty");

    // Valid file: one same_as (aliases are strings) and one retract.
    write_corrections(
        &s,
        &format!(
            "corrections:\n  - id: c1\n    type: same_as\n    canonical: Alice Smith\n    aliases:\n      - Alice S.\n  - id: c2\n    type: retract\n    edge_uuid: {edge}\n"
        ),
    );
    let v1 = ok(&s, "knowledge_validate_corrections", json!({})).await;
    assert_eq!(v1["valid"], true, "{v1}");
    assert_eq!(v1["total_corrections"], 2);
    assert_eq!(v1["unapplied_corrections"], 2);

    // `corrections_file` is not a param: ignored, reported in `warnings`.
    let v_warn = ok(
        &s,
        "knowledge_validate_corrections",
        json!({"corrections_file": "other.yaml"}),
    )
    .await;
    assert!(
        v_warn["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("corrections_file")),
        "{v_warn}"
    );

    // Dry run: applied 0, details prefixed `dry_run:`.
    let dry = ok(&s, "knowledge_apply_corrections", json!({"dry_run": true})).await;
    assert_eq!(dry["applied"], 0);
    let actions: Vec<&str> = dry["details"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["action"].as_str().unwrap())
        .collect();
    assert_eq!(actions, ["dry_run:same_as", "dry_run:retract"], "{dry}");

    // Real apply, then re-apply (skipped).
    let real = ok(&s, "knowledge_apply_corrections", json!({})).await;
    assert_eq!(real["success"], true, "{real}");
    assert_eq!(real["applied"], 2);
    let actions: Vec<&str> = real["details"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["action"].as_str().unwrap())
        .collect();
    assert_eq!(actions, ["same_as", "retract"]);
    let again = ok(&s, "knowledge_apply_corrections", json!({})).await;
    assert_eq!(again["skipped"], 2);
    assert_eq!(again["applied"], 0);
    let v_applied = ok(&s, "knowledge_validate_corrections", json!({})).await;
    assert_eq!(v_applied["unapplied_corrections"], 0);

    // Invalid entries: missing canonical, unknown type, missing edge, unknown uuid.
    write_corrections(
        &s,
        "corrections:\n  - id: b1\n    type: same_as\n    aliases: [X]\n  - id: b2\n    type: bogus\n  - id: b3\n    type: retract\n  - id: b4\n    type: retract\n    edge_uuid: nope\n",
    );
    let v_bad = ok(&s, "knowledge_validate_corrections", json!({})).await;
    assert_eq!(v_bad["valid"], false);
    assert!(v_bad["issues"].as_array().unwrap().len() >= 4, "{v_bad}");
    let a_bad = ok(&s, "knowledge_apply_corrections", json!({})).await;
    assert_eq!(a_bad["success"], false);
    assert!(!a_bad["errors"].as_array().unwrap().is_empty());

    // Clients that send `aliases` as objects: the file does not parse. Both methods report it
    // in-band.
    write_corrections(
        &s,
        "corrections:\n  - id: o1\n    type: same_as\n    canonical: Alice Smith\n    aliases:\n      - name: Alice S.\n",
    );
    let v_obj = ok(&s, "knowledge_validate_corrections", json!({})).await;
    assert_eq!(v_obj["valid"], false);
    assert_eq!(v_obj["message"], "Failed to read corrections file");
    assert!(v_obj["issues"][0]
        .as_str()
        .unwrap()
        .contains("YAML parse error"));
    let a_obj = ok(&s, "knowledge_apply_corrections", json!({})).await;
    assert_eq!(a_obj["success"], false);
    assert!(a_obj["errors"][0]
        .as_str()
        .unwrap()
        .contains("Failed to read corrections file"));

    // Alias cycle.
    write_corrections(
        &s,
        "corrections:\n  - id: y1\n    type: same_as\n    canonical: A\n    aliases: [B]\n  - id: y2\n    type: same_as\n    canonical: B\n    aliases: [A]\n",
    );
    let v_cycle = ok(&s, "knowledge_validate_corrections", json!({})).await;
    assert_eq!(v_cycle["valid"], false);

    // Negatives: validate.
    assert_invalid(
        Kind::Result,
        "knowledge_validate_corrections",
        "issues renamed",
        &{
            let mut r = v_bad.clone();
            rename_key(&mut r, "", "issues", "problems");
            r
        },
    );
    assert_invalid(
        Kind::Result,
        "knowledge_validate_corrections",
        "valid retyped",
        &{
            let mut r = v1.clone();
            set(&mut r, "/valid", json!("yes"));
            r
        },
    );
    assert_invalid(
        Kind::Result,
        "knowledge_validate_corrections",
        "total_corrections dropped",
        &{
            let mut r = v1.clone();
            remove_key(&mut r, "", "total_corrections");
            r
        },
    );
    // Negatives: apply.
    assert_invalid(
        Kind::Result,
        "knowledge_apply_corrections",
        "details action out of range",
        &{
            let mut r = real.clone();
            set(&mut r, "/details/0/action", json!("merge"));
            r
        },
    );
    assert_invalid(
        Kind::Result,
        "knowledge_apply_corrections",
        "applied renamed",
        &{
            let mut r = real.clone();
            rename_key(&mut r, "", "applied", "applied_count");
            r
        },
    );
    assert_invalid(
        Kind::Result,
        "knowledge_apply_corrections",
        "details entry id dropped",
        &{
            let mut r = real.clone();
            remove_key(&mut r, "/details/0", "id");
            r
        },
    );
    assert_invalid(
        Kind::Result,
        "knowledge_apply_corrections",
        "errors retyped",
        &{
            let mut r = a_bad.clone();
            set(&mut r, "/errors", json!("boom"));
            r
        },
    );
}

// ── knowledge_reload_ontology ────────────────────────────────────────────────

const A: &str = "mode: open\nentity_types:\n  - name: Person\n";
const PERSON_ID: &str = "mode: open\nentity_types:\n  - name: Person\n    identity: true\n";

fn write_ontology(s: &Svc, group: &str, yaml: &str) {
    let path = group_ontology_path(s.dir.path(), group).unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, yaml).unwrap();
}

#[tokio::test]
async fn reload_ontology_variants() {
    let s = common::svc(true);

    // First resolution of a group without an ontology: previous_hash null, new_hash "none".
    let first = ok(&s, "knowledge_reload_ontology", json!({"group_id": "g"})).await;
    assert!(first["previous_hash"].is_null(), "{first}");
    assert_eq!(first["new_hash"], "none");
    assert_eq!(first["changed"], false);
    assert!(first["identity_refusal"].is_null());
    assert!(first["drift"]["drift_summary"].is_null());

    // Adopt a file written afterwards: changed, previous_hash now a string ("none").
    write_ontology(&s, "g", A);
    let adopted = ok(&s, "knowledge_reload_ontology", json!({"group_id": "g"})).await;
    assert_eq!(adopted["changed"], true, "{adopted}");
    assert_eq!(adopted["previous_hash"], "none");
    assert!(adopted["new_hash"].as_str().unwrap().len() > 4);

    // Idempotent no-op reload.
    let noop = ok(&s, "knowledge_reload_ontology", json!({"group_id": "g"})).await;
    assert_eq!(noop["changed"], false);
    assert_eq!(noop["previous_hash"], noop["new_hash"]);

    // Identity refusal: Person entities exist, then `identity: true` is added.
    assert_entity_with_labels(&s, "Ada", "g", &["Entity", "Person"]).await;
    write_ontology(&s, "g", PERSON_ID);
    let refused = ok(&s, "knowledge_reload_ontology", json!({"group_id": "g"})).await;
    assert!(refused["identity_refusal"].is_object(), "{refused}");
    assert_eq!(refused["identity_refusal"]["label"], "Person");
    assert_eq!(refused["identity_refusal"]["adding"], true);
    assert!(refused["identity_refusal"]["count"].as_u64().unwrap() >= 1);

    // A group with drift: ingest happened under one ontology, now another is resolved.
    // (Drift summary text is validated whenever present.)
    write_ontology(&s, "d", A);
    ok(&s, "knowledge_reload_ontology", json!({"group_id": "d"})).await;

    // Negatives.
    assert_invalid(
        Kind::Result,
        "knowledge_reload_ontology",
        "new_hash renamed",
        &{
            let mut r = adopted.clone();
            rename_key(&mut r, "", "new_hash", "hash");
            r
        },
    );
    assert_invalid(
        Kind::Result,
        "knowledge_reload_ontology",
        "drift.drifted retyped",
        &{
            let mut r = adopted.clone();
            set(&mut r, "/drift/drifted", json!("no"));
            r
        },
    );
    assert_invalid(
        Kind::Result,
        "knowledge_reload_ontology",
        "identity_refusal.count dropped",
        &{
            let mut r = refused.clone();
            remove_key(&mut r, "/identity_refusal", "count");
            r
        },
    );
    assert_invalid(
        Kind::Result,
        "knowledge_reload_ontology",
        "identity_refusal dropped",
        &{
            let mut r = adopted.clone();
            remove_key(&mut r, "", "identity_refusal");
            r
        },
    );
    assert_invalid(
        Kind::Result,
        "knowledge_reload_ontology",
        "changed retyped",
        &{
            let mut r = adopted.clone();
            set(&mut r, "/changed", json!(1));
            r
        },
    );
}

async fn assert_entity_with_labels(s: &Svc, name: &str, group: &str, labels: &[&str]) -> String {
    let r = ok(
        s,
        "knowledge_assert_entity",
        json!({"name": name, "group_id": group, "labels": labels}),
    )
    .await;
    r["entity_uuid"].as_str().unwrap().to_string()
}
