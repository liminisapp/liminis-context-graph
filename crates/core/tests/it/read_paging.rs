//! Issue #1034 (ADR-1034): cursor paging and the reply-size guard on the edge / entity reads.

use crate::common::{self, Svc};
use lcg_core::db::{EdgeAfter, EdgeOrder, RelFilter};
use lcg_core::{Conn, EntityRow, RelatesToEdge};
use serde_json::{json, Value};

const G: &str = "pg";
const DIM: usize = 4;

fn ts(secs: i64) -> String {
    let base = chrono::NaiveDate::from_ymd_opt(2026, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap();
    (base + chrono::Duration::seconds(secs))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

fn entity(uuid: &str, kind: Option<&str>, secs: i64) -> EntityRow {
    EntityRow {
        uuid: uuid.to_string(),
        name: format!("name-{uuid}"),
        group_id: G.to_string(),
        labels: vec!["Entity".to_string()],
        kind: kind.unwrap_or("Entity").to_string(),
        created_at: ts(secs),
        name_embedding: vec![0.1; DIM],
        summary: format!("{uuid} summary"),
        attributes: "{}".to_string(),
        ..Default::default()
    }
}

fn edge(uuid: &str, src: &str, dst: &str, rtype: &str, secs: i64) -> RelatesToEdge {
    RelatesToEdge {
        uuid: uuid.to_string(),
        name: rtype.to_string(),
        source_node_uuid: src.to_string(),
        target_node_uuid: dst.to_string(),
        group_id: G.to_string(),
        fact: format!("{src} {rtype} {dst}"),
        fact_embedding: vec![1.0, 0.0, 0.0, 0.0],
        created_at: ts(secs),
        attributes: "{}".to_string(),
        relation_type: Some(rtype.to_string()),
        ..Default::default()
    }
}

fn conn_of(s: &Svc) -> std::sync::Arc<lcg_core::Db> {
    s.state.db.load_full().expect("db open")
}

/// `n` entities `e00..` and `n` edges `ed00..` in a ring; edge `i` is created at second `i / 2`
/// (so pairs share a timestamp and the uuid tiebreak is exercised).
fn ring(conn: &Conn, n: usize) {
    for i in 0..n {
        conn.insert_entity(&entity(&format!("e{i:02}"), None, 0))
            .unwrap();
    }
    for i in 0..n {
        let rtype = if i % 2 == 0 { "KNOWS" } else { "OWNS" };
        conn.insert_relates_to_edge(&edge(
            &format!("ed{i:02}"),
            &format!("e{i:02}"),
            &format!("e{:02}", (i + 1) % n),
            rtype,
            (i / 2) as i64,
        ))
        .unwrap();
    }
}

fn walk_edges(conn: &Conn, filter: &RelFilter<'_>, page: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut after: Option<EdgeAfter> = None;
    loop {
        let rows = conn
            .list_relationships_page(filter, EdgeOrder::CreatedAsc, after.as_ref(), page + 1)
            .unwrap();
        let more = rows.len() > page;
        let take = rows.len().min(page);
        for (e, _) in &rows[..take] {
            out.push(e.uuid.clone());
        }
        if !more {
            break;
        }
        let (last, us) = &rows[take - 1];
        after = Some(EdgeAfter::Created(*us, last.uuid.clone()));
    }
    out
}

#[test]
fn keyset_walk_visits_every_edge_once_in_created_then_uuid_order() {
    let s = common::svc(true);
    let db = conn_of(&s);
    let conn = db.connect().unwrap();
    ring(&conn, 11);
    let expect: Vec<String> = (0..11).map(|i| format!("ed{i:02}")).collect();
    for page in [1, 2, 3, 5, 11, 50] {
        assert_eq!(
            walk_edges(&conn, &RelFilter::default(), page),
            expect,
            "page size {page}"
        );
    }
}

#[test]
fn null_created_at_sorts_last_and_is_visited_exactly_once() {
    let s = common::svc(true);
    let db = conn_of(&s);
    let conn = db.connect().unwrap();
    ring(&conn, 6);
    // Two rows with NULL created_at, one of which sorts before the other by uuid.
    for u in ["ed01", "ed04"] {
        conn.run_cypher(&format!(
            "MATCH (rn:RelatesToNode_ {{uuid: '{u}'}}) SET rn.created_at = NULL"
        ))
        .unwrap();
    }
    let expect = ["ed00", "ed02", "ed03", "ed05", "ed01", "ed04"];
    for page in [1, 2, 3, 6] {
        assert_eq!(
            walk_edges(&conn, &RelFilter::default(), page),
            expect,
            "page size {page}"
        );
    }
}

#[test]
fn legacy_uuid_desc_order_and_keyset() {
    let s = common::svc(true);
    let db = conn_of(&s);
    let conn = db.connect().unwrap();
    ring(&conn, 5);
    let all = conn
        .list_relationships_page(&RelFilter::default(), EdgeOrder::UuidDesc, None, 10)
        .unwrap();
    let ids: Vec<&str> = all.iter().map(|(e, _)| e.uuid.as_str()).collect();
    assert_eq!(ids, ["ed04", "ed03", "ed02", "ed01", "ed00"]);
    let legacy = conn.list_relationships(None, 10).unwrap();
    assert_eq!(
        legacy.iter().map(|e| e.uuid.as_str()).collect::<Vec<_>>(),
        ids
    );
    let rest = conn
        .list_relationships_page(
            &RelFilter::default(),
            EdgeOrder::UuidDesc,
            Some(&EdgeAfter::UuidDesc("ed03".into())),
            10,
        )
        .unwrap();
    assert_eq!(rest.len(), 3);
    // A position of the wrong kind is an invalid cursor, not a silently different walk.
    assert!(conn
        .list_relationships_page(
            &RelFilter::default(),
            EdgeOrder::UuidDesc,
            Some(&EdgeAfter::Created(None, "x".into())),
            10
        )
        .is_err());
}

#[test]
fn filters_alone_and_combined() {
    let s = common::svc(true);
    let db = conn_of(&s);
    let conn = db.connect().unwrap();
    conn.insert_entity(&entity("p1", Some("Person"), 0))
        .unwrap();
    conn.insert_entity(&entity("p2", Some("Person"), 0))
        .unwrap();
    conn.insert_entity(&entity("o1", Some("Org"), 0)).unwrap();
    conn.insert_entity(&entity("x1", None, 0)).unwrap(); // default kind
    let mut e1 = edge("a1", "p1", "o1", "WORKS_AT", 1);
    e1.valid_at = Some("2026-01-01 00:00:00".into());
    e1.invalid_at = Some("2026-03-01 00:00:00".into());
    let e2 = edge("a2", "p2", "o1", "WORKS_AT", 2);
    let e3 = edge("a3", "p1", "p2", "KNOWS", 3);
    let e4 = edge("a4", "x1", "p1", "KNOWS", 4);
    for e in [&e1, &e2, &e3, &e4] {
        conn.insert_relates_to_edge(e).unwrap();
    }
    let ids = |f: RelFilter<'_>| walk_edges(&conn, &f, 2);

    let works = vec!["WORKS_AT".to_string()];
    assert_eq!(
        ids(RelFilter {
            relation_types: Some(&works),
            ..Default::default()
        }),
        ["a1", "a2"]
    );
    assert_eq!(
        ids(RelFilter {
            source_uuid: Some("p1"),
            ..Default::default()
        }),
        ["a1", "a3"]
    );
    assert_eq!(
        ids(RelFilter {
            target_uuid: Some("p1"),
            ..Default::default()
        }),
        ["a4"]
    );
    assert_eq!(
        ids(RelFilter {
            endpoint_uuid: Some("p1"),
            ..Default::default()
        }),
        ["a1", "a3", "a4"]
    );
    // Conjunction.
    assert_eq!(
        ids(RelFilter {
            endpoint_uuid: Some("p1"),
            target_uuid: Some("p2"),
            ..Default::default()
        }),
        ["a3"]
    );
    assert_eq!(
        ids(RelFilter {
            source_kind: Some("Person"),
            target_kind: Some("Org"),
            ..Default::default()
        }),
        ["a1", "a2"]
    );
    // `Entity` (the default kind) also matches entities whose kind column is NULL.
    assert_eq!(
        ids(RelFilter {
            source_kind: Some("Entity"),
            ..Default::default()
        }),
        ["a4"]
    );
    // Valid at a point in time: a1 is valid in February but not in April; a2.. have no bounds.
    let feb = ids(RelFilter {
        valid_at: Some("2026-02-01T00:00:00Z"),
        ..Default::default()
    });
    assert_eq!(feb, ["a1", "a2", "a3", "a4"]);
    let apr = ids(RelFilter {
        valid_at: Some("2026-04-01T00:00:00Z"),
        ..Default::default()
    });
    assert_eq!(apr, ["a2", "a3", "a4"]);
    // Invalidated at or before.
    assert_eq!(
        ids(RelFilter {
            invalid_at: Some("2026-04-01T00:00:00Z"),
            ..Default::default()
        }),
        ["a1"]
    );
    assert!(ids(RelFilter {
        invalid_at: Some("2026-02-01T00:00:00Z"),
        ..Default::default()
    })
    .is_empty());
    // Group scope.
    assert!(ids(RelFilter {
        group_ids: Some(&["other"]),
        ..Default::default()
    })
    .is_empty());
}

#[test]
fn entity_page_orders_by_created_then_uuid_with_null_last() {
    let s = common::svc(true);
    let db = conn_of(&s);
    let conn = db.connect().unwrap();
    for (u, secs) in [("n3", 2), ("n1", 1), ("n2", 1), ("n4", 0), ("n5", 5)] {
        conn.insert_entity(&entity(u, None, secs)).unwrap();
    }
    conn.run_cypher("MATCH (e:Entity {uuid: 'n4'}) SET e.created_at = NULL")
        .unwrap();
    let mut out: Vec<String> = Vec::new();
    let mut after: Option<(Option<i64>, String)> = None;
    loop {
        let rows = conn
            .get_entities_by_group_page(Some(&[G]), after.as_ref(), 3)
            .unwrap();
        let more = rows.len() > 2;
        let take = rows.len().min(2);
        out.extend(rows[..take].iter().map(|(e, _)| e.uuid.clone()));
        if !more {
            break;
        }
        let (last, us) = &rows[take - 1];
        after = Some((*us, last.uuid.clone()));
    }
    assert_eq!(out, ["n1", "n2", "n3", "n5", "n4"]);
}

// ── handler-level helpers ────────────────────────────────────────────────────────────────────

async fn ok(s: &Svc, method: &str, params: Value) -> Value {
    let v = common::call(s, method, params).await;
    assert!(v.get("error").is_none(), "{method} errored: {v}");
    v["result"].clone()
}

/// The JSON-RPC error object of a call that must fail.
async fn err(s: &Svc, method: &str, params: Value) -> Value {
    let v = common::call(s, method, params).await;
    assert!(
        v.get("error").is_some(),
        "{method} should have errored: {v}"
    );
    v["error"].clone()
}

fn uuids_of(page: &Value, key: &str) -> Vec<String> {
    page[key]
        .as_array()
        .unwrap_or_else(|| panic!("no {key} in {page}"))
        .iter()
        .map(|e| e["uuid"].as_str().unwrap().to_string())
        .collect()
}

/// Follows `next_cursor` from `""` until `null`, returning every item's uuid in order and the
/// page count. `base` carries the filters; `fields` must keep `uuid`.
async fn walk(s: &Svc, method: &str, key: &str, base: Value, page: usize) -> (Vec<String>, usize) {
    let mut out = Vec::new();
    let mut cursor = json!("");
    let mut pages = 0;
    loop {
        let mut params = base.clone();
        params["cursor"] = cursor.clone();
        params["num_results"] = json!(page);
        let r = ok(s, method, params).await;
        assert!(r["count"].as_u64().unwrap() as usize <= page, "{r}");
        out.extend(uuids_of(&r, key));
        pages += 1;
        assert!(pages < 10_000, "walk does not terminate");
        match &r["next_cursor"] {
            Value::Null => break,
            Value::String(c) => cursor = json!(c),
            other => panic!("bad next_cursor {other}"),
        }
    }
    (out, pages)
}

// ── knowledge_list_relationships ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn list_relationships_walk_yields_relationship_count_edges_once_while_others_read() {
    let s = common::svc(true);
    let db = conn_of(&s);
    {
        let conn = db.connect().unwrap();
        ring(&conn, 40);
    }
    let status = ok(&s, "knowledge_status", json!({})).await;
    let total = status["relationship_count"].as_u64().unwrap() as usize;
    assert_eq!(total, 40);

    // Other connections read while the walk runs.
    let readers = async {
        for _ in 0..5 {
            ok(
                &s,
                "knowledge_get_edges_by_group",
                json!({"group_ids": [G]}),
            )
            .await;
            ok(
                &s,
                "knowledge_list_relationships",
                json!({"num_results": 7}),
            )
            .await;
        }
    };
    let walker = walk(
        &s,
        "knowledge_list_relationships",
        "edges",
        json!({"fields": ["uuid", "fact"]}),
        7,
    );
    let ((ids, pages), _) = tokio::join!(walker, readers);
    assert_eq!(ids.len(), total, "exactly relationship_count edges");
    let mut sorted = ids.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), total, "no duplicates");
    assert_eq!(pages, 6, "40 edges in pages of 7");
    // created_at then uuid: pairs share a timestamp, so this is plain uuid order here.
    let expect: Vec<String> = (0..40).map(|i| format!("ed{i:02}")).collect();
    assert_eq!(ids, expect);

    // `fields` changes neither membership nor order.
    let (full, _) = walk(&s, "knowledge_list_relationships", "edges", json!({}), 7).await;
    assert_eq!(full, ids);
    // A page projected to `fields` carries only those keys.
    let r = ok(
        &s,
        "knowledge_list_relationships",
        json!({"cursor": "", "num_results": 2, "fields": ["uuid", "fact"]}),
    )
    .await;
    let keys: Vec<&str> = r["edges"][0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, ["uuid", "fact"]);
}

