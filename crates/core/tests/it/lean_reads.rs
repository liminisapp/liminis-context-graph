//! Issue #1033 (ADR-1033): lean edge and entity reads — endpoint mentions opt-in, capped entity
//! mentions with a count, `fields` projection, and the `entity_uuid` filter on
//! `knowledge_get_episodes`.

use crate::common::{self, Svc};
use lcg_core::{Conn, EntityRow, EpisodicRow, MentionsEdge, RelatesToEdge};
use serde_json::{json, Value};

const G: &str = "lean";
const DIM: usize = 4;

/// `created_at` for the `i`-th episode: strictly increasing, one second apart.
fn ts(i: usize) -> String {
    let base = chrono::NaiveDate::from_ymd_opt(2026, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap();
    (base + chrono::Duration::seconds(i as i64))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

fn episode(uuid: &str, i: usize) -> EpisodicRow {
    EpisodicRow {
        uuid: uuid.to_string(),
        name: format!("ep-{uuid}"),
        group_id: G.to_string(),
        created_at: ts(i),
        source: "text".to_string(),
        source_description: format!("desc-{uuid}"),
        content: format!("content {uuid}"),
        content_embedding: vec![0.1; DIM],
        valid_at: ts(i),
        attributes: "{}".to_string(),
        ..Default::default()
    }
}

fn entity(uuid: &str, name: &str) -> EntityRow {
    EntityRow {
        uuid: uuid.to_string(),
        name: name.to_string(),
        group_id: G.to_string(),
        labels: vec!["Entity".to_string()],
        created_at: ts(0),
        name_embedding: vec![0.1; DIM],
        summary: format!("{name} summary"),
        attributes: "{}".to_string(),
        ..Default::default()
    }
}

fn mentions(conn: &Conn, entity_uuid: &str, ep_uuid: &str) {
    conn.insert_mentions_edge(&MentionsEdge {
        episodic_uuid: ep_uuid.to_string(),
        entity_uuid: entity_uuid.to_string(),
        group_id: G.to_string(),
    })
    .unwrap();
}

/// Entity `uuid` mentioned by `n` fresh episodes `<uuid>-ep-<i>` (episode `i` is newer than
/// episode `i-1`).
fn entity_with_mentions(conn: &Conn, uuid: &str, n: usize) {
    conn.insert_entity(&entity(uuid, uuid)).unwrap();
    for i in 0..n {
        let ep = format!("{uuid}-ep-{i:05}");
        conn.insert_episodic(&episode(&ep, i)).unwrap();
        mentions(conn, uuid, &ep);
    }
}

fn edge(uuid: &str, src: &str, dst: &str, episodes: Vec<String>) -> RelatesToEdge {
    RelatesToEdge {
        uuid: uuid.to_string(),
        name: format!("{src} -> {dst}"),
        source_node_uuid: src.to_string(),
        target_node_uuid: dst.to_string(),
        group_id: G.to_string(),
        fact: format!("{src} relates to {dst}"),
        fact_embedding: vec![1.0, 0.0, 0.0, 0.0],
        created_at: ts(0),
        attributes: "{}".to_string(),
        episodes,
        ..Default::default()
    }
}

fn conn_of(s: &Svc) -> (std::sync::Arc<lcg_core::Db>, ()) {
    (s.state.db.load_full().expect("db open"), ())
}

async fn ok(s: &Svc, method: &str, params: Value) -> Value {
    let v = common::call(s, method, params).await;
    assert!(v.get("error").is_none(), "{method} errored: {v}");
    v["result"].clone()
}

async fn err(s: &Svc, method: &str, params: Value) -> String {
    let v = common::call(s, method, params).await;
    v["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("{method} should have errored: {v}"))
        .to_string()
}

// ── Task 2: capped, newest-first mention query ───────────────────────────────────────────────

#[test]
fn capped_mentions_boundaries_order_and_zero() {
    let s = common::svc(true);
    let (db, _) = conn_of(&s);
    let conn = db.connect().unwrap();
    entity_with_mentions(&conn, "e4", 4);
    entity_with_mentions(&conn, "e5", 5);
    entity_with_mentions(&conn, "e6", 6);
    conn.insert_entity(&entity("e0", "e0")).unwrap();

    let all = ["e0", "e4", "e5", "e6"];
    let m = conn.entity_mentions_capped(&all, None, 5).unwrap();
    assert!(
        !m.contains_key("e0"),
        "an entity without mentions is absent"
    );
    assert_eq!(m["e4"].total, 4);
    assert_eq!(m["e4"].episode_uuids.len(), 4);
    assert_eq!(m["e5"].total, 5);
    assert_eq!(m["e5"].episode_uuids.len(), 5);
    assert_eq!(m["e6"].total, 6);
    assert_eq!(m["e6"].episode_uuids.len(), 5, "cut to the limit");
    // Newest first, index-aligned.
    assert_eq!(m["e6"].episode_uuids[0], "e6-ep-00005");
    assert_eq!(m["e6"].episode_uuids[4], "e6-ep-00001");
    assert_eq!(m["e6"].source_descriptions[0], "desc-e6-ep-00005");
    assert_eq!(m["e4"].episode_uuids[0], "e4-ep-00003");

    let z = conn.entity_mentions_capped(&all, None, 0).unwrap();
    assert_eq!(z["e6"].total, 6);
    assert!(z["e6"].episode_uuids.is_empty());

    // Group scope: a different group sees no mentions.
    let other = conn
        .entity_mentions_capped(&all, Some(&["nope"]), 5)
        .unwrap();
    assert!(other.is_empty());
    let same = conn.entity_mentions_capped(&all, Some(&[G]), 5).unwrap();
    assert_eq!(same["e6"].total, 6);
}

#[test]
fn capped_mentions_count_distinct_over_duplicate_mentions() {
    let s = common::svc(true);
    let (db, _) = conn_of(&s);
    let conn = db.connect().unwrap();
    entity_with_mentions(&conn, "dup", 3);
    // A second MENTIONS relationship to an already-mentioning episode.
    mentions(&conn, "dup", "dup-ep-00001");
    let m = conn.entity_mentions_capped(&["dup"], None, 2).unwrap();
    assert_eq!(
        m["dup"].total, 3,
        "duplicate relationships are not double counted"
    );
    assert_eq!(m["dup"].episode_uuids, vec!["dup-ep-00002", "dup-ep-00001"]);
    let m = conn.entity_mentions_capped(&["dup"], None, 10).unwrap();
    assert_eq!(m["dup"].episode_uuids.len(), 3);
}
