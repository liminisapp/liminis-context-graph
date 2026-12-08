//! Issue #1041 (ADR-1041): `knowledge_entity_context` — one LLM-free read of an entity's
//! excerpts, facts and neighbours.
//!
//! The test graph is one focus entity (`focus`, "Ada Lovelace") that exceeds every default limit:
//!
//! * 25 live mentioning episodes `ep-000..ep-024` (episode `i` created at second `i`), plus
//!   `ep-sup` (the newest, superseded in March 2026) that also mentions it, and `ep-ghost`, the
//!   newest of all, whose text names "Ada Lovelace" but which has no `MENTIONS` edge;
//! * 30 edges `f00..f29` from the focus to `n00..n24` (`f<i>` and `f<i+25>` share an endpoint
//!   and a name, so each of those ten edges has `corroboration` 2, the rest 1), plus `fz`
//!   (focus → `n04`, a second relation type) and `fx` (focus → `n00`, produced only by the
//!   superseded `ep-sup`, so not believed).
//!
//! Every row's `ingested_at` is fixed in January 2026 so `as_of` can be placed before, between
//! and after the events.

use crate::common::{self, Svc};
use lcg_core::{Conn, EntityRow, EpisodicRow, MentionsEdge, RelatesToEdge};
use serde_json::{json, Value};

const G: &str = "ctx";
const DIM: usize = 4;
/// After every ingest, before the supersession of `ep-sup`.
const FEB: &str = "2026-02-01T00:00:00Z";
/// After everything.
const DEC: &str = "2026-12-01T00:00:00Z";

