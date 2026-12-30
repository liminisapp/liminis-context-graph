//! Issue #937 FR-015/FR-016 (SC-007): the published result schemas of the seven #852 methods
//! state the format of every timestamp field and of `source_description(s)`, and REAL handler
//! output satisfies those formats. Documentation only: nothing here changes a wire format.
//!
//! Two timestamp forms really occur, and which one a field uses is a fact about that field:
//! * zone-less UTC `YYYY-MM-DD HH:MM:SS` for values read back from a lbug `TIMESTAMP` column
//!   (`created_at`, `ingested_at`, `valid_at`, `invalid_at`, `last_index_time`);
//! * RFC 3339 with a `Z` offset for values lcg formats itself (belief `superseded_at`,
//!   `in_force_until`, `recorded_at`, and `knowledge_status.index_created_at`).
use crate::common;

use common::{assert_invalid, assert_valid, call, result_of, svc, Svc};
use lcg_core::contract::Kind;
use lcg_core::{ConfigurableExtractor, ExtractedEdge, ExtractedEntity, ExtractionResult};
use serde_json::{json, Value};
use std::sync::Arc;

const G: &str = "g1";

/// Keys whose value is a timestamp or a source description, anywhere in `v`, as
/// `(json pointer, value)`.
fn format_fields(v: &Value) -> Vec<(String, Value)> {
    fn walk(v: &Value, path: &str, out: &mut Vec<(String, Value)>) {
        match v {
            Value::Object(m) => {
                for (k, x) in m {
                    let p = format!("{path}/{k}");
                    if k.ends_with("_at")
                        || k.ends_with("_time")
                        || k == "in_force_until"
                        || k.starts_with("source_description")
                    {
                        out.push((p.clone(), x.clone()));
                    }
                    walk(x, &p, out);
                }
            }
            Value::Array(a) => {
                for (i, x) in a.iter().enumerate() {
                    walk(x, &format!("{path}/{i}"), out);
                }
            }
            _ => {}
        }
    }
    let mut out = vec![];
    walk(v, "", &mut out);
    out
}

/// The last path segment that is not an array index (`/edges/0/created_at` -> `created_at`).
fn field_of(path: &str) -> &str {
    path.rsplit('/')
        .find(|s| s.parse::<usize>().is_err())
        .unwrap()
}

fn ent(n: &str) -> ExtractedEntity {
    ExtractedEntity {
        name: n.into(),
        entity_type: "Thing".into(),
        summary: format!("{n} summary"),
        original_entity_type: None,
    }
}

fn edge(s: &str, t: &str, f: &str, va: Option<&str>, ia: Option<&str>) -> ExtractedEdge {
    ExtractedEdge {
        source_name: s.into(),
        target_name: t.into(),
        fact: f.into(),
        relation_type: Some("RELATED_TO".into()),
        valid_at: va.map(Into::into),
        invalid_at: ia.map(Into::into),
        original_relation_type: None,
    }
}

async fn ok(s: &Svc, method: &str, params: Value) -> Value {
    result_of(&call(s, method, params).await)
}

/// Every response the seven methods give in the scenarios below, keyed by label.
struct World {
    s: Svc,
    chunk: Vec<Value>,
    entities: Value,
    plain_rels: Value,
    belief_rels: Value,
    superseded_rels: Value,
    passages: Value,
    status: Value,
    lint: Value,
    health: Value,
}