#[tokio::test]
async fn list_relationships_filters_compose_with_paging_and_fields() {
    let s = common::svc(true);
    let db = conn_of(&s);
    {
        let conn = db.connect().unwrap();
        conn.insert_entity(&entity("p1", Some("Person"), 0))
            .unwrap();
        conn.insert_entity(&entity("p2", Some("Person"), 0))
            .unwrap();
        conn.insert_entity(&entity("o1", Some("Org"), 0)).unwrap();
        for i in 0..6 {
            conn.insert_relates_to_edge(&edge(
                &format!("w{i}"),
                if i % 2 == 0 { "p1" } else { "p2" },
                "o1",
                "WORKS_AT",
                i,
            ))
            .unwrap();
        }
        conn.insert_relates_to_edge(&edge("k1", "p1", "p2", "KNOWS", 10))
            .unwrap();
    }
    let l = "knowledge_list_relationships";
    let f = json!(["uuid"]);
    let run = |extra: Value| {
        let s = &s;
        let f = f.clone();
        async move {
            let mut base = json!({"fields": f});
            for (k, v) in extra.as_object().unwrap() {
                base[k] = v.clone();
            }
            walk(s, l, "edges", base, 2).await.0
        }
    };
    assert_eq!(run(json!({"relation_types": ["KNOWS"]})).await, ["k1"]);
    assert_eq!(
        run(json!({"relation_types": ["WORKS_AT"], "source_uuid": "p1"})).await,
        ["w0", "w2", "w4"]
    );
    assert_eq!(
        run(json!({"endpoint_uuid": "p2"})).await,
        ["w1", "w3", "w5", "k1"]
    );
    assert_eq!(run(json!({"target_kind": "Person"})).await, ["k1"]);
    assert_eq!(
        run(json!({"source_kind": "Person", "target_kind": "Org", "target_uuid": "o1"}))
            .await
            .len(),
        6
    );
    assert!(run(json!({"relation_types": ["NOPE"]})).await.is_empty());
    // An empty page is `next_cursor: null`, not an error.
    let r = ok(&s, l, json!({"cursor": "", "relation_types": ["NOPE"]})).await;
    assert_eq!(r["count"], 0);
    assert!(r["next_cursor"].is_null());
    // Timestamps.
    let r = ok(
        &s,
        l,
        json!({"valid_at": "2026-02-01T00:00:00Z", "fields": ["uuid"]}),
    )
    .await;
    assert_eq!(
        r["count"], 7,
        "edges without bounds are valid at any instant"
    );
}

