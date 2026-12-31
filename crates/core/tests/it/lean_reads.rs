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

// ── fixtures for the handler-level tests ─────────────────────────────────────────────────────

/// The five methods that return `GraphEdge` / `RelationshipEdge`, with their params. `walk` is
/// the documented exemption (its edges never carry endpoint mentions).
const EDGE_READS: &[&str] = &[
    "knowledge_find_relationships",
    "knowledge_get_edges_by_group",
    "knowledge_get_edges_by_uuids",
    "knowledge_get_entity_neighbors",
    "knowledge_list_relationships",
];

/// Entities of the neighbourhood fixture: `hub` (many mentions) with `n` neighbours, edge `i`
/// joining `hub` to `nb-i`. Neighbour 0 has 25 mentions; the others have 1 each.
fn neighbourhood(conn: &Conn, hub_mentions: usize, n: usize) {
    entity_with_mentions(conn, "hub", hub_mentions);
    for i in 0..n {
        let nb = format!("nb-{i:03}");
        entity_with_mentions(conn, &nb, if i == 0 { 25 } else { 1 });
        conn.insert_relates_to_edge(&edge(
            &format!("edge-{i:03}"),
            "hub",
            &nb,
            vec![format!("{nb}-ep-00000")],
        ))
        .unwrap();
    }
}

// ── AC1 / AC2: lean by default, old shape with the include ───────────────────────────────────