async fn world() -> World {
    let mut s = svc(true);
    Arc::get_mut(&mut s.state).unwrap().extractor = Arc::new(ConfigurableExtractor::new(vec![
        // Explicit valid_at / invalid_at (RFC 3339 in; read back zone-less).
        ExtractionResult {
            entities: vec![ent("A"), ent("B")],
            edges: vec![edge(
                "A",
                "B",
                "A uses B",
                Some("2026-01-02T03:04:05Z"),
                Some("2026-03-04T05:06:07.123456Z"),
            )],
        },
        // Defaulted valid_at (the chunk's reference_time).
        ExtractionResult {
            entities: vec![ent("A"), ent("C")],
            edges: vec![edge("A", "C", "A uses C", None, None)],
        },
        // The free-form `knowledge_add_episode` below, so entities carry that source_description.
        ExtractionResult {
            entities: vec![ent("A"), ent("D")],
            edges: vec![edge("A", "D", "A uses D", None, None)],
        },
    ]));
    let mut chunk = vec![];
    for (cid, doc, txt) in [("c1", "d1", "text one"), ("c2", "d2", "text two")] {
        chunk.push(
            ok(
                &s,
                "knowledge_process_chunk",
                json!({"chunk_text": txt, "chunk_id": cid, "source_file": "notes/a.md",
                       "group_id": G, "doc_id": doc, "reference_time": "2026-08-04T00:00:00Z"}),
            )
            .await,
        );
    }
    // Free-form source_description, an offset reference_time (stored UTC), and a defaulted one.
    ok(
        &s,
        "knowledge_add_episode",
        json!({"name": "e1", "episode_body": "hello", "source_description": "free form text",
               "group_id": G}),
    )
    .await;
    ok(
        &s,
        "knowledge_add_episode",
        json!({"name": "e2", "episode_body": "hello 2", "group_id": G,
               "reference_time": "2026-05-05T05:05:05.5+02:00"}),
    )
    .await;

    let find = json!({"query": "A", "group_ids": [G]});
    let entities = ok(
        &s,
        "knowledge_find_entities",
        json!({"query": "A", "group_ids": [G], "include_episodes": true}),
    )
    .await;
    let plain_rels = ok(&s, "knowledge_find_relationships", find.clone()).await;
    let passages = ok(
        &s,
        "knowledge_search_passages",
        json!({"query": "text", "group_ids": [G], "min_score": 0.0}),
    )
    .await;
    let status = ok(&s, "knowledge_status", json!({})).await;
    let health = ok(&s, "health_check", json!({})).await;
    let lint = ok(&s, "knowledge_lint", json!({"group_ids": [G]})).await;

    // Belief: supersede d1 by d2 (retroactive effective date), then retire d2, so both
    // `in_force_until` forms (effective date / retirement instant) and `recorded_at` occur.
    let eff = chrono::Utc::now() - chrono::Duration::days(1);
    ok(
        &s,
        "knowledge_supersede_document",
        json!({"group_id": G, "superseding_doc_id": "d2", "superseded_doc_id": "d1",
               "effective_at": eff.to_rfc3339()}),
    )
    .await;
    ok(
        &s,
        "knowledge_retire_document",
        json!({"group_id": G, "doc_id": "d2"}),
    )
    .await;
    let belief_rels = ok(
        &s,
        "knowledge_find_relationships",
        json!({"query": "A", "group_ids": [G], "believed_only": false, "as_of": "2026-08-05T00:00:00Z"}),
    )
    .await;
    let superseded_rels = ok(
        &s,
        "knowledge_find_relationships",
        json!({"query": "A", "group_ids": [G], "believed_only": false}),
    )
    .await;
    World {
        s,
        chunk,
        entities,
        plain_rels,
        belief_rels,
        superseded_rels,
        passages,
        status,
        lint,
        health,
    }
}

fn values_of<'a>(fields: &'a [(String, Value)], name: &str) -> Vec<&'a Value> {
    fields
        .iter()
        .filter(|(p, _)| field_of(p) == name)
        .map(|(_, v)| v)
        .collect()
}

/// Nothing but a well-formed zone-less UTC timestamp.
fn is_zoneless(v: &Value) -> bool {
    let s = v.as_str().unwrap_or("");
    s.len() == 19
        && s.as_bytes()[10] == b' '
        && !s.contains('Z')
        && !s.contains('+')
        && chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").is_ok()
}

/// RFC 3339 with an explicit `Z`/offset.
fn is_offset(v: &Value) -> bool {
    v.as_str()
        .is_some_and(|s| chrono::DateTime::parse_from_rfc3339(s).is_ok())
}