#[tokio::test]
async fn list_relationships_unpaged_keeps_legacy_order_and_shape() {
    let s = common::svc(true);
    let db = conn_of(&s);
    {
        let conn = db.connect().unwrap();
        ring(&conn, 6);
    }
    let r = ok(
        &s,
        "knowledge_list_relationships",
        json!({"num_results": 4}),
    )
    .await;
    assert_eq!(uuids_of(&r, "edges"), ["ed05", "ed04", "ed03", "ed02"]);
    let keys: Vec<&str> = r.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        ["edges", "count"],
        "no next_cursor / truncated when unpaged"
    );
}

#[tokio::test]
async fn list_relationships_rejects_bad_params_as_invalid_params() {
    let s = common::svc(true);
    for bad in [
        json!({"num_results": 0}),
        json!({"num_results": -3}),
        json!({"num_results": "x"}),
        json!({"relation_types": []}),
        json!({"relation_types": [1]}),
        json!({"source_uuid": 5}),
        json!({"endpoint_uuid": ""}),
        json!({"valid_at": "yesterday"}),
        json!({"invalid_at": 12}),
        json!({"source_kind": 3}),
        json!({"cursor": 7}),
    ] {
        let e = err(&s, "knowledge_list_relationships", bad.clone()).await;
        assert_eq!(e["code"], -32602, "{bad}: {e}");
        assert_eq!(e["data"]["reason"], "invalid_params", "{bad}: {e}");
    }
}