#[tokio::test]
async fn hub_neighbourhood_is_lean_by_default_and_full_with_include() {
    const HUB: usize = 10_000;
    const EDGES: usize = 150;
    let s = common::svc(true);
    let db = s.state.db.load_full().unwrap();
    neighbourhood(&db.connect().unwrap(), HUB, EDGES);

    let params = json!({"entity_uuid": "hub", "num_results": EDGES, "group_ids": [G]});
    let t0 = std::time::Instant::now();
    let lean = ok(&s, "knowledge_get_entity_neighbors", params.clone()).await;
    let lean_elapsed = t0.elapsed();
    assert_eq!(lean["edge_count"], EDGES);
    assert_eq!(lean["node_count"], EDGES);
    for e in lean["edges"].as_array().unwrap() {
        assert!(e.get("episode_uuids").is_none(), "{e}");
        assert!(e.get("source_descriptions").is_none(), "{e}");
        // The edge's own provenance stays in the default shape.
        assert_eq!(e["episodes"].as_array().unwrap().len(), 1, "{e}");
        assert_eq!(
            e["episode_source_descriptions"].as_array().unwrap().len(),
            1
        );
    }
    // Reply size is proportional to edges + nodes: a few kilobytes per edge, never the hub's list.
    let bytes = serde_json::to_vec(&lean).unwrap().len();
    assert!(
        bytes < EDGES * 3 * 1024,
        "default reply is {bytes} bytes for {EDGES} edges (budget {} bytes)",
        EDGES * 3 * 1024
    );

    // Node caps inside the neighbours: nb-000 has 25 mentions, the rest 1.
    let nodes = lean["nodes"].as_array().unwrap();
    let n0 = nodes.iter().find(|n| n["uuid"] == "nb-000").unwrap();
    assert_eq!(n0["mention_count"], 25);
    assert_eq!(n0["mentions_truncated"], true);
    assert_eq!(n0["episode_uuids"].as_array().unwrap().len(), 20);
    assert_eq!(n0["episode_uuids"][0], "nb-000-ep-00024", "newest first");
    let n1 = nodes.iter().find(|n| n["uuid"] == "nb-001").unwrap();
    assert_eq!(n1["mention_count"], 1);
    assert!(n1.get("mentions_truncated").is_none());

    // The include restores the endpoint lists exactly as before: the de-duplicated union of
    // both endpoints' mentions (hub: 10,000, neighbour: 1 or 25), uncapped.
    let mut with = params.clone();
    with["include"] = json!(["endpoint_mentions"]);
    let t0 = std::time::Instant::now();
    let mut reply = ok(&s, "knowledge_get_entity_neighbors", with.clone()).await;
    let full_elapsed = t0.elapsed();
    eprintln!("neighbours, 10k-mention hub x 150 edges: default {lean_elapsed:?}, include {full_elapsed:?}");
    // Keeping reads fast: the lean default must not be slower than the opt-in full read, with a
    // loose margin for noise.
    assert!(
        lean_elapsed <= full_elapsed + std::time::Duration::from_secs(2),
        "default {lean_elapsed:?} vs include {full_elapsed:?}"
    );
    // The uncapped reply is tens of MB, over the default 16 MiB reply ceiling (issue #1034): it is
    // cut at an edge boundary and continued with `next_cursor`, losing nothing.
    let mut full_edges: Vec<Value> = reply["edges"].as_array().unwrap().clone();
    let mut full_bytes = serde_json::to_vec(&reply).unwrap().len();
    let mut cuts = 0;
    while let Some(c) = reply["next_cursor"].as_str().map(str::to_string) {
        assert_eq!(reply["truncated"], true, "only a cut reply continues");
        cuts += 1;
        with["cursor"] = json!(c);
        reply = ok(&s, "knowledge_get_entity_neighbors", with.clone()).await;
        full_bytes += serde_json::to_vec(&reply).unwrap().len();
        full_edges.extend(reply["edges"].as_array().unwrap().iter().cloned());
    }
    assert!(
        cuts >= 1,
        "the include reply should exceed the default ceiling"
    );
    assert_eq!(full_edges.len(), EDGES);
    for e in &full_edges {
        let uuids = e["episode_uuids"].as_array().unwrap();
        let descs = e["source_descriptions"].as_array().unwrap();
        assert_eq!(uuids.len(), descs.len());
        let nb = e["target_node_uuid"].as_str().unwrap();
        let expected = HUB + if nb == "nb-000" { 25 } else { 1 };
        assert_eq!(uuids.len(), expected, "{nb}");
    }
    assert!(full_bytes > 100 * bytes, "{full_bytes} vs {bytes}");

    // Entity caps on the hub itself (list_entities), then paging through every mention.
    let r = ok(
        &s,
        "knowledge_list_entities",
        json!({"group_ids": [G], "name_prefix": "hub"}),
    )
    .await;
    let hub = &r["nodes"][0];
    assert_eq!(hub["mention_count"], HUB);
    assert_eq!(hub["mentions_truncated"], true);
    assert_eq!(hub["episode_uuids"].as_array().unwrap().len(), 20);
    assert_eq!(hub["source_descriptions"][0], "desc-hub-ep-09999");

    let r = ok(
        &s,
        "knowledge_list_entities",
        json!({"group_ids": [G], "name_prefix": "hub", "mentions_limit": 100}),
    )
    .await;
    let hub = &r["nodes"][0];
    assert_eq!(hub["episode_uuids"].as_array().unwrap().len(), 100);
    assert_eq!(hub["mention_count"], HUB);
    assert_eq!(hub["mentions_truncated"], true);

    // Page every mention via the entity filter (US3): union is the full set, no duplicates.
    let mut seen = std::collections::HashSet::new();
    let mut order = Vec::new();
    let mut cursor = Value::String(String::new());
    loop {
        let r = ok(
            &s,
            "knowledge_get_episodes",
            json!({"entity_uuid": "hub", "last_n": 1000, "fields": ["uuid"], "cursor": cursor}),
        )
        .await;
        for e in r["episodes"].as_array().unwrap() {
            let u = e["uuid"].as_str().unwrap().to_string();
            assert!(seen.insert(u.clone()), "duplicate {u}");
            order.push(u);
        }
        match r["next_cursor"].as_str() {
            Some(c) => cursor = json!(c),
            None => break,
        }
    }
    assert_eq!(seen.len(), HUB);
    assert_eq!(order[0], "hub-ep-09999");
    assert_eq!(order[HUB - 1], "hub-ep-00000");
}