#[tokio::test]
async fn real_responses_validate_and_fields_have_the_documented_form() {
    let w = world().await;
    assert_valid(Kind::Result, "knowledge_find_entities", &w.entities);
    assert_valid(Kind::Result, "knowledge_find_relationships", &w.plain_rels);
    assert_valid(Kind::Result, "knowledge_find_relationships", &w.belief_rels);
    assert_valid(
        Kind::Result,
        "knowledge_find_relationships",
        &w.superseded_rels,
    );
    assert_valid(Kind::Result, "knowledge_search_passages", &w.passages);
    assert_valid(Kind::Result, "knowledge_status", &w.status);
    assert_valid(Kind::Result, "knowledge_lint", &w.lint);
    assert_valid(Kind::Result, "health_check", &w.health);
    for c in &w.chunk {
        assert_valid(Kind::Result, "knowledge_process_chunk", c);
    }

    // The zone-less fields really are zone-less in real output, and the offset fields really
    // carry an offset (this is what the patterns encode).
    let zoneless = [
        &w.entities,
        &w.plain_rels,
        &w.belief_rels,
        &w.superseded_rels,
        &w.passages,
    ];
    let mut seen = std::collections::BTreeSet::new();
    for r in zoneless {
        let f = format_fields(r);
        for name in ["created_at", "ingested_at", "valid_at", "invalid_at"] {
            for v in values_of(&f, name) {
                if v.is_null() {
                    continue;
                }
                assert!(is_zoneless(v), "{name} is not zone-less UTC: {v}");
                seen.insert(name);
            }
        }
        for name in ["superseded_at", "in_force_until", "recorded_at"] {
            for v in values_of(&f, name) {
                assert!(is_offset(v), "{name} is not RFC 3339 with an offset: {v}");
                seen.insert(name);
            }
        }
    }
    // The scenario must actually exercise every field it claims to (no vacuous pass).
    for name in [
        "created_at",
        "ingested_at",
        "valid_at",
        "invalid_at",
        "superseded_at",
        "in_force_until",
        "recorded_at",
    ] {
        assert!(seen.contains(name), "scenario never produced a {name}");
    }

    // knowledge_status: the two index times are in DIFFERENT forms.
    assert!(is_zoneless(&w.status["last_index_time"]), "{}", w.status);
    assert!(is_offset(&w.status["index_created_at"]), "{}", w.status);
    assert!(
        !is_zoneless(&w.status["index_created_at"]),
        "index_created_at is documented as RFC 3339 with an offset"
    );

    // Offset reference_time is stored UTC and read back zone-less.
    let created: Vec<&Value> = w.passages["passages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| &p["created_at"])
        .collect();
    assert!(
        created.iter().any(|v| *v == "2026-05-05 03:05:05"),
        "{created:?}"
    );

    // source_description(s): `<source_file>:<chunk_id>` for chunk writes, free-form otherwise.
    let descs: Vec<String> = w.passages["passages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["source_description"].as_str().unwrap().to_string())
        .collect();
    assert!(descs.contains(&"notes/a.md:c1".to_string()), "{descs:?}");
    assert!(descs.contains(&"free form text".to_string()), "{descs:?}");
    assert!(descs.contains(&String::new()), "{descs:?}");
    let node_descs: Vec<&str> = w.entities["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|n| n["source_descriptions"].as_array().unwrap())
        .map(|d| d.as_str().unwrap())
        .collect();
    assert!(node_descs.contains(&"notes/a.md:c2"), "{node_descs:?}");
    assert!(node_descs.contains(&"free form text"), "{node_descs:?}");

    // process_chunk, lint and health carry no timestamp or source_description field at all; if
    // one is added it must be given a format type in contract/ (this fails to remind you).
    for (name, r) in [("lint", &w.lint), ("health", &w.health)] {
        assert!(format_fields(r).is_empty(), "{name}: {r}");
    }
    for c in &w.chunk {
        assert!(format_fields(c).is_empty(), "process_chunk: {c}");
    }
    let _ = &w.s;
}

/// Every property of `name` anywhere in `schema`.
fn props_named<'a>(schema: &'a Value, name: &str, out: &mut Vec<&'a Value>) {
    match schema {
        Value::Object(m) => {
            if let Some(p) = m.get("properties").and_then(|p| p.get(name)) {
                out.push(p);
            }
            m.values().for_each(|v| props_named(v, name, out));
        }
        Value::Array(a) => a.iter().for_each(|v| props_named(v, name, out)),
        _ => {}
    }
}

fn target_of(p: &Value) -> &Value {
    // `Nullable<T>` / arrays wrap the format schema: look through `items` / `anyOf`.
    if let Some(items) = p.get("items") {
        return items;
    }
    p
}

/// FR-015 / FR-016: the schema alone tells a reader the format of each field.
#[tokio::test]
async fn schemas_document_each_timestamp_and_source_description_field() {
    let fields: &[(&str, &[&str], &str)] = &[
        (
            "knowledge_find_entities",
            &["created_at", "ingested_at"],
            "Zone-less",
        ),
        (
            "knowledge_find_relationships",
            &["created_at", "ingested_at", "valid_at", "invalid_at"],
            "Zone-less",
        ),
        (
            "knowledge_find_relationships",
            &["superseded_at", "in_force_until", "recorded_at"],
            "RFC 3339",
        ),
        (
            "knowledge_search_passages",
            &["created_at", "valid_at"],
            "Zone-less",
        ),
        ("knowledge_status", &["last_index_time"], "Zone-less"),
        ("knowledge_status", &["index_created_at"], "RFC 3339"),
    ];
    for (method, names, marker) in fields {
        let s = common::schema(Kind::Result, method);
        for name in *names {
            let mut found = vec![];
            props_named(&s, name, &mut found);
            assert!(!found.is_empty(), "{method}: no property {name}");
            for p in found {
                let text = p.to_string();
                assert!(
                    p.get("pattern").is_some(),
                    "{method}.{name} has no pattern: {text}"
                );
                assert!(
                    p["description"]
                        .as_str()
                        .is_some_and(|d| d.to_lowercase().contains(&marker.to_lowercase())),
                    "{method}.{name} description does not say {marker}: {text}"
                );
            }
        }
    }
    for (method, name) in [
        ("knowledge_search_passages", "source_description"),
        ("knowledge_find_entities", "source_descriptions"),
        ("knowledge_find_relationships", "source_descriptions"),
    ] {
        let s = common::schema(Kind::Result, method);
        let mut found = vec![];
        props_named(&s, name, &mut found);
        assert!(!found.is_empty(), "{method}: no property {name}");
        for p in found {
            let t = target_of(p);
            let d = t["description"].as_str().unwrap_or("");
            assert!(
                d.contains("<source_file>:<chunk_id>") && d.contains("knowledge_add_episode"),
                "{method}.{name} does not document the format: {p}"
            );
        }
    }
}

#[tokio::test]
async fn wrong_timestamp_form_is_rejected() {
    let w = world().await;

    // Zone-less field given an RFC 3339 value with an offset.
    for (method, resp, ptr) in [
        (
            "knowledge_find_entities",
            &w.entities,
            "/nodes/0/created_at",
        ),
        (
            "knowledge_find_entities",
            &w.entities,
            "/nodes/0/ingested_at",
        ),
        (
            "knowledge_find_relationships",
            &w.plain_rels,
            "/edges/0/created_at",
        ),
        (
            "knowledge_find_relationships",
            &w.plain_rels,
            "/edges/0/valid_at",
        ),
        (
            "knowledge_find_relationships",
            &w.plain_rels,
            "/edges/0/invalid_at",
        ),
        (
            "knowledge_search_passages",
            &w.passages,
            "/passages/0/created_at",
        ),
        (
            "knowledge_search_passages",
            &w.passages,
            "/passages/0/valid_at",
        ),
        ("knowledge_status", &w.status, "/last_index_time"),
    ] {
        let mut m = resp.clone();
        assert!(
            m.pointer(ptr).is_some_and(|v| v.is_string()),
            "{method} {ptr}: {resp}"
        );
        *m.pointer_mut(ptr).unwrap() = json!("2026-08-04T00:00:00+00:00");
        assert_invalid(Kind::Result, method, &format!("RFC 3339 at {ptr}"), &m);
        *m.pointer_mut(ptr).unwrap() = json!("2026-08-04T00:00:00Z");
        assert_invalid(Kind::Result, method, &format!("Z-suffixed at {ptr}"), &m);
        *m.pointer_mut(ptr).unwrap() = json!("yesterday");
        assert_invalid(Kind::Result, method, &format!("garbage at {ptr}"), &m);
    }

    // Offset field given a zone-less value.
    let sup = "/edges/0/belief/supersession";
    let with_belief = [&w.belief_rels, &w.superseded_rels]
        .into_iter()
        .find(|r| r.pointer(&format!("{sup}/superseded_at")).is_some())
        .expect("a real response carries belief.supersession");
    for key in ["superseded_at", "in_force_until", "recorded_at"] {
        let ptr = format!("{sup}/{key}");
        let mut m = with_belief.clone();
        if m.pointer(&ptr).is_none() {
            continue;
        }
        *m.pointer_mut(&ptr).unwrap() = json!("2026-08-04 00:00:00");
        assert_invalid(Kind::Result, "knowledge_find_relationships", &ptr, &m);
    }
    let mut m = w.status.clone();
    m["index_created_at"] = json!("2026-08-04 00:00:00");
    assert_invalid(
        Kind::Result,
        "knowledge_status",
        "zone-less index_created_at",
        &m,
    );

    // And the real values still pass after a round trip through the same edits' inverse.
    let mut m = w.status.clone();
    m["last_index_time"] = json!("2026-08-04 00:00:00.123456");
    assert_valid(Kind::Result, "knowledge_status", &m);
    m["index_created_at"] = json!("2026-08-04T00:00:00.123456+02:00");
    assert_valid(Kind::Result, "knowledge_status", &m);
}