// ── cursor rejection matrix ──────────────────────────────────────────────────────────────────

/// Each paged read with a cursor-minting request and a request whose membership-affecting params
/// differ (so its cursor must be refused).
fn cursor_cases() -> Vec<(&'static str, Value, Value)> {
    vec![
        (
            "knowledge_list_relationships",
            json!({"relation_types": ["KNOWS"], "num_results": 1}),
            json!({"relation_types": ["OWNS"], "num_results": 1}),
        ),
        (
            "knowledge_get_edges_by_group",
            json!({"group_ids": [G], "num_results": 1}),
            json!({"group_ids": ["other"], "num_results": 1}),
        ),
        (
            "knowledge_get_nodes_by_group",
            json!({"group_ids": [G], "num_results": 1}),
            json!({"group_ids": ["other"], "num_results": 1}),
        ),
        (
            "knowledge_get_entity_neighbors",
            json!({"entity_uuid": "hub", "num_results": 1}),
            json!({"entity_uuid": "nb-001", "num_results": 1}),
        ),
        (
            "knowledge_walk",
            json!({"start": "name-hub", "group_ids": [G], "num_results": 1,
                   "hops": [{"phrase": "links", "direction": "any"}]}),
            json!({"start": "name-hub", "group_ids": [G], "num_results": 1,
                   "hops": [{"phrase": "owns", "direction": "any"}]}),
        ),
        (
            "knowledge_find_relationships",
            json!({"query": "LINKS", "num_results": 1}),
            json!({"query": "OWNS", "num_results": 1}),
        ),
        (
            "knowledge_find_entities",
            json!({"query": "widget", "num_results": 1}),
            json!({"query": "gadget", "num_results": 1}),
        ),
    ]
}

