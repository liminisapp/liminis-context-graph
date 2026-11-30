//! Issue #937 (ADR-0937): unknown top-level params are reported (default) or rejected
//! (`_strict: true`), and an unknown method is `Method not found` even in degraded mode.

use crate::common;

use common::{call, svc};
use serde_json::json;

fn warnings(resp: &serde_json::Value) -> Vec<String> {
    resp["result"]["warnings"]
        .as_array()
        .map(|a| a.iter().map(|w| w.as_str().unwrap().to_string()).collect())
        .unwrap_or_default()
}

// ── FR-013 / FR-014: existence before the degraded guard ─────────────────────────────────────

#[tokio::test]
async fn unknown_method_in_degraded_mode_is_method_not_found() {
    let s = svc(false);
    let r = call(&s, "knowledge_recover_autonomous", json!({})).await;
    assert_eq!(r["error"]["code"], -32000, "{r}");
    assert_eq!(
        r["error"]["message"],
        "IPC error: Method not found: knowledge_recover_autonomous"
    );
}

#[tokio::test]
async fn unknown_method_when_healthy_is_unchanged() {
    let s = svc(true);
    let r = call(&s, "knowledge_recover_autonomous", json!({})).await;
    assert_eq!(r["error"]["code"], -32000);
    assert!(r["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Method not found: knowledge_recover_autonomous"));
}

#[tokio::test]
async fn existing_db_method_in_degraded_mode_still_db_unavailable() {
    let s = svc(false);
    let r = call(&s, "knowledge_get_episodes", json!({"last_n": 1})).await;
    assert_eq!(r["error"]["code"], -32001, "{r}");
}

#[tokio::test]
async fn exempt_method_in_degraded_mode_still_works() {
    let s = svc(false);
    let r = call(&s, "knowledge_capabilities", json!({})).await;
    assert!(r.get("result").is_some(), "{r}");
    let r = call(&s, "health_check", json!({})).await;
    assert_eq!(r["result"]["state"], "degraded");
}

#[tokio::test]
async fn unknown_method_with_unknown_params_is_only_method_not_found() {
    for open in [true, false] {
        let s = svc(open);
        let r = call(&s, "nope", json!({"offset": 1, "_strict": true})).await;
        assert_eq!(r["error"]["code"], -32000, "{r}");
        assert!(r["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Method not found: nope"));
        assert!(r.get("result").is_none());
    }
}

// ── FR-008 / FR-011: default mode warns ──────────────────────────────────────────────────────

#[tokio::test]
async fn unknown_param_is_reported_in_warnings_and_result_is_otherwise_unchanged() {
    let s = svc(true);
    let clean = call(&s, "knowledge_get_episodes", json!({"last_n": 5})).await;
    assert!(clean["result"].get("warnings").is_none(), "{clean}");

    let dirty = call(
        &s,
        "knowledge_get_episodes",
        json!({"last_n": 5, "offset": 10}),
    )
    .await;
    assert_eq!(
        warnings(&dirty),
        vec!["unknown param 'offset' for knowledge_get_episodes: ignored"]
    );
    let mut stripped = dirty.clone();
    stripped["result"]
        .as_object_mut()
        .unwrap()
        .remove("warnings");
    assert_eq!(stripped, clean);
}

#[tokio::test]
async fn every_unknown_param_is_named() {
    let s = svc(true);
    let r = call(
        &s,
        "knowledge_find_entities",
        json!({"query": "x", "center_node_uuid": "u", "limit": 3}),
    )
    .await;
    let w = warnings(&r);
    assert_eq!(w.len(), 2, "{r}");
    assert!(w.iter().any(|m| m.contains("'center_node_uuid'")));
    assert!(w.iter().any(|m| m.contains("'limit'")));
}

#[tokio::test]
async fn reserved_keys_are_never_reported() {
    let s = svc(true);
    let r = call(
        &s,
        "knowledge_status",
        json!({"_progress_token": "t", "_strict": false}),
    )
    .await;
    assert!(r["result"].get("warnings").is_none(), "{r}");
}