#[tokio::test]
async fn episode_entity_filter_composes_and_rejects_foreign_cursors() {
    let s = common::svc(true);
    let db = s.state.db.load_full().unwrap();
    let conn = db.connect().unwrap();
    entity_with_mentions(&conn, "a", 5);
    entity_with_mentions(&conn, "b", 5);

    let r = ok(&s, "knowledge_get_episodes", json!({"entity_uuid": "a"})).await;
    assert_eq!(r["count"], 5);
    assert!(r.get("next_cursor").is_none(), "no cursor unless asked");
    let r = ok(
        &s,
        "knowledge_get_episodes",
        json!({"entity_uuid": "ghost", "fields": ["uuid"]}),
    )
    .await;
    assert_eq!(r["count"], 0, "unknown entity: empty page, not an error");

    let page = ok(
        &s,
        "knowledge_get_episodes",
        json!({"entity_uuid": "a", "last_n": 2, "cursor": ""}),
    )
    .await;
    let c = page["next_cursor"].as_str().unwrap().to_string();
    // The cursor is bound to the entity filter.
    let m = err(
        &s,
        "knowledge_get_episodes",
        json!({"entity_uuid": "b", "last_n": 2, "cursor": c}),
    )
    .await;
    assert!(m.contains("cursor"), "{m}");
    let m = err(
        &s,
        "knowledge_get_episodes",
        json!({"last_n": 2, "cursor": c}),
    )
    .await;
    assert!(m.contains("cursor"), "{m}");
    let m = err(&s, "knowledge_get_episodes", json!({"entity_uuid": 5})).await;
    assert!(m.contains("entity_uuid"), "{m}");
    // Composes with `uuids` (AND): `a-ep-00001` is a's, `b-ep-00001` is not.
    let r = ok(
        &s,
        "knowledge_get_episodes",
        json!({"entity_uuid": "a", "uuids": ["a-ep-00001", "b-ep-00001"]}),
    )
    .await;
    assert_eq!(r["count"], 1);
    assert_eq!(r["episodes"][0]["uuid"], "a-ep-00001");
}

#[tokio::test]
async fn every_edge_read_is_lean_by_default_and_honours_include() {
    let s = common::svc(true);
    let db = s.state.db.load_full().unwrap();
    neighbourhood(&db.connect().unwrap(), 30, 3);

    // The enumeration test: the edge-returning methods are derived from the published result
    // schemas (an object with both `source_node_uuid` and `episode_uuids` properties: `GraphEdge` and
    // `RelationshipEdge`), so a new edge read cannot be added
    // without being named here — and so without the opt-in behaviour below.
    fn has_edge_shape(v: &Value) -> bool {
        match v {
            Value::Object(o) => {
                let both = o.get("properties").is_some_and(|p| {
                    p.get("source_node_uuid").is_some() && p.get("episode_uuids").is_some()
                });
                both || o.values().any(has_edge_shape)
            }
            Value::Array(a) => a.iter().any(has_edge_shape),
            _ => false,
        }
    }
    let derived: std::collections::BTreeSet<&str> = lcg_core::contract::methods()
        .into_iter()
        .filter(|m| has_edge_shape(&common::schema(lcg_core::contract::Kind::Result, m)))
        .collect();
    let expected: std::collections::BTreeSet<&str> = EDGE_READS.iter().copied().collect();
    assert_eq!(
        derived, expected,
        "the set of edge-returning methods changed: give the new read `include` + `fields` and \
         list it in EDGE_READS"
    );
    for m in EDGE_READS {
        let spec = lcg_core::methods::find(m).unwrap();
        for k in ["include", "fields"] {
            assert!(spec.params.contains(&k), "{m} must register `{k}`");
        }
    }
    // `walk`: registered for uniformity, but its edges carry no endpoint mentions.
    let spec = lcg_core::methods::find("knowledge_walk").unwrap();
    assert!(spec.params.contains(&"include") && spec.params.contains(&"fields"));

    let base: &[(&str, Value)] = &[
        (
            "knowledge_find_relationships",
            json!({"query": "relates", "group_ids": [G]}),
        ),
        ("knowledge_get_edges_by_group", json!({"group_ids": [G]})),
        (
            "knowledge_get_edges_by_uuids",
            json!({"uuids": ["edge-000", "edge-001"]}),
        ),
        (
            "knowledge_get_entity_neighbors",
            json!({"entity_uuid": "hub", "group_ids": [G]}),
        ),
        ("knowledge_list_relationships", json!({"group_ids": [G]})),
    ];
    assert_eq!(base.len(), EDGE_READS.len());
    for (m, params) in base {
        assert!(EDGE_READS.contains(m));
        // Default: omitted. Provenance and the rest of the shape are kept.
        let r = ok(&s, m, params.clone()).await;
        let edges = r["edges"].as_array().unwrap();
        assert!(!edges.is_empty(), "{m}: {r}");
        for e in edges {
            assert!(e.get("episode_uuids").is_none(), "{m}: {e}");
            assert!(e.get("source_descriptions").is_none(), "{m}: {e}");
            assert!(
                e.get("fact").is_some() && e.get("uuid").is_some(),
                "{m}: {e}"
            );
        }
        // Include: present (populated on the two reads that enrich, `[]` elsewhere).
        let mut p = params.clone();
        p["include"] = json!(["endpoint_mentions"]);
        let r = ok(&s, m, p).await;
        let populated = matches!(
            *m,
            "knowledge_get_entity_neighbors" | "knowledge_list_relationships"
        );
        for e in r["edges"].as_array().unwrap() {
            let eu = e["episode_uuids"]
                .as_array()
                .unwrap_or_else(|| panic!("{m}: {e}"));
            assert!(e["source_descriptions"].is_array(), "{m}: {e}");
            assert_eq!(!eu.is_empty(), populated, "{m}: {e}");
        }
    }
}