#[tokio::test]
async fn cursor_matrix_garbage_cross_method_changed_params_and_fields_only_change() {
    let s = common::svc(true);
    let db = conn_of(&s);
    {
        let conn = db.connect().unwrap();
        ring(&conn, 6);
        hub(&conn, 6);
        for i in 0..6 {
            widget(&conn, i);
        }
    }
    let mut minted: Vec<(&str, String)> = Vec::new();
    for (method, mint, changed) in cursor_cases() {
        let mut m = mint.clone();
        m["cursor"] = json!("");
        let page = ok(&s, method, m).await;
        let cursor = page["next_cursor"]
            .as_str()
            .unwrap_or_else(|| panic!("{method}: expected a next page, got {page}"))
            .to_string();
        minted.push((method, cursor.clone()));

        // garbage / non-hex / truncated
        for bad in ["zz", "not a cursor", &cursor[..cursor.len() - 2]] {
            let mut p = mint.clone();
            p["cursor"] = json!(bad);
            let e = err(&s, method, p).await;
            assert_eq!(e["code"], -32602, "{method} {bad}: {e}");
            assert_eq!(e["data"]["reason"], "invalid_cursor", "{method}: {e}");
        }
        // same read, different membership params
        let mut p = changed.clone();
        p["cursor"] = json!(cursor);
        let e = err(&s, method, p).await;
        assert_eq!(e["code"], -32602, "{method} changed params: {e}");
        assert_eq!(e["data"]["reason"], "invalid_cursor");
        // `fields` and the page size do not belong to the shape
        let mut p = mint.clone();
        p["cursor"] = json!(cursor);
        p["fields"] = json!(["uuid"]);
        p["num_results"] = json!(3);
        ok(&s, method, p).await;
    }
    // a cursor minted by another paged read
    for (method, mint, _) in cursor_cases() {
        for (other, cursor) in &minted {
            if *other == method {
                continue;
            }
            let mut p = mint.clone();
            p["cursor"] = json!(cursor);
            let e = err(&s, method, p).await;
            assert_eq!(e["code"], -32602, "{method} given {other}'s cursor: {e}");
            assert_eq!(e["data"]["reason"], "invalid_cursor", "{method}: {e}");
        }
    }
    assert_eq!(minted.len(), 7, "all seven paged reads are in the matrix");
}

// ── group reads ──────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn group_reads_page_every_item_once_in_created_order() {
    let s = common::svc(true);
    let db = conn_of(&s);
    {
        let conn = db.connect().unwrap();
        ring(&conn, 9);
    }
    let (edges, _) = walk(
        &s,
        "knowledge_get_edges_by_group",
        "edges",
        json!({"group_ids": [G]}),
        4,
    )
    .await;
    assert_eq!(
        edges,
        (0..9).map(|i| format!("ed{i:02}")).collect::<Vec<_>>()
    );
    let (nodes, pages) = walk(
        &s,
        "knowledge_get_nodes_by_group",
        "nodes",
        json!({"group_ids": [G], "fields": ["uuid", "name"]}),
        4,
    )
    .await;
    assert_eq!(nodes.len(), 9);
    assert_eq!(pages, 3);
    let mut d = nodes.clone();
    d.sort();
    d.dedup();
    assert_eq!(d.len(), 9);
    // Unpaged: the whole group, in the defined order, no cursor keys.
    let all = ok(
        &s,
        "knowledge_get_edges_by_group",
        json!({"group_ids": [G]}),
    )
    .await;
    assert_eq!(uuids_of(&all, "edges"), edges);
    assert!(all.get("next_cursor").is_none());
    // An empty group list matches no group; it is a page of nothing, not a fall-through to all.
    let none = ok(
        &s,
        "knowledge_get_edges_by_group",
        json!({"group_ids": [], "cursor": ""}),
    )
    .await;
    assert_eq!(none["count"], 0);
    assert!(none["next_cursor"].is_null());
}