#[tokio::test]
async fn warnings_merge_with_existing_warnings() {
    // A defaulting write already carries the implicit-default-group warning (#856).
    let s = svc(true);
    let r = call(
        &s,
        "knowledge_add_episode",
        json!({"name": "n", "episode_body": "b", "offset": 1}),
    )
    .await;
    let w = warnings(&r);
    assert_eq!(w.len(), 2, "{r}");
    assert!(w[0].contains("default group"), "{w:?}");
    assert!(w[1].contains("unknown param 'offset'"), "{w:?}");
}

#[tokio::test]
async fn free_form_members_are_not_inspected() {
    let s = svc(true);
    let r = call(
        &s,
        "knowledge_assert_entity",
        json!({"name": "A", "group_id": "g", "kind": "Person", "attributes": {"zzz": 1}}),
    )
    .await;
    assert!(r["result"].get("warnings").is_none(), "{r}");
}

// ── FR-009: strict mode rejects before any side effect ───────────────────────────────────────

#[tokio::test]
async fn strict_mode_rejects_unknown_params_with_no_side_effect() {
    let s = svc(true);
    let r = call(
        &s,
        "knowledge_add_episode",
        json!({"name": "n", "episode_body": "b", "group_id": "g", "offset": 1, "_strict": true}),
    )
    .await;
    assert_eq!(r["error"]["code"], -32602, "{r}");
    assert_eq!(r["error"]["data"]["reason"], "unknown_params");
    assert_eq!(r["error"]["data"]["params"], json!(["offset"]));
    assert!(r["error"]["message"].as_str().unwrap().contains("'offset'"));

    let eps = call(
        &s,
        "knowledge_get_episodes",
        json!({"last_n": 10, "group_id": "g"}),
    )
    .await;
    assert_eq!(eps["result"]["episodes"], json!([]), "{eps}");
    assert!(!s.dir.path().join("wal").join("g").exists());
}

#[tokio::test]
async fn non_boolean_strict_is_rejected_not_silently_lenient() {
    let s = svc(true);
    for bad in [json!("true"), json!(1), json!(null)] {
        let r = call(
            &s,
            "knowledge_get_episodes",
            json!({"last_n": 1, "_strict": bad}),
        )
        .await;
        assert_eq!(r["error"]["code"], -32602, "{r}");
        assert_eq!(r["error"]["data"]["reason"], "invalid_strict", "{r}");
    }
    // `false` stays the lenient default.
    let r = call(
        &s,
        "knowledge_get_episodes",
        json!({"last_n": 1, "offset": 1, "_strict": false}),
    )
    .await;
    assert!(r.get("result").is_some(), "{r}");
}

#[tokio::test]
async fn strict_mode_with_only_known_params_behaves_normally() {
    let s = svc(true);
    let r = call(
        &s,
        "knowledge_get_episodes",
        json!({"last_n": 1, "_strict": true}),
    )
    .await;
    assert!(r.get("result").is_some(), "{r}");
    assert!(r["result"].get("warnings").is_none());
}

#[tokio::test]
async fn strict_rejection_precedes_the_degraded_guard() {
    let s = svc(false);
    let r = call(
        &s,
        "knowledge_get_episodes",
        json!({"offset": 1, "_strict": true}),
    )
    .await;
    assert_eq!(r["error"]["code"], -32602, "{r}");
    // Without unknown params, strict mode does not mask the outage.
    let r = call(
        &s,
        "knowledge_get_episodes",
        json!({"last_n": 1, "_strict": true}),
    )
    .await;
    assert_eq!(r["error"]["code"], -32001, "{r}");
}

// ── audited mismatches (SC-003): each is now reported ────────────────────────────────────────

#[tokio::test]
async fn audited_ignored_params_are_reported() {
    let s = svc(true);
    for (method, bad) in [
        ("knowledge_get_episodes", "offset"),
        ("knowledge_get_entity_neighbors", "center_node_uuid"),
        ("knowledge_reprocess_entity_types", "group_ids"),
        ("knowledge_apply_corrections", "corrections_file"),
        ("knowledge_query_cypher", "params"),
    ] {
        let mut p = json!({});
        p[bad] = json!("x");
        p["_strict"] = json!(true);
        let r = call(&s, method, p).await;
        assert_eq!(r["error"]["code"], -32602, "{method}: {r}");
        assert_eq!(r["error"]["data"]["params"], json!([bad]), "{method}");
    }
}