// ── AC3: entity cap boundaries ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn entity_mention_cap_boundaries_default_explicit_and_maximum() {
    let s = common::svc(true);
    let db = s.state.db.load_full().unwrap();
    let conn = db.connect().unwrap();
    for (name, n) in [
        ("m19", 19),
        ("m20", 20),
        ("m21", 21),
        ("m0", 0),
        ("m501", 501),
    ] {
        entity_with_mentions(&conn, name, n);
    }
    let node = |r: &Value, name: &str| {
        r["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["uuid"] == name)
            .unwrap()
            .clone()
    };
    let listed = ok(&s, "knowledge_list_entities", json!({"group_ids": [G]})).await;
    for (name, count, len, truncated) in [
        ("m19", 19, 19, false),
        ("m20", 20, 20, false),
        ("m21", 21, 20, true),
        ("m0", 0, 0, false),
        ("m501", 501, 20, true),
    ] {
        let n = node(&listed, name);
        assert_eq!(n["mention_count"], count, "{name}");
        assert_eq!(n["episode_uuids"].as_array().unwrap().len(), len, "{name}");
        assert_eq!(
            n["source_descriptions"].as_array().unwrap().len(),
            len,
            "{name}"
        );
        assert_eq!(
            n.get("mentions_truncated").is_some(),
            truncated,
            "{name}: {n}"
        );
        if truncated {
            assert_eq!(n["mentions_truncated"], true);
        }
    }

    // Explicit limit: N-1, N, N+1 around 19/20/21 with limit 20 are covered above; here 5.
    let r = ok(
        &s,
        "knowledge_list_entities",
        json!({"group_ids": [G], "mentions_limit": 21}),
    )
    .await;
    assert!(
        node(&r, "m21").get("mentions_truncated").is_none(),
        "N == limit"
    );
    assert_eq!(
        node(&r, "m21")["episode_uuids"].as_array().unwrap().len(),
        21
    );
    // Zero: no mentions listed, the count stays, truncated when there is anything to list.
    let r = ok(
        &s,
        "knowledge_list_entities",
        json!({"group_ids": [G], "mentions_limit": 0}),
    )
    .await;
    assert_eq!(node(&r, "m19")["episode_uuids"], json!([]));
    assert_eq!(node(&r, "m19")["mention_count"], 19);
    assert_eq!(node(&r, "m19")["mentions_truncated"], true);
    assert!(node(&r, "m0").get("mentions_truncated").is_none());
    // Maximum: a request above 500 is clamped to 500, and the count still tells the truth.
    let r = ok(
        &s,
        "knowledge_list_entities",
        json!({"group_ids": [G], "mentions_limit": 100000}),
    )
    .await;
    let n = node(&r, "m501");
    assert_eq!(n["episode_uuids"].as_array().unwrap().len(), 500);
    assert_eq!(n["mention_count"], 501);
    assert_eq!(n["mentions_truncated"], true);
    assert_eq!(n["episode_uuids"][0], "m501-ep-00500");
    // Validation.
    for bad in [json!(-1), json!(1.5), json!("3")] {
        let m = err(
            &s,
            "knowledge_list_entities",
            json!({"group_ids": [G], "mentions_limit": bad}),
        )
        .await;
        assert!(m.contains("mentions_limit"), "{m}");
    }
    // The other entity reads share the cap: by_source with no live match returns nothing, so
    // use neighbours' nodes, and the entity read shapes are checked in the neighbourhood test.
    let r = ok(
        &s,
        "knowledge_get_nodes_by_group",
        json!({"group_ids": [G]}),
    )
    .await;
    let n = node(&r, "m21");
    assert_eq!(n["episode_uuids"], json!([]), "never populated here");
    assert!(n.get("mention_count").is_none(), "no misleading count: {n}");
}