// ── knowledge_get_entity_neighbors ───────────────────────────────────────────────────────────

/// A hub with `n` neighbours; edge `i` points hub -> nb-i for even `i` and nb-i -> hub for odd
/// `i`, so both directions are exercised. Pairs of edges share a timestamp.
fn hub(conn: &Conn, n: usize) {
    conn.insert_entity(&entity("hub", None, 0)).unwrap();
    for i in 0..n {
        let nb = format!("nb-{i:03}");
        conn.insert_entity(&entity(&nb, None, 0)).unwrap();
        let (src, dst) = if i % 2 == 0 {
            ("hub", nb.as_str())
        } else {
            (nb.as_str(), "hub")
        };
        conn.insert_relates_to_edge(&edge(
            &format!("h{i:03}"),
            src,
            dst,
            "LINKS",
            (i / 2) as i64,
        ))
        .unwrap();
    }
}

#[tokio::test]
async fn hub_neighbors_page_in_fixed_size_with_each_edge_once() {
    let s = common::svc(true);
    let db = conn_of(&s);
    hub(&db.connect().unwrap(), 23);
    let m = "knowledge_get_entity_neighbors";
    let mut edges = Vec::new();
    let mut nodes = std::collections::BTreeSet::new();
    let mut cursor = json!("");
    let mut sizes = Vec::new();
    loop {
        let r = ok(
            &s,
            m,
            json!({"entity_uuid": "hub", "cursor": cursor, "num_results": 5}),
        )
        .await;
        sizes.push(r["edge_count"].as_u64().unwrap());
        assert_eq!(r["center_uuid"], "hub");
        let page_edges = uuids_of(&r, "edges");
        // The nodes of a page are exactly the other endpoints of its edges.
        let node_ids: std::collections::BTreeSet<String> =
            uuids_of(&r, "nodes").into_iter().collect();
        assert_eq!(node_ids.len(), page_edges.len(), "{r}");
        nodes.extend(node_ids);
        edges.extend(page_edges);
        match &r["next_cursor"] {
            Value::Null => break,
            c => cursor = c.clone(),
        }
    }
    assert_eq!(sizes, [5, 5, 5, 5, 3], "fixed page size, remainder last");
    assert_eq!(
        edges,
        (0..23).map(|i| format!("h{i:03}")).collect::<Vec<_>>()
    );
    assert_eq!(nodes.len(), 23);
}

#[tokio::test]
async fn neighbors_unpaged_is_unchanged_and_bad_cursors_are_refused() {
    let s = common::svc(true);
    let db = conn_of(&s);
    hub(&db.connect().unwrap(), 6);
    let m = "knowledge_get_entity_neighbors";
    let r = ok(&s, m, json!({"entity_uuid": "hub", "num_results": 4})).await;
    // out (even, uuid desc) then in (odd, uuid desc), truncated to 4.
    assert_eq!(uuids_of(&r, "edges"), ["h004", "h002", "h000", "h005"]);
    let keys: Vec<&str> = r.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "center_uuid",
            "nodes",
            "edges",
            "count",
            "node_count",
            "edge_count"
        ]
    );
    // `fields` alone does not page.
    let r = ok(&s, m, json!({"entity_uuid": "hub", "fields": ["uuid"]})).await;
    assert!(r.get("next_cursor").is_none());

    for bad in [
        json!({"num_results": 0}),
        json!({"num_results": "a"}),
        json!({"cursor": "zz"}),
    ] {
        let mut p = json!({"entity_uuid": "hub"});
        for (k, v) in bad.as_object().unwrap() {
            p[k] = v.clone();
        }
        let e = err(&s, m, p).await;
        assert_eq!(e["code"], -32602, "{e}");
    }
    // A cursor for another centre is refused.
    let page = ok(
        &s,
        m,
        json!({"entity_uuid": "hub", "cursor": "", "num_results": 2}),
    )
    .await;
    let c = page["next_cursor"].as_str().unwrap();
    let e = err(&s, m, json!({"entity_uuid": "nb-000", "cursor": c})).await;
    assert_eq!(e["data"]["reason"], "invalid_cursor");
}

