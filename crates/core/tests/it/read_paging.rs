//! Issue #1034 (ADR-1034): cursor paging and the reply-size guard on the edge / entity reads.

use crate::common::{self, Svc};
use lcg_core::db::{EdgeAfter, EdgeOrder, RelFilter};
use lcg_core::{Conn, EntityRow, RelatesToEdge};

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