// ── AC4: fields ──────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn fields_projection_and_include_composition() {
    let s = common::svc(true);
    let db = s.state.db.load_full().unwrap();
    neighbourhood(&db.connect().unwrap(), 30, 3);

    let keys = |v: &Value| {
        let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
        k.sort();
        k
    };
    let edge_params: &[(&str, Value)] = &[
        (
            "knowledge_find_relationships",
            json!({"query": "relates", "group_ids": [G]}),
        ),
        ("knowledge_get_edges_by_group", json!({"group_ids": [G]})),
        (
            "knowledge_get_edges_by_uuids",
            json!({"uuids": ["edge-000"]}),
        ),
        (
            "knowledge_get_entity_neighbors",
            json!({"entity_uuid": "hub", "group_ids": [G]}),
        ),
        ("knowledge_list_relationships", json!({"group_ids": [G]})),
    ];
    for (m, params) in edge_params {
        let mut p = params.clone();
        p["fields"] = json!(["uuid", "fact"]);
        let r = ok(&s, m, p).await;
        assert!(
            r.get("next_cursor").is_none(),
            "{m}: fields must not imply paging"
        );
        for e in r["edges"].as_array().unwrap() {
            assert_eq!(keys(e), vec!["fact", "uuid"], "{m}: {e}");
        }
        // An endpoint-mention key without the include is an invalid-params error naming it.
        let mut p = params.clone();
        p["fields"] = json!(["uuid", "episode_uuids"]);
        let msg = err(&s, m, p.clone()).await;
        assert!(
            msg.contains("endpoint_mentions") && msg.contains("episode_uuids"),
            "{m}: {msg}"
        );
        // With the include it is returned.
        p["include"] = json!(["endpoint_mentions"]);
        let r = ok(&s, m, p).await;
        for e in r["edges"].as_array().unwrap() {
            assert_eq!(keys(e), vec!["episode_uuids", "uuid"], "{m}: {e}");
        }
        // Unknown field / include value / shape are errors.
        let mut p = params.clone();
        p["fields"] = json!(["nope"]);
        assert!(err(&s, m, p).await.contains("unknown field"), "{m}");
        let mut p = params.clone();
        p["include"] = json!(["bogus"]);
        assert!(err(&s, m, p).await.contains("include"), "{m}");
        let mut p = params.clone();
        p["include"] = json!("endpoint_mentions");
        assert!(err(&s, m, p).await.contains("include"), "{m}");
    }

    // Neighbours: `node_fields` projects the nodes, including the capped mention keys.
    let r = ok(
        &s,
        "knowledge_get_entity_neighbors",
        json!({"entity_uuid": "hub", "group_ids": [G], "fields": ["uuid"],
               "node_fields": ["name", "episode_uuids", "mention_count"]}),
    )
    .await;
    for n in r["nodes"].as_array().unwrap() {
        assert_eq!(
            keys(n),
            vec!["episode_uuids", "mention_count", "name"],
            "{n}"
        );
    }

    // Entity reads.
    let ent_reads: &[(&str, Value)] = &[
        ("knowledge_list_entities", json!({"group_ids": [G]})),
        ("knowledge_get_nodes_by_group", json!({"group_ids": [G]})),
    ];
    for (m, params) in ent_reads {
        let mut p = params.clone();
        p["fields"] = json!(["name", "episode_uuids"]);
        let r = ok(&s, m, p).await;
        for n in r["nodes"].as_array().unwrap() {
            assert_eq!(keys(n), vec!["episode_uuids", "name"], "{m}: {n}");
        }
        let mut p = params.clone();
        p["fields"] = json!(["bogus"]);
        assert!(err(&s, m, p).await.contains("unknown field"), "{m}");
    }
    let r = ok(
        &s,
        "knowledge_resolve_entity",
        json!({"name": "hub", "group_id": G, "fields": ["uuid", "name"]}),
    )
    .await;
    assert_eq!(r["found"], true);
    assert_eq!(keys(&r["node"]), vec!["name", "uuid"]);
    let r = ok(
        &s,
        "knowledge_get_entities_by_source",
        json!({"source": "nothing.md", "group_ids": [G], "fields": ["uuid"]}),
    )
    .await;
    assert_eq!(r["count"], 0);
    assert!(err(
        &s,
        "knowledge_get_entities_by_source",
        json!({"source": "x", "fields": ["bogus"]})
    )
    .await
    .contains("unknown field"));

    // Walk: `fields` projects each edge; `include` is accepted and changes nothing.
    let walk = json!({"start": "hub", "group_ids": [G], "hops": [{"phrase": "relates"}]});
    let plain = ok(&s, "knowledge_walk", walk.clone()).await;
    assert_eq!(plain["found"], true);
    let mut p = walk.clone();
    p["include"] = json!(["endpoint_mentions"]);
    let with_include = ok(&s, "knowledge_walk", p).await;
    assert_eq!(plain, with_include, "include must not change a walk reply");
    let mut p = walk.clone();
    p["fields"] = json!(["uuid", "fact"]);
    let r = ok(&s, "knowledge_walk", p).await;
    let edges = r["hops"][0]["edges"].as_array().unwrap();
    assert!(!edges.is_empty());
    for e in edges {
        assert_eq!(keys(e), vec!["fact", "uuid"], "{e}");
    }
    assert_eq!(
        r["facts_text"], plain["facts_text"],
        "facts_text is built from the full edge"
    );
    let mut p = walk;
    p["fields"] = json!(["episode_uuids"]);
    assert!(err(&s, "knowledge_walk", p).await.contains("unknown field"));
}