/// A legacy (unpaged) neighbors read cut by the ceiling must mint a continuation whatever
/// `fields` projects: with `fields: ["fact"]` the edge values carry no `uuid`, and the cursor must
/// still resume where the cut was made (the walk loses no edge).
#[tokio::test]
async fn cut_unpaged_neighbors_continue_when_fields_omit_uuid() {
    let s = common::svc(true);
    let db = conn_of(&s);
    let conn = db.connect().unwrap();
    conn.insert_entity(&entity("hub", None, 0)).unwrap();
    let n = 40;
    for i in 0..n {
        let nb = format!("nb-{i:03}");
        conn.insert_entity(&entity(&nb, None, 0)).unwrap();
        let mut e = edge(&format!("h{i:03}"), "hub", &nb, "LINKS", i as i64);
        e.fact = format!("fact-{i:03} {}", "x".repeat(300));
        conn.insert_relates_to_edge(&e).unwrap();
    }
    let m = "knowledge_get_entity_neighbors";
    let mut facts = Vec::new();
    let mut cursor: Option<String> = None;
    let mut cuts = 0;
    loop {
        let mut p = json!({
            "entity_uuid": "hub", "num_results": 100,
            "fields": ["fact"], "node_fields": ["uuid"],
        });
        if let Some(c) = &cursor {
            p["cursor"] = json!(c);
        }
        // 16 MiB / 4096 = the 4 KiB floor, so a page of ~340-byte edges must be cut.
        let r = lcg_core::response_limits::with_ceiling_divisor(4096, ok(&s, m, p)).await;
        for e in r["edges"].as_array().unwrap() {
            assert!(
                e.get("uuid").is_none(),
                "fields must project uuid away: {e}"
            );
            facts.push(e["fact"].as_str().unwrap()[..8].to_string());
        }
        if r["truncated"] == json!(true) {
            cuts += 1;
        }
        match r["next_cursor"].as_str() {
            Some(c) => cursor = Some(c.to_string()),
            None => {
                assert!(r.get("next_cursor").is_none_or(|v| v.is_null()));
                break;
            }
        }
    }
    assert!(cuts >= 1, "the ceiling should have cut the read");
    facts.sort();
    let expect: Vec<String> = (0..n).map(|i| format!("fact-{i:03}")).collect();
    assert_eq!(
        facts, expect,
        "every edge exactly once across the cut pages"
    );
}

/// A cut unpaged `knowledge_list_relationships` call continues only through the rows its own
/// `num_results` selected: following `next_cursor` to `null` yields exactly `num_results` edges in
/// total, in the legacy order, equal to the uncut result, even though the graph holds many more.
#[tokio::test]
async fn cut_unpaged_list_relationships_continuation_is_bounded_by_num_results() {
    let s = common::svc(true);
    let db = conn_of(&s);
    let conn = db.connect().unwrap();
    conn.insert_entity(&entity("a", None, 0)).unwrap();
    conn.insert_entity(&entity("b", None, 0)).unwrap();
    let total = 60;
    for i in 0..total {
        let mut e = edge(&format!("r{i:03}"), "a", "b", "LINKS", i as i64);
        e.fact = format!("fact-{i:03} {}", "x".repeat(300));
        conn.insert_relates_to_edge(&e).unwrap();
    }
    let m = "knowledge_list_relationships";
    let wanted = 25;

    // The uncut result for the same `num_results`.
    let uncut = ok(&s, m, json!({"num_results": wanted})).await;
    let expect = uuids_of(&uncut, "edges");
    assert_eq!(expect.len(), wanted);
    assert!(uncut.get("next_cursor").is_none() && uncut.get("truncated").is_none());

    // Follow-ups repeat `num_results`, or omit it: the bound lives in the cursor either way.
    for follow_num in [Some(wanted), None, Some(3)] {
        let mut got: Vec<String> = Vec::new();
        let mut cursor: Option<String> = None;
        let mut cuts = 0;
        loop {
            let mut p = json!({"num_results": wanted});
            if let Some(c) = &cursor {
                p = json!({"cursor": c});
                if let Some(n) = follow_num {
                    p["num_results"] = json!(n);
                }
            }
            // 16 MiB / 4096 = the 4 KiB floor, so a page of ~700-byte edges must be cut.
            let r = lcg_core::response_limits::with_ceiling_divisor(4096, ok(&s, m, p)).await;
            got.extend(uuids_of(&r, "edges"));
            if r["truncated"] == json!(true) {
                cuts += 1;
            }
            match r["next_cursor"].as_str() {
                Some(c) => cursor = Some(c.to_string()),
                None => break,
            }
        }
        assert!(cuts >= 1, "the ceiling should have cut the read");
        assert_eq!(
            got, expect,
            "continuation (follow-up num_results {follow_num:?}) must yield exactly the \
             original selection, in order"
        );
    }
}

// ── ranked searches ──────────────────────────────────────────────────────────────────────────

fn widget(conn: &Conn, i: usize) {
    let mut e = entity(&format!("w{i:03}"), None, 0);
    e.name = format!("widget {i:03}");
    e.summary = format!("a widget numbered {i}");
    conn.insert_entity(&e).unwrap();
}

