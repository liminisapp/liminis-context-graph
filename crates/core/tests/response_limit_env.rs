//! Issue #1034 (ADR-1034): with the reply ceiling set low (installed once, as `main` does at
//! startup), no read reply exceeds it. Every read-only method is enumerated from
//! `write_policy::CLASSIFICATION`, so a new read cannot ship without being assigned here: a
//! pageable read is cut at an item boundary with `truncated: true` and a `next_cursor`, any other
//! read fails with `response_too_large` (`-32007`).
//!
//! Own integration binary: the ceiling is a once-per-process `OnceLock`.

#[path = "it/common/mod.rs"]
mod common;

use common::Svc;
use lcg_core::write_policy::{WriteClass, CLASSIFICATION};
use lcg_core::{Conn, EntityRow, EpisodicRow, RelatesToEdge};
use serde_json::{json, Value};

const CEILING: usize = 8192;
const G: &str = "lim";
const BIG_G: &str = "big";
const WALK_G: &str = "walkbig";
const DIM: usize = 4;
const SPOKES: usize = 24;

fn install() {
    let _ = lcg_core::response_limits::install_response_max_bytes(CEILING);
    assert_eq!(
        lcg_core::response_limits::configured_response_max_bytes(),
        CEILING
    );
}

fn ts(secs: i64) -> String {
    let base = chrono::NaiveDate::from_ymd_opt(2026, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap();
    (base + chrono::Duration::seconds(secs))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

fn entity(uuid: &str, group: &str, secs: i64) -> EntityRow {
    EntityRow {
        uuid: uuid.to_string(),
        name: format!("name-{uuid}"),
        group_id: group.to_string(),
        labels: vec!["Entity".to_string()],
        kind: "Entity".to_string(),
        created_at: ts(secs),
        name_embedding: vec![0.1; DIM],
        summary: format!("{uuid} {}", "s".repeat(500)),
        attributes: "{}".to_string(),
        ..Default::default()
    }
}

fn edge(uuid: &str, src: &str, dst: &str, secs: i64) -> RelatesToEdge {
    RelatesToEdge {
        uuid: uuid.to_string(),
        name: "KNOWS".to_string(),
        source_node_uuid: src.to_string(),
        target_node_uuid: dst.to_string(),
        group_id: G.to_string(),
        fact: format!("{src} knows {dst} {}", "f".repeat(500)),
        fact_embedding: vec![1.0, 0.0, 0.0, 0.0],
        created_at: ts(secs),
        attributes: "{}".to_string(),
        relation_type: Some("KNOWS".to_string()),
        ..Default::default()
    }
}

fn episode(uuid: &str, group: &str, content_len: usize, secs: i64) -> EpisodicRow {
    EpisodicRow {
        uuid: uuid.to_string(),
        name: format!("ep-{uuid}"),
        group_id: group.to_string(),
        created_at: ts(secs),
        source: "text".to_string(),
        source_description: "d".to_string(),
        content: "c".repeat(content_len),
        content_embedding: vec![0.1; DIM],
        valid_at: ts(secs),
        attributes: "{}".to_string(),
        ..Default::default()
    }
}

/// A hub with `SPOKES` heavy neighbors (about 12 KiB of edges alone) and one episode too big to
/// fit the ceiling on its own, in its own group.
fn graph(conn: &Conn) {
    conn.insert_entity(&entity("hub", G, 0)).unwrap();
    for i in 0..SPOKES {
        let s = format!("sp{i:02}");
        conn.insert_entity(&entity(&s, G, 1 + i as i64)).unwrap();
        conn.insert_relates_to_edge(&edge(&format!("ed{i:02}"), "hub", &s, 1 + i as i64))
            .unwrap();
        conn.insert_episodic(&episode(&format!("ep{i:02}"), G, 400, i as i64))
            .unwrap();
    }
    conn.insert_episodic(&episode("epbig", BIG_G, CEILING * 2, 0))
        .unwrap();
    // A walk keeps only a few edges per hop, so it gets its own group of about 2 KiB facts: three of
    // them are over the ceiling together, and each fits on its own.
    conn.insert_entity(&entity("wh", WALK_G, 0)).unwrap();
    for i in 0..3 {
        let s = format!("ws{i}");
        conn.insert_entity(&entity(&s, WALK_G, 1)).unwrap();
        let mut e = edge(&format!("wed{i}"), "wh", &s, 1 + i as i64);
        e.group_id = WALK_G.to_string();
        e.fact = format!("wh knows {s} {}", "f".repeat(1800));
        conn.insert_relates_to_edge(&e).unwrap();
    }
}

fn assert_within(resp: &Value, what: &str) {
    let line = serde_json::to_string(resp).unwrap();
    assert!(
        line.len() <= CEILING,
        "{what}: reply is {} bytes, ceiling {CEILING}",
        line.len()
    );
}

fn is_too_large(resp: &Value) -> bool {
    resp["error"]["code"] == -32007 && resp["error"]["data"]["reason"] == "response_too_large"
}

/// Every pageable read: `(method, params)`. Each must come back cut, with a cursor.
fn pageable() -> Vec<(&'static str, Value)> {
    vec![
        (
            "knowledge_list_relationships",
            json!({"group_ids": [G], "num_results": 1000}),
        ),
        ("knowledge_get_edges_by_group", json!({"group_ids": [G]})),
        ("knowledge_get_nodes_by_group", json!({"group_ids": [G]})),
        (
            "knowledge_get_entity_neighbors",
            json!({"entity_uuid": "hub", "group_ids": [G], "num_results": 1000}),
        ),
        (
            "knowledge_walk",
            json!({"start": "name-wh", "group_ids": [WALK_G],
                   "hops": [{"phrase": "knows", "direction": "any"}]}),
        ),
        (
            "knowledge_find_relationships",
            json!({"query": "knows", "group_ids": [G], "num_results": 1000}),
        ),
        (
            "knowledge_find_entities",
            json!({"query": "name", "group_ids": [G], "num_results": 1000}),
        ),
        (
            "knowledge_get_episodes",
            json!({"group_ids": [G], "last_n": 1000}),
        ),
        (
            "knowledge_list_entities",
            json!({"group_ids": [G], "num_results": 1000}),
        ),
    ]
}

/// Read-only methods that are not pageable: they either answer within the ceiling or fail with
/// `response_too_large`. Params are valid-enough to reach the handler.
fn unpageable() -> Vec<(&'static str, Value)> {
    let uuids: Vec<String> = (0..SPOKES).map(|i| format!("ed{i:02}")).collect();
    vec![
        ("health_check", json!({})),
        ("knowledge_status", json!({})),
        ("knowledge_capabilities", json!({})),
        (
            "knowledge_resolve_entity",
            json!({"name": "name-hub", "group_id": G}),
        ),
        ("knowledge_lint", json!({"group_id": G})),
        // Composite read (#1041): cuts its own lists at item boundaries instead of failing, but
        // returns no single `next_cursor`, so it is not "pageable" in this test's sense.
        (
            "knowledge_entity_context",
            json!({"entity_uuid": "hub", "group_ids": [G]}),
        ),
        ("knowledge_get_edges_by_uuids", json!({"uuids": uuids})),
        (
            "knowledge_get_correction_changes",
            json!({"episode_uuid": "ep00"}),
        ),
        ("knowledge_get_affected_work", json!({"edge_uuid": "ed00"})),
        ("knowledge_rebuild_status", json!({"job_id": "none"})),
        // Pages itself with a cursor and cuts at the ceiling (issue #1039); no job exists here.
        ("knowledge_job_status", json!({"job_id": "none"})),
        (
            "knowledge_search_passages",
            json!({"query": "c", "group_ids": [G]}),
        ),
        ("knowledge_get_ontology", json!({})),
        (
            "knowledge_get_entities_by_source",
            json!({"group_ids": [G]}),
        ),
        ("knowledge_validate_corrections", json!({})),
        (
            "knowledge_preview_chunks",
            json!({"content": "word ".repeat(CEILING)}),
        ),
    ]
}

#[tokio::test]
async fn every_read_method_is_enumerated_and_holds_the_ceiling() {
    install();
    let s: Svc = common::svc(true);
    let db = s.state.db.load_full().expect("db open");
    graph(&db.connect().unwrap());

    // Every ReadOnly method must be assigned to exactly one bucket.
    let pg = pageable();
    let up = unpageable();
    let assigned: std::collections::BTreeSet<&str> =
        pg.iter().chain(up.iter()).map(|(m, _)| *m).collect();
    assert_eq!(
        assigned.len(),
        pg.len() + up.len(),
        "a method is listed twice"
    );
    let read_only: std::collections::BTreeSet<&str> = CLASSIFICATION
        .iter()
        .filter(|(_, c)| matches!(c, WriteClass::ReadOnly))
        .map(|(m, _)| *m)
        .collect();
    assert_eq!(
        assigned, read_only,
        "every read-only method must be assigned to `pageable` or `unpageable` in this test"
    );

    // Pageable reads: cut at an item boundary, with a cursor to continue.
    for (method, params) in pg {
        let resp = common::call(&s, method, params).await;
        assert_within(&resp, method);
        let r = &resp["result"];
        assert!(
            r.is_object(),
            "{method}: expected a truncated result, got {resp}"
        );
        assert_eq!(
            r["truncated"],
            json!(true),
            "{method}: not truncated: {resp}"
        );
        assert!(
            r["next_cursor"].is_string(),
            "{method}: truncated without a next_cursor: {resp}"
        );
    }

    // Every other read: within the ceiling, or a distinct `response_too_large`.
    for (method, params) in up {
        let resp = common::call(&s, method, params).await;
        assert_within(&resp, method);
        if resp.get("error").is_some() {
            assert!(
                is_too_large(&resp) || resp["error"]["code"] != -32007,
                "{method}: {resp}"
            );
        }
    }
}

#[tokio::test]
async fn an_unpageable_over_ceiling_read_fails_response_too_large() {
    install();
    let s = common::svc(true);
    let db = s.state.db.load_full().expect("db open");
    graph(&db.connect().unwrap());
    // 24 heavy edges fetched by uuid: not pageable, well over the ceiling.
    let uuids: Vec<String> = (0..SPOKES).map(|i| format!("ed{i:02}")).collect();
    let resp = common::call(&s, "knowledge_get_edges_by_uuids", json!({"uuids": uuids})).await;
    assert_within(&resp, "get_edges_by_uuids");
    assert!(is_too_large(&resp), "{resp}");
    let data = &resp["error"]["data"];
    assert_eq!(data["limit_bytes"], CEILING);
    assert_eq!(data["setting"], "LCG_RESPONSE_MAX_BYTES");
    assert_eq!(resp["id"], 1, "the error keeps the request id");
}

#[tokio::test]
async fn a_single_item_over_the_ceiling_fails_instead_of_an_empty_page() {
    install();
    let s = common::svc(true);
    let db = s.state.db.load_full().expect("db open");
    graph(&db.connect().unwrap());
    let resp = common::call(
        &s,
        "knowledge_get_episodes",
        json!({"group_ids": [BIG_G], "last_n": 10}),
    )
    .await;
    assert_within(&resp, "get_episodes");
    assert!(is_too_large(&resp), "{resp}");
}

#[tokio::test]
async fn a_cut_page_continues_exactly_where_it_stopped() {
    install();
    let s = common::svc(true);
    let db = s.state.db.load_full().expect("db open");
    graph(&db.connect().unwrap());
    let mut seen: Vec<String> = Vec::new();
    let mut cursor = json!("");
    let mut pages = 0;
    loop {
        let resp = common::call(
            &s,
            "knowledge_list_relationships",
            json!({"group_ids": [G], "cursor": cursor, "num_results": 1000, "fields": ["uuid", "fact"]}),
        )
        .await;
        assert_within(&resp, "list_relationships");
        let r = &resp["result"];
        for e in r["edges"].as_array().expect("edges") {
            seen.push(e["uuid"].as_str().unwrap().to_string());
        }
        pages += 1;
        assert!(pages < 100, "walk did not terminate");
        match r["next_cursor"].as_str() {
            Some(c) => cursor = json!(c),
            None => break,
        }
    }
    assert!(pages > 1, "the ceiling should force more than one page");
    let mut sorted = seen.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), SPOKES, "every edge exactly once: {seen:?}");
    assert_eq!(seen.len(), SPOKES, "no duplicates across pages");
}

#[tokio::test]
async fn capabilities_report_the_installed_ceiling() {
    install();
    let s = common::svc(false);
    let resp = common::call(&s, "knowledge_capabilities", json!({})).await;
    assert_eq!(
        resp["result"]["limits"]["response_max_bytes"], CEILING,
        "{resp}"
    );
}