// ── find_entities coexistence ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn find_entities_mentions_limit_count_and_fields() {
    let s = common::svc(true);
    let db = s.state.db.load_full().unwrap();
    let conn = db.connect().unwrap();
    entity_with_mentions(&conn, "findme", 7);
    conn.create_vector_indexes().unwrap();

    let q = json!({"query": "findme", "group_ids": [G]});
    // Default: lists stay empty, no count query, shape otherwise unchanged.
    let r = ok(&s, "knowledge_find_entities", q.clone()).await;
    let n = &r["nodes"][0];
    assert_eq!(n["uuid"], "findme");
    assert_eq!(n["episode_uuids"], json!([]));
    assert!(n.get("mention_count").is_none());

    let mut p = q.clone();
    p["include_episodes"] = json!(true);
    let n = ok(&s, "knowledge_find_entities", p.clone()).await["nodes"][0].clone();
    assert_eq!(n["mention_count"], 7);
    assert_eq!(n["episode_uuids"].as_array().unwrap().len(), 7);
    assert!(n.get("mentions_truncated").is_none() && n.get("episodes_truncated").is_none());

    p["mentions_limit"] = json!(3);
    let n = ok(&s, "knowledge_find_entities", p.clone()).await["nodes"][0].clone();
    assert_eq!(n["episode_uuids"].as_array().unwrap().len(), 3);
    assert_eq!(n["mention_count"], 7);
    assert_eq!(n["mentions_truncated"], true);
    assert_eq!(
        n["episodes_truncated"], true,
        "the existing flag keeps working"
    );

    p["fields"] = json!(["uuid", "mention_count"]);
    let n = ok(&s, "knowledge_find_entities", p).await["nodes"][0].clone();
    assert_eq!(n, json!({"uuid": "findme", "mention_count": 7}));
}