#[tokio::test]
async fn ranked_entity_walk_is_one_stable_ranking_under_concurrent_writes() {
    let s = common::svc(true);
    let db = conn_of(&s);
    {
        let conn = db.connect().unwrap();
        for i in 0..23 {
            widget(&conn, i);
        }
    }
    let m = "knowledge_find_entities";
    // The unpaged ranking is the reference order.
    let all = ok(&s, m, json!({"query": "widget", "num_results": 100})).await;
    let reference = uuids_of(&all, "nodes");
    assert_eq!(reference.len(), 23);
    assert!(all.get("next_cursor").is_none(), "unpaged: no cursor keys");

    let mut seen: Vec<String> = Vec::new();
    let mut cursor = json!("");
    let mut pages = 0;
    loop {
        let r = ok(
            &s,
            m,
            json!({"query": "widget", "cursor": cursor, "num_results": 5}),
        )
        .await;
        assert!(r["count"].as_u64().unwrap() <= 5);
        // Evidence rides along on every page.
        for n in r["nodes"].as_array().unwrap() {
            assert!(n["search"]["rrf_score"].is_number(), "{n}");
        }
        seen.extend(uuids_of(&r, "nodes"));
        pages += 1;
        // Writes between pages: a new hit enters the index, an old one is deleted.
        if pages == 1 {
            let conn = db.connect().unwrap();
            widget(&conn, 100);
            widget(&conn, 101);
            conn.run_cypher("MATCH (e:Entity {uuid: 'w022'}) DETACH DELETE e")
                .unwrap();
        }
        match &r["next_cursor"] {
            Value::Null => break,
            c => cursor = c.clone(),
        }
    }
    let expected: Vec<String> = reference
        .iter()
        .filter(|u| u.as_str() != "w022")
        .cloned()
        .collect();
    let mut seen_unique = seen.clone();
    seen_unique.sort();
    seen_unique.dedup();
    assert_eq!(seen_unique.len(), seen.len(), "no duplicate across pages");
    assert!(
        !seen.iter().any(|u| u == "w100" || u == "w101"),
        "a hit that appeared mid-walk is not part of this ranking"
    );
    // Everything the walk returned appears in the original ranking's order.
    let positions: Vec<usize> = seen
        .iter()
        .map(|u| reference.iter().position(|r| r == u).unwrap())
        .collect();
    assert!(positions.windows(2).all(|w| w[0] < w[1]), "{seen:?}");
    // The deleted hit may only be missing if it fell on a later page.
    assert!(seen.len() >= expected.len() && seen.len() <= reference.len());
    for u in &expected {
        assert!(seen.contains(u), "{u} missing from the walk");
    }

    // A cursor is bound to the query.
    let page = ok(
        &s,
        m,
        json!({"query": "widget", "cursor": "", "num_results": 2}),
    )
    .await;
    let c = page["next_cursor"].as_str().unwrap();
    let e = err(&s, m, json!({"query": "gadget", "cursor": c})).await;
    assert_eq!(e["code"], -32602);
    assert_eq!(e["data"]["reason"], "invalid_cursor");
    let e = err(&s, m, json!({"query": "widget", "cursor": "zz"})).await;
    assert_eq!(e["code"], -32602);
    // The other ranked read refuses this cursor.
    let e = err(
        &s,
        "knowledge_find_relationships",
        json!({"query": "widget", "cursor": c}),
    )
    .await;
    assert_eq!(e["code"], -32602);
}

#[tokio::test]
async fn ranked_edge_walk_covers_every_hit_once() {
    let s = common::svc(true);
    let db = conn_of(&s);
    {
        let conn = db.connect().unwrap();
        for i in 0..8 {
            conn.insert_entity(&entity(&format!("x{i}"), None, 0))
                .unwrap();
        }
        for i in 0..7 {
            let mut e = edge(
                &format!("r{i}"),
                &format!("x{i}"),
                &format!("x{}", i + 1),
                "LINKS",
                i,
            );
            e.fact = format!("gizmo links node {i}");
            conn.insert_relates_to_edge(&e).unwrap();
        }
    }
    let m = "knowledge_find_relationships";
    let reference = uuids_of(
        &ok(&s, m, json!({"query": "gizmo", "num_results": 50})).await,
        "edges",
    );
    assert_eq!(reference.len(), 7);
    let (ids, pages) = walk(
        &s,
        m,
        "edges",
        json!({"query": "gizmo", "fields": ["uuid", "search"]}),
        3,
    )
    .await;
    assert_eq!(ids, reference, "same ranking, page after page");
    assert_eq!(pages, 3);
    // Evidence survives onto later pages.
    let page = ok(
        &s,
        m,
        json!({"query": "gizmo", "cursor": "", "num_results": 3}),
    )
    .await;
    let c = page["next_cursor"].as_str().unwrap().to_string();
    let next = ok(
        &s,
        m,
        json!({"query": "gizmo", "cursor": c, "num_results": 3}),
    )
    .await;
    assert!(next["edges"][0]["search"]["rrf_score"].is_number());
    assert!(next["edges"][0]["search"]["text_match"].is_boolean());
}