fn ts(secs: i64) -> String {
    let base = chrono::NaiveDate::from_ymd_opt(2026, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap();
    (base + chrono::Duration::seconds(secs))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

const INGESTED: &str = "2026-01-01 00:00:00";

fn entity(uuid: &str, name: &str, kind: &str) -> EntityRow {
    EntityRow {
        uuid: uuid.to_string(),
        name: name.to_string(),
        group_id: G.to_string(),
        labels: vec![kind.to_string()],
        kind: kind.to_string(),
        created_at: ts(0),
        ingested_at: INGESTED.to_string(),
        name_embedding: vec![0.1; DIM],
        summary: format!("{name} summary"),
        attributes: "{}".to_string(),
        ..Default::default()
    }
}

fn episode(uuid: &str, secs: i64, content: String) -> EpisodicRow {
    EpisodicRow {
        uuid: uuid.to_string(),
        name: format!("name-{uuid}"),
        group_id: G.to_string(),
        created_at: ts(secs),
        source: "text".to_string(),
        source_description: format!("doc.md:{uuid}"),
        source_file: Some("doc.md".to_string()),
        content,
        content_embedding: vec![0.1; DIM],
        valid_at: ts(secs),
        ingested_at: INGESTED.to_string(),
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

fn edge(uuid: &str, dst: &str, name: &str, secs: i64, episodes: &[&str]) -> RelatesToEdge {
    RelatesToEdge {
        uuid: uuid.to_string(),
        name: name.to_string(),
        source_node_uuid: "focus".to_string(),
        target_node_uuid: dst.to_string(),
        group_id: G.to_string(),
        fact: format!("Ada {name} {dst}"),
        fact_embedding: vec![1.0, 0.0, 0.0, 0.0],
        created_at: ts(secs),
        ingested_at: INGESTED.to_string(),
        attributes: "{}".to_string(),
        relation_type: Some(name.to_string()),
        episodes: episodes.iter().map(|e| e.to_string()).collect(),
        ..Default::default()
    }
}

fn conn_of(s: &Svc) -> std::sync::Arc<lcg_core::Db> {
    s.state.db.load_full().expect("db open")
}

/// Long text with the focus's name in the middle, so an excerpt window has to find it.
fn body(tag: &str) -> String {
    format!(
        "{} Ada Lovelace wrote notes on the engine ({tag}). {}",
        "x".repeat(300),
        "y".repeat(300)
    )
}

/// Builds the test graph. `mentions_n` is the number of live mentioning episodes of the focus.
fn graph(conn: &Conn, mentions_n: usize) {
    conn.insert_entity(&entity("focus", "Ada Lovelace", "Entity"))
        .unwrap();
    for i in 0..25 {
        conn.insert_entity(&entity(
            &format!("n{i:02}"),
            &format!("Node {i:02}"),
            "Entity",
        ))
        .unwrap();
    }
    for i in 0..mentions_n {
        let ep = format!("ep-{i:03}");
        conn.insert_episodic(&episode(&ep, i as i64, body(&ep)))
            .unwrap();
        mentions(conn, "focus", &ep);
    }
    // The newest mention, superseded in March.
    conn.insert_episodic(&episode("ep-sup", 100, body("sup")))
        .unwrap();
    mentions(conn, "focus", "ep-sup");
    conn.run_cypher(
        "MATCH (ep:Episodic {uuid: 'ep-sup'}) SET ep.superseded_at = timestamp('2026-03-01 00:00:00')",
    )
    .unwrap();
    // Names the entity in its text, but has no MENTIONS edge: never an excerpt.
    conn.insert_episodic(&episode(
        "ep-ghost",
        200,
        "Ada Lovelace is named here only in passing.".to_string(),
    ))
    .unwrap();

    for i in 0..30usize {
        let name = format!("REL{}", (i % 25) % 3);
        // Two edges of a pair (`f<i>`, `f<i+25>`) get different producing episodes, so their
        // shared class has corroboration 2.
        let idx = (if i < 25 { i } else { i - 24 }) % mentions_n.max(1);
        let prod = format!("ep-{idx:03}");
        conn.insert_relates_to_edge(&edge(
            &format!("f{i:02}"),
            &format!("n{:02}", i % 25),
            &name,
            i as i64,
            &[&prod],
        ))
        .unwrap();
    }
    conn.insert_relates_to_edge(&edge("fz", "n04", "OTHER", 30, &["ep-000"]))
        .unwrap();
    conn.insert_relates_to_edge(&edge("fx", "n00", "REL_X", 50, &["ep-sup"]))
        .unwrap();
}

async fn ok(s: &Svc, method: &str, params: Value) -> Value {
    let v = common::call(s, method, params).await;
    assert!(v.get("error").is_none(), "{method} errored: {v}");
    let result = v["result"].clone();
    // Every real reply of this method validates against its published schema.
    if method == M {
        common::assert_valid(lcg_core::contract::Kind::Result, M, &result);
    }
    result
}

async fn err(s: &Svc, method: &str, params: Value) -> String {
    let v = common::call(s, method, params).await;
    v["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("{method} should have errored: {v}"))
        .to_string()
}

fn uuids(r: &Value, key: &str, field: &str) -> Vec<String> {
    r[key]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v[field].as_str().unwrap().to_string())
        .collect()
}

fn ctx(extra: Value) -> Value {
    let mut p = json!({"entity_uuid": "focus", "group_ids": [G], "as_of": DEC});
    for (k, v) in extra.as_object().unwrap() {
        p[k] = v.clone();
    }
    p
}

const M: &str = "knowledge_entity_context";

// ── AC1: an entity over every default ────────────────────────────────────────────────────────

#[tokio::test]
async fn defaults_return_exactly_the_newest_live_excerpts_and_ranked_facts() {
    let s = common::svc(true);
    graph(&conn_of(&s).connect().unwrap(), 25);
    let r = ok(&s, M, ctx(json!({}))).await;
    assert_eq!(r["found"], json!(true));
    assert_eq!(r["limits"]["max_excerpts"], json!(10));
    assert_eq!(r["limits"]["max_facts"], json!(20));
    assert_eq!(r["limits"]["max_neighbors"], json!(20));

    // Excerpts: the 10 newest *live* mentioning episodes. `ep-sup` (superseded) and `ep-ghost`
    // (no MENTIONS edge) are not among them.
    let ex = uuids(&r, "excerpts", "episode_uuid");
    let want: Vec<String> = (15..25).rev().map(|i| format!("ep-{i:03}")).collect();
    assert_eq!(ex, want);
    assert_eq!(r["counts"]["excerpts"]["total"], json!(25));
    assert_eq!(r["counts"]["excerpts"]["returned"], json!(10));
    assert_eq!(r["counts"]["excerpts"]["truncated"], json!(true));
    let first = &r["excerpts"][0];
    for k in [
        "episode_uuid",
        "source_file",
        "source_description",
        "created_at",
        "valid_at",
        "text",
    ] {
        assert!(!first[k].is_null(), "excerpt key {k}: {first}");
    }
    assert_eq!(first["source_file"], json!("doc.md"));

    // Facts: corroboration 2 first (newest first: f29..f25, f04..f00), then corroboration 1
    // newest first (fz, f24, ...); 20 of the 31 believed edges. `fx` is not believed.
    let facts = uuids(&r, "facts", "uuid");
    let mut want: Vec<String> = [
        "f29", "f28", "f27", "f26", "f25", "f04", "f03", "f02", "f01", "f00",
    ]
    .map(String::from)
    .to_vec();
    want.push("fz".to_string());
    want.extend((16..=24).rev().map(|i| format!("f{i}")));
    assert_eq!(facts, want);
    assert_eq!(r["counts"]["facts"]["total"], json!(31));
    assert_eq!(r["counts"]["facts"]["returned"], json!(20));
    assert_eq!(r["counts"]["facts"]["truncated"], json!(true));
    assert!(r.get("facts_window_exceeded").is_none());
    for f in r["facts"].as_array().unwrap() {
        // Own provenance, belief, support; no endpoint mentions.
        assert_eq!(f["belief"]["believed"], json!(true), "{f}");
        assert!(
            f["episodes"].as_array().is_some_and(|e| !e.is_empty()),
            "{f}"
        );
        assert_eq!(
            f["episode_source_descriptions"].as_array().unwrap().len(),
            f["episodes"].as_array().unwrap().len()
        );
        assert!(f["corroboration"].is_u64());
        assert!(f.get("episode_uuids").is_none() && f.get("source_descriptions").is_none());
    }
    assert_eq!(r["facts"][0]["corroboration"], json!(2));
    assert_eq!(r["facts"][19]["corroboration"], json!(1));

    // Neighbours: distinct, in first-appearance order, with every relation type.
    let ne = uuids(&r, "neighbors", "uuid");
    let mut want: Vec<String> = ["n04", "n03", "n02", "n01", "n00"]
        .map(String::from)
        .to_vec();
    want.extend((16..=24).rev().map(|i| format!("n{i}")));
    assert_eq!(ne, want, "no duplicates; n04 appears once");
    assert_eq!(r["counts"]["neighbors"]["total"], json!(14));
    assert_eq!(r["counts"]["neighbors"]["truncated"], json!(false));
    assert_eq!(
        r["neighbors"][0]["relation_types"],
        json!(["OTHER", "REL1"])
    );
    assert_eq!(r["neighbors"][1]["relation_types"], json!(["REL0"]));
    assert!(r["neighbors"][0]["mention_count"].is_u64());

    // Continuation hints.
    assert_eq!(r["truncated"], json!(true));
    assert_eq!(
        r["next"]["excerpts"]["method"],
        json!("knowledge_get_episodes")
    );
    assert_eq!(
        r["next"]["excerpts"]["params"]["entity_uuid"],
        json!("focus")
    );
    assert!(r["next"]["excerpts"]["params"]["cursor"].is_string());
    assert_eq!(
        r["next"]["facts"]["method"],
        json!("knowledge_list_relationships")
    );
    assert_eq!(
        r["next"]["facts"]["params"]["endpoint_uuid"],
        json!("focus")
    );
    // The facts hint carries the belief view this read ran under (as_of is echoed at the top).
    assert_eq!(r["next"]["facts"]["params"]["believed_only"], json!(true));
    assert_eq!(r["next"]["facts"]["params"]["as_of"], r["as_of"]);
    assert!(r["next"].get("neighbors").is_none());

    // The entity block carries capped mentions; ep-sup still counts (#1033 semantics).
    assert_eq!(r["entity"]["uuid"], json!("focus"));
    assert_eq!(r["entity"]["mention_count"], json!(26));
    assert_eq!(r["entity"]["mentions_truncated"], json!(true));
    assert_eq!(r["entity"]["episode_uuids"].as_array().unwrap().len(), 20);
    assert!(r["entity"].get("name_embedding").is_none());
}

#[tokio::test]
async fn explicit_limits_counts_and_flags() {
    let s = common::svc(true);
    graph(&conn_of(&s).connect().unwrap(), 25);
    // Everything fits: nothing is truncated.
    let r = ok(
        &s,
        M,
        ctx(json!({"max_excerpts": 50, "max_facts": 100, "max_neighbors": 100})),
    )
    .await;
    assert_eq!(r["excerpts"].as_array().unwrap().len(), 25);
    assert_eq!(r["facts"].as_array().unwrap().len(), 31);
    assert_eq!(r["neighbors"].as_array().unwrap().len(), 25);
    assert_eq!(r["truncated"], json!(false));
    assert!(r["next"].as_object().unwrap().is_empty());
    // Over-limit values clamp; the effective values are echoed.
    let r = ok(&s, M, ctx(json!({"max_excerpts": 5000, "max_facts": 5000}))).await;
    assert_eq!(r["limits"]["max_excerpts"], json!(50));
    assert_eq!(r["limits"]["max_facts"], json!(100));
    // Zero is a valid size: an empty list with the true total and the flag set.
    let r = ok(
        &s,
        M,
        ctx(json!({"max_excerpts": 0, "max_facts": 0, "max_neighbors": 0})),
    )
    .await;
    assert!(r["excerpts"].as_array().unwrap().is_empty());
    assert!(r["facts"].as_array().unwrap().is_empty());
    assert!(r["neighbors"].as_array().unwrap().is_empty());
    assert_eq!(r["counts"]["excerpts"]["total"], json!(25));
    assert_eq!(r["counts"]["excerpts"]["truncated"], json!(true));
    assert_eq!(r["counts"]["facts"]["truncated"], json!(true));
    // Fewer neighbours than the facts reach.
    let r = ok(&s, M, ctx(json!({"max_neighbors": 5}))).await;
    assert_eq!(r["neighbors"].as_array().unwrap().len(), 5);
    assert_eq!(r["counts"]["neighbors"]["total"], json!(14));
    assert_eq!(r["counts"]["neighbors"]["truncated"], json!(true));
    assert_eq!(
        r["next"]["neighbors"]["method"],
        json!("knowledge_get_entity_neighbors")
    );
    // Invalid values are invalid params, not clamped.
    for bad in [
        json!({"max_facts": -1}),
        json!({"excerpt_chars": 0}),
        json!({"max_excerpts": "3"}),
    ] {
        err(&s, M, ctx(bad)).await;
    }
}

#[tokio::test]
async fn an_entity_with_nothing_attached_is_an_empty_success() {
    let s = common::svc(true);
    let db = conn_of(&s);
    let conn = db.connect().unwrap();
    conn.insert_entity(&entity("lonely", "Lonely", "Entity"))
        .unwrap();
    let r = ok(&s, M, json!({"entity_uuid": "lonely", "group_ids": [G]})).await;
    assert_eq!(r["found"], json!(true));
    for list in ["excerpts", "facts", "neighbors"] {
        assert!(r[list].as_array().unwrap().is_empty());
        assert_eq!(r["counts"][list]["total"], json!(0));
        assert_eq!(r["counts"][list]["truncated"], json!(false));
    }
    assert_eq!(r["truncated"], json!(false));
}

// ── AC2: name resolution ─────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn name_resolves_as_resolve_entity_and_unknowns_are_found_false() {
    let s = common::svc(true);
    let db = conn_of(&s);
    let conn = db.connect().unwrap();
    graph(&conn, 25);
    conn.insert_entity(&entity("twin-p", "Twin", "Person"))
        .unwrap();
    conn.insert_entity(&entity("twin-o", "Twin", "Organization"))
        .unwrap();

    let by_uuid = ok(&s, M, ctx(json!({}))).await;
    let by_name = ok(
        &s,
        M,
        json!({"name": "ada lovelace", "group_ids": [G], "as_of": DEC}),
    )
    .await;
    assert_eq!(by_name, by_uuid, "case-insensitive name = the uuid call");
    // And it is the entity knowledge_resolve_entity returns.
    let resolved = ok(
        &s,
        "knowledge_resolve_entity",
        json!({"name": "ada lovelace", "group_id": G}),
    )
    .await;
    assert_eq!(resolved["node"]["uuid"], by_name["entity"]["uuid"]);

    // Kind handling is resolve_entity's: ambiguous across kinds without one, exact with one.
    let e = err(&s, M, json!({"name": "Twin", "group_ids": [G]})).await;
    let e2 = err(
        &s,
        "knowledge_resolve_entity",
        json!({"name": "Twin", "group_id": G}),
    )
    .await;
    assert_eq!(e, e2);
    let r = ok(
        &s,
        M,
        json!({"name": "Twin", "kind": "Person", "group_ids": [G]}),
    )
    .await;
    assert_eq!(r["entity"]["uuid"], json!("twin-p"));

    // Unknown name / uuid / out-of-scope group / empty scope: found:false, not an error.
    for p in [
        json!({"name": "No Such Thing", "group_ids": [G]}),
        json!({"entity_uuid": "nope", "group_ids": [G]}),
        json!({"entity_uuid": "focus", "group_ids": ["other"]}),
        json!({"entity_uuid": "focus", "group_ids": []}),
        json!({"name": "Ada Lovelace"}), // default group, where it does not live
    ] {
        let r = ok(&s, M, p.clone()).await;
        assert_eq!(r["found"], json!(false), "{p}");
        assert!(r["excerpts"].as_array().unwrap().is_empty());
    }
    // uuid wins over name when both are given.
    let r = ok(
        &s,
        M,
        json!({"entity_uuid": "twin-o", "name": "Ada Lovelace", "group_ids": [G]}),
    )
    .await;
    assert_eq!(r["entity"]["uuid"], json!("twin-o"));
    // Neither selector.
    err(&s, M, json!({"group_ids": [G]})).await;
}

// ── AC3: liveness, belief and as_of ──────────────────────────────────────────────────────────

#[tokio::test]
async fn superseded_episodes_and_unbelieved_edges_follow_the_belief_params() {
    let s = common::svc(true);
    graph(&conn_of(&s).connect().unwrap(), 25);

    // Now: ep-sup is superseded, fx is not believed (its only producer is ep-sup).
    let r = ok(&s, M, ctx(json!({"max_excerpts": 50, "max_facts": 100}))).await;
    assert!(!uuids(&r, "excerpts", "episode_uuid").contains(&"ep-sup".to_string()));
    assert_eq!(r["counts"]["excerpts"]["total"], json!(25));
    assert!(!uuids(&r, "facts", "uuid").contains(&"fx".to_string()));

    // believed_only:false annotates instead of filtering; the unbelieved edge ranks last.
    let r = ok(
        &s,
        M,
        ctx(json!({"max_facts": 100, "believed_only": false})),
    )
    .await;
    let facts = uuids(&r, "facts", "uuid");
    assert_eq!(facts.len(), 32);
    assert_eq!(facts.last().unwrap(), "fx");
    let fx = r["facts"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(fx["belief"]["believed"], json!(false));
    assert_eq!(fx["belief"]["state"], json!("superseded"));

    // As of February (before the supersession): ep-sup is live and the newest excerpt, and fx is
    // believed — and the facts equal what knowledge_list_relationships believes at that instant.
    let r = ok(
        &s,
        M,
        ctx(json!({"as_of": FEB, "max_excerpts": 3, "max_facts": 100})),
    )
    .await;
    assert_eq!(uuids(&r, "excerpts", "episode_uuid")[0], "ep-sup");
    assert_eq!(r["counts"]["excerpts"]["total"], json!(26));
    let mut ours = uuids(&r, "facts", "uuid");
    let listed = ok(
        &s,
        "knowledge_list_relationships",
        json!({"endpoint_uuid": "focus", "group_ids": [G], "as_of": FEB, "believed_only": true, "num_results": 1000}),
    )
    .await;
    let mut theirs = uuids(&listed, "edges", "uuid");
    ours.sort();
    theirs.sort();
    assert_eq!(ours, theirs);
    assert!(ours.contains(&"fx".to_string()));

    // And now, against the same read: identical membership.
    let r = ok(&s, M, ctx(json!({"max_facts": 100}))).await;
    let mut ours = uuids(&r, "facts", "uuid");
    let listed = ok(
        &s,
        "knowledge_list_relationships",
        json!({"endpoint_uuid": "focus", "group_ids": [G], "as_of": DEC, "believed_only": true, "num_results": 1000}),
    )
    .await;
    let mut theirs = uuids(&listed, "edges", "uuid");
    ours.sort();
    theirs.sort();
    assert_eq!(ours, theirs);

    // Before anything was ingested nothing is live.
    let r = ok(&s, M, ctx(json!({"as_of": "2025-12-31T00:00:00Z"}))).await;
    assert_eq!(r["counts"]["excerpts"]["total"], json!(0));
    assert_eq!(r["counts"]["facts"]["total"], json!(0));
}

// ── Excerpt text and attribution ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn excerpts_window_the_mention_and_attribution_is_never_by_text() {
    let s = common::svc(true);
    let db = conn_of(&s);
    let conn = db.connect().unwrap();
    graph(&conn, 25);
    // A different entity named by a substring of the focus's name, mentioned by nothing.
    conn.insert_entity(&entity("ada", "Ada", "Entity")).unwrap();
    let r = ok(&s, M, ctx(json!({"excerpt_chars": 80, "max_excerpts": 50}))).await;
    let ex = uuids(&r, "excerpts", "episode_uuid");
    assert!(
        !ex.contains(&"ep-ghost".to_string()),
        "text match must not attribute"
    );
    assert_eq!(ex.len(), 25);
    for e in r["excerpts"].as_array().unwrap() {
        let text = e["text"].as_str().unwrap();
        assert!(text.chars().count() <= 80);
        assert!(
            text.contains("Ada Lovelace"),
            "the window is on the mention: {text}"
        );
        assert_eq!(e["anchor"], json!("mention"));
    }
    // The entity "Ada" has no mention edge: it has no excerpts, whatever the text says.
    let r = ok(
        &s,
        M,
        json!({"entity_uuid": "ada", "group_ids": [G], "as_of": DEC}),
    )
    .await;
    assert_eq!(r["counts"]["excerpts"]["total"], json!(0));
    // A name that is absent from an episode falls back to its leading text.
    conn.insert_episodic(&episode("ep-plain", 300, "z".repeat(500)))
        .unwrap();
    conn.insert_entity(&entity("quiet", "Quiet", "Entity"))
        .unwrap();
    mentions(&conn, "quiet", "ep-plain");
    let r = ok(
        &s,
        M,
        json!({"entity_uuid": "quiet", "group_ids": [G], "as_of": DEC, "excerpt_chars": 40}),
    )
    .await;
    assert_eq!(r["excerpts"][0]["anchor"], json!("start"));
    assert_eq!(r["excerpts"][0]["text"], json!("z".repeat(40)));
    // A short episode is returned whole.
    let r = ok(
        &s,
        M,
        ctx(json!({"excerpt_chars": 4000, "max_excerpts": 1})),
    )
    .await;
    assert_eq!(
        r["excerpts"][0]["text"].as_str().unwrap().chars().count(),
        body("ep-024").chars().count()
    );
}

// ── AC4: the size guard ──────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_low_ceiling_cuts_lists_at_item_boundaries_with_flags_and_hints() {
    let s = common::svc(true);
    graph(&conn_of(&s).connect().unwrap(), 25);
    let full = ok(
        &s,
        M,
        ctx(json!({"max_excerpts": 50, "max_facts": 100, "excerpt_chars": 2000})),
    )
    .await;
    let full_len = serde_json::to_string(&full).unwrap().len();
    assert!(
        full_len > 8192,
        "the fixture must exceed the ceiling: {full_len}"
    );

    // 16 MiB / 4096 = 4 KiB, the lowest ceiling a deployment can set.
    let p = ctx(json!({"max_excerpts": 50, "max_facts": 100, "excerpt_chars": 2000}));
    let r = lcg_core::response_limits::with_ceiling_divisor(4096, ok(&s, M, p)).await;
    let len = serde_json::to_string(&r).unwrap().len();
    assert!(len <= 4096, "reply is {len} bytes");
    assert_eq!(r["truncated"], json!(true));
    // Totals are the true totals; every cut list is flagged and carries a hint.
    assert_eq!(r["counts"]["excerpts"]["total"], json!(25));
    assert_eq!(r["counts"]["facts"]["total"], json!(31));
    for (list, key) in [
        ("excerpts", "excerpts"),
        ("facts", "facts"),
        ("neighbors", "neighbors"),
    ] {
        let c = &r["counts"][list];
        let returned = r[key].as_array().unwrap().len();
        assert_eq!(c["returned"], json!(returned));
        assert_eq!(
            c["truncated"],
            json!(returned < c["total"].as_u64().unwrap() as usize)
        );
        assert_eq!(
            r["next"].get(list).is_some(),
            c["truncated"] == json!(true),
            "{list}"
        );
    }
    // Items are whole: each kept excerpt carries its full set of keys.
    for e in r["excerpts"].as_array().unwrap() {
        assert!(e["text"].is_string() && e["episode_uuid"].is_string());
    }

    // At 2 KiB (the lowest configurable ceiling, 4 KiB, halved for a standalone MCP result) the
    // call still succeeds: the bare reply fits, every list is cut.
    let p = ctx(json!({"max_excerpts": 50, "max_facts": 100, "excerpt_chars": 2000}));
    let r = lcg_core::response_limits::with_ceiling_divisor(8192, ok(&s, M, p)).await;
    assert!(serde_json::to_string(&r).unwrap().len() <= 2048);
    assert_eq!(r["found"], json!(true));
    assert_eq!(r["truncated"], json!(true));
}

/// Following the excerpts `next` hint continues exactly where the cut stopped.
#[tokio::test]
async fn the_excerpts_next_hint_continues_without_gap_or_repeat() {
    let s = common::svc(true);
    graph(&conn_of(&s).connect().unwrap(), 25);
    let r = ok(&s, M, ctx(json!({"max_excerpts": 7}))).await;
    let mut got = uuids(&r, "excerpts", "episode_uuid");
    assert_eq!(got.len(), 7);
    let hint = &r["next"]["excerpts"];
    assert_eq!(hint["method"], json!("knowledge_get_episodes"));
    let mut params = hint["params"].clone();
    params["last_n"] = json!(100);
    let rest = ok(&s, "knowledge_get_episodes", params).await;
    // The continuation pages the unfiltered mention set, so superseded episodes show up in it:
    // callers read `superseded_at`, here we drop them to compare with the live list.
    for e in rest["episodes"].as_array().unwrap() {
        if e["superseded_at"].is_null() {
            got.push(e["uuid"].as_str().unwrap().to_string());
        }
    }
    let want: Vec<String> = (0..25).rev().map(|i| format!("ep-{i:03}")).collect();
    assert_eq!(got, want);
}

// ── AC5: the query count is independent of the focus's mention count ─────────────────────────

fn counted(conn: &Conn, params: &Value) -> (u64, Value) {
    let before = lcg_core::db::query_count();
    let r = lcg_core::handlers::entity_context_blocking(conn, params, 16 * 1024 * 1024).unwrap();
    (lcg_core::db::query_count() - before, r)
}

#[test]
fn query_count_is_independent_of_the_focus_mention_count() {
    let small = common::svc(true);
    let large = common::svc(true);
    let db_small = conn_of(&small);
    let db_large = conn_of(&large);
    let (cs, cl) = (db_small.connect().unwrap(), db_large.connect().unwrap());
    graph(&cs, 10);
    graph(&cl, 300);

    for params in [
        ctx(json!({})),
        ctx(json!({"max_excerpts": 50, "max_facts": 100, "max_neighbors": 100})),
        json!({"name": "Ada Lovelace", "group_ids": [G], "as_of": DEC}),
    ] {
        let (n_small, r_small) = counted(&cs, &params);
        let (n_large, r_large) = counted(&cl, &params);
        assert_eq!(n_small, n_large, "queries for 10 vs 300 mentions: {params}");
        assert_eq!(r_small["counts"]["facts"], r_large["counts"]["facts"]);
        assert_eq!(r_large["entity"]["mention_count"], json!(301));
        assert_eq!(r_small["entity"]["mention_count"], json!(11));
        // A fixed, small number: the bound recorded in ADR-1041.
        assert!(n_small <= 20, "{n_small} queries");
        eprintln!("entity_context queries ({params}): {n_small}");
    }
}