// ── get_entities_by_source: cap, count, limit and projection ─────────────────────────────────

/// Entity `uuid` mentioned by `n` episodes that all carry `source_file = source`.
fn entity_with_sourced_mentions(conn: &Conn, uuid: &str, n: usize, source: &str) {
    conn.insert_entity(&entity(uuid, uuid)).unwrap();
    for i in 0..n {
        let ep = format!("{uuid}-ep-{i:05}");
        let mut row = episode(&ep, i);
        row.source_file = Some(source.to_string());
        conn.insert_episodic(&row).unwrap();
        mentions(conn, uuid, &ep);
    }
}

#[tokio::test]
async fn entities_by_source_cap_count_limit_and_fields() {
    let s = common::svc(true);
    let db = s.state.db.load_full().unwrap();
    let conn = db.connect().unwrap();
    entity_with_sourced_mentions(&conn, "bs-big", 25, "notes.md");
    let q = json!({"source": "notes.md", "group_ids": [G]});

    // Default cap of 20, newest first, with the true count and the truncation flag.
    let r = ok(&s, "knowledge_get_entities_by_source", q.clone()).await;
    assert_eq!(r["count"], 1, "{r}");
    let n = &r["nodes"][0];
    assert_eq!(n["uuid"], "bs-big");
    assert_eq!(n["mention_count"], 25);
    assert_eq!(n["mentions_truncated"], true);
    assert_eq!(n["episode_uuids"].as_array().unwrap().len(), 20);
    assert_eq!(n["source_descriptions"].as_array().unwrap().len(), 20);
    assert_eq!(n["episode_uuids"][0], "bs-big-ep-00024");
    assert_eq!(n["source_descriptions"][0], "desc-bs-big-ep-00024");

    // `mentions_limit: 500` returns every mention, untruncated (the eval harness relies on this).
    let mut p = q.clone();
    p["mentions_limit"] = json!(500);
    let n = ok(&s, "knowledge_get_entities_by_source", p).await["nodes"][0].clone();
    assert_eq!(n["episode_uuids"].as_array().unwrap().len(), 25);
    assert_eq!(n["mention_count"], 25);
    assert!(n.get("mentions_truncated").is_none(), "{n}");

    // A limit equal to the count is not truncated; one below it is.
    let mut p = q.clone();
    p["mentions_limit"] = json!(24);
    let n = ok(&s, "knowledge_get_entities_by_source", p).await["nodes"][0].clone();
    assert_eq!(n["episode_uuids"].as_array().unwrap().len(), 24);
    assert_eq!(n["mentions_truncated"], true);

    // Zero: no list, the count stays.
    let mut p = q.clone();
    p["mentions_limit"] = json!(0);
    let n = ok(&s, "knowledge_get_entities_by_source", p).await["nodes"][0].clone();
    assert_eq!(n["episode_uuids"], json!([]));
    assert_eq!(n["mention_count"], 25);
    assert_eq!(n["mentions_truncated"], true);

    // Validation.
    let mut p = q.clone();
    p["mentions_limit"] = json!(-1);
    assert!(err(&s, "knowledge_get_entities_by_source", p)
        .await
        .contains("mentions_limit"));

    // `fields` without a mention key skips the mention query; with one it returns the capped key.
    let mut p = q.clone();
    p["fields"] = json!(["uuid", "name"]);
    let n = ok(&s, "knowledge_get_entities_by_source", p).await["nodes"][0].clone();
    assert_eq!(n, json!({"uuid": "bs-big", "name": "bs-big"}));
    let mut p = q;
    p["fields"] = json!(["uuid", "mention_count", "episode_uuids"]);
    let n = ok(&s, "knowledge_get_entities_by_source", p).await["nodes"][0].clone();
    assert_eq!(n["mention_count"], 25);
    assert_eq!(n["episode_uuids"].as_array().unwrap().len(), 20);
    assert!(n.get("name").is_none());
}
