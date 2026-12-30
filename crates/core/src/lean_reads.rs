//! Lean edge and entity reads (issue #1033, ADR-1033): the shared parsing, projection and
//! shaping primitives behind `include`, `mentions_limit` and `fields` on the graph reads.
//!
//! * Endpoint mentions (`episode_uuids` / `source_descriptions` on an **edge**) are opt-in via
//!   `include: ["endpoint_mentions"]`.
//! * Entity mention lists are capped (default [`DEFAULT_MENTIONS_LIMIT`], maximum
//!   [`MAX_MENTIONS_LIMIT`]) and carry `mention_count` / `mentions_truncated`.
//! * `fields` is a key filter over the serialized item (ADR-0667); naming a key that needs an
//!   include without that include is an error, never a silent drop.
//!
//! Everything here shapes already-serialized `serde_json::Value`s; no storage type changes.

use serde_json::Value;

use crate::db::MentionPage;
use crate::error::Error;
use crate::read_page;
use crate::types::EntityRow;

/// Entity mentions returned when `mentions_limit` is absent.
pub const DEFAULT_MENTIONS_LIMIT: usize = 20;
/// Largest `mentions_limit` honoured; larger values are clamped to it.
pub const MAX_MENTIONS_LIMIT: usize = 500;
/// The only defined value of `include`.
pub const INCLUDE_ENDPOINT_MENTIONS: &str = "endpoint_mentions";

/// Keys of an edge that are endpoint mentions (not provenance) and so need the include.
pub const ENDPOINT_MENTION_KEYS: &[&str] = &["episode_uuids", "source_descriptions"];

/// Keys that carry (or describe) an entity's mention list; enrichment is needed only when
/// one of them is requested.
pub const ENTITY_MENTION_KEYS: &[&str] = &[
    "episode_uuids",
    "source_descriptions",
    "mention_count",
    "mentions_truncated",
];

/// Serialized keys of an edge item: the union of `GraphEdge` and `RelationshipEdge`.
pub const EDGE_FIELDS: &[&str] = &[
    "uuid",
    "name",
    "source_node_uuid",
    "target_node_uuid",
    "group_id",
    "fact",
    "created_at",
    "ingested_at",
    "valid_at",
    "invalid_at",
    "attributes",
    "relation_type",
    "episode_uuids",
    "source_descriptions",
    "episodes",
    "episode_source_descriptions",
    "warrant",
    "valid_at_source",
    "belief",
    // `knowledge_find_relationships` only.
    "search",
    "support",
    "corroboration",
];

/// Serialized keys of a `knowledge_find_entities` hit: the entity keys plus `source_files`,
/// `episodes_truncated` (both `include_episodes` only) and the search annotations.
pub const FIND_ENTITY_FIELDS: &[&str] = &[
    "uuid",
    "name",
    "group_id",
    "labels",
    "kind",
    "created_at",
    "ingested_at",
    "summary",
    "attributes",
    "episode_uuids",
    "source_descriptions",
    "aliases",
    "mention_count",
    "mentions_truncated",
    "source_files",
    "episodes_truncated",
    "search",
    "support",
    "corroboration",
];

/// Serialized keys of a `knowledge_walk` edge (`WalkEdgeOut`), including the `include_provenance`
/// keys. Walk edges carry no endpoint mentions.
pub const WALK_EDGE_FIELDS: &[&str] = &[
    "uuid",
    "relation_type",
    "fact",
    "source",
    "target",
    "valid_at",
    "invalid_at",
    "score",
    "direction_matched",
    "signature_mismatch",
    "episodes",
    "source_files",
    "episodes_truncated",
];

/// Parses `include`: absent / null ⇒ `false`; an array whose only allowed value is
/// `"endpoint_mentions"` ⇒ `true` when present. Anything else is an invalid-params error.
pub fn parse_include(v: &Value) -> Result<bool, Error> {
    let err = || {
        Error::Ipc(format!(
            "include must be an array of strings; the only allowed value is \
             \"{INCLUDE_ENDPOINT_MENTIONS}\""
        ))
    };
    match v {
        Value::Null => Ok(false),
        Value::Array(a) => {
            let mut on = false;
            for item in a {
                match item.as_str() {
                    Some(INCLUDE_ENDPOINT_MENTIONS) => on = true,
                    Some(other) => {
                        return Err(Error::Ipc(format!(
                            "unknown include value '{other}' (allowed: {INCLUDE_ENDPOINT_MENTIONS})"
                        )))
                    }
                    None => return Err(err()),
                }
            }
            Ok(on)
        }
        _ => Err(err()),
    }
}

/// Parses `mentions_limit`: absent / null ⇒ [`DEFAULT_MENTIONS_LIMIT`]; a non-negative integer
/// is clamped to [`MAX_MENTIONS_LIMIT`]; anything else is an invalid-params error.
pub fn parse_mentions_limit(v: &Value) -> Result<usize, Error> {
    match v {
        Value::Null => Ok(DEFAULT_MENTIONS_LIMIT),
        Value::Number(n) => match n.as_u64() {
            Some(u) => Ok((u.min(MAX_MENTIONS_LIMIT as u64)) as usize),
            None => Err(Error::Ipc(
                "mentions_limit must be a non-negative integer".to_string(),
            )),
        },
        _ => Err(Error::Ipc(
            "mentions_limit must be a non-negative integer".to_string(),
        )),
    }
}

/// Parses and validates a `fields` array against `allowed` (same messages as
/// [`read_page::parse_read_opts`]). Unlike that function it never implies paging.
pub fn parse_fields(v: &Value, allowed: &[&str]) -> Result<Option<Vec<String>>, Error> {
    match v {
        Value::Null => Ok(None),
        Value::Array(arr) => {
            if arr.is_empty() {
                return Err(Error::Ipc("fields must not be empty".to_string()));
            }
            let mut out: Vec<String> = Vec::with_capacity(arr.len());
            for f in arr {
                let name = f
                    .as_str()
                    .ok_or_else(|| Error::Ipc("fields must be an array of strings".to_string()))?;
                if !allowed.contains(&name) {
                    return Err(Error::Ipc(format!(
                        "unknown field '{name}' (allowed: {})",
                        allowed.join(", ")
                    )));
                }
                if !out.iter().any(|o| o == name) {
                    out.push(name.to_string());
                }
            }
            Ok(Some(out))
        }
        _ => Err(Error::Ipc("fields must be an array of strings".to_string())),
    }
}

/// `fields` composes with `include` by erroring: an endpoint-mention key named without
/// `include: ["endpoint_mentions"]` is rejected (never silently dropped, never silently enabled).
pub fn check_fields_vs_include(fields: Option<&[String]>, include: bool) -> Result<(), Error> {
    if include {
        return Ok(());
    }
    if let Some(f) = fields {
        if let Some(k) = f
            .iter()
            .find(|k| ENDPOINT_MENTION_KEYS.contains(&k.as_str()))
        {
            return Err(Error::Ipc(format!(
                "field '{k}' is an endpoint mention and needs include: [\"{INCLUDE_ENDPOINT_MENTIONS}\"]"
            )));
        }
    }
    Ok(())
}

/// True when the (optional) projection still asks for any mention-bearing entity key.
pub fn entity_needs_mentions(fields: Option<&[String]>) -> bool {
    fields.is_none_or(|f| f.iter().any(|k| ENTITY_MENTION_KEYS.contains(&k.as_str())))
}

/// Shapes serialized edges: drops the endpoint-mention keys unless `include`, then projects.
pub fn shape_edges(edges: Vec<Value>, include: bool, fields: Option<&[String]>) -> Vec<Value> {
    edges
        .into_iter()
        .map(|mut e| {
            if !include {
                if let Some(o) = e.as_object_mut() {
                    for k in ENDPOINT_MENTION_KEYS {
                        o.remove(*k);
                    }
                }
            }
            match fields {
                Some(f) => read_page::project(e, f),
                None => e,
            }
        })
        .collect()
}

/// Sets `mention_count` and, only when the list was cut, `mentions_truncated: true`.
pub fn annotate_mentions(item: &mut Value, total: usize, listed: usize) {
    if let Some(o) = item.as_object_mut() {
        o.insert("mention_count".to_string(), Value::from(total as u64));
        if total > listed {
            o.insert("mentions_truncated".to_string(), Value::Bool(true));
        }
    }
}

/// Serializes an entity with its capped mention page: lists from `page` (empty when the entity
/// has no mentions), plus `mention_count` / `mentions_truncated`; then projects with `fields`.
pub fn entity_value(
    mut row: EntityRow,
    page: Option<&MentionPage>,
    fields: Option<&[String]>,
) -> Value {
    let (total, listed) = match page {
        Some(p) => {
            row.episode_uuids = p.episode_uuids.clone();
            row.source_descriptions = p.source_descriptions.clone();
            (p.total, p.episode_uuids.len())
        }
        None => {
            row.episode_uuids = Vec::new();
            row.source_descriptions = Vec::new();
            (0, 0)
        }
    };
    let mut v = serde_json::to_value(row).unwrap_or(Value::Null);
    annotate_mentions(&mut v, total, listed);
    match fields {
        Some(f) => read_page::project(v, f),
        None => v,
    }
}

/// Serializes an entity whose mention lists this read never populates (`get_nodes_by_group`,
/// `resolve_entity`): shape unchanged apart from the optional `fields` projection.
pub fn entity_value_unenriched(row: EntityRow, fields: Option<&[String]>) -> Value {
    let v = serde_json::to_value(row).unwrap_or(Value::Null);
    match fields {
        Some(f) => read_page::project(v, f),
        None => v,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn include_parsing() {
        assert!(!parse_include(&Value::Null).unwrap());
        assert!(!parse_include(&json!([])).unwrap());
        assert!(parse_include(&json!(["endpoint_mentions"])).unwrap());
        assert!(parse_include(&json!(["nope"])).is_err());
        assert!(parse_include(&json!("endpoint_mentions")).is_err());
        assert!(parse_include(&json!([1])).is_err());
    }

    #[test]
    fn mentions_limit_parsing() {
        assert_eq!(parse_mentions_limit(&Value::Null).unwrap(), 20);
        assert_eq!(parse_mentions_limit(&json!(0)).unwrap(), 0);
        assert_eq!(parse_mentions_limit(&json!(100)).unwrap(), 100);
        assert_eq!(parse_mentions_limit(&json!(500)).unwrap(), 500);
        assert_eq!(parse_mentions_limit(&json!(501)).unwrap(), 500);
        assert_eq!(parse_mentions_limit(&json!(u64::MAX)).unwrap(), 500);
        for bad in [json!(-1), json!(1.5), json!("5"), json!(true), json!([])] {
            assert!(parse_mentions_limit(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn fields_parsing_and_include_rule() {
        assert_eq!(parse_fields(&Value::Null, EDGE_FIELDS).unwrap(), None);
        assert!(parse_fields(&json!([]), EDGE_FIELDS).is_err());
        assert!(parse_fields(&json!(["bogus"]), EDGE_FIELDS).is_err());
        let f = parse_fields(&json!(["uuid", "fact", "uuid"]), EDGE_FIELDS)
            .unwrap()
            .unwrap();
        assert_eq!(f, vec!["uuid", "fact"]);
        assert!(check_fields_vs_include(Some(&f), false).is_ok());
        let f = vec!["episode_uuids".to_string()];
        let err = check_fields_vs_include(Some(&f), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("endpoint_mentions"), "{err}");
        assert!(check_fields_vs_include(Some(&f), true).is_ok());
        assert!(check_fields_vs_include(None, false).is_ok());
    }

    #[test]
    fn shape_edges_strips_and_projects() {
        let e = json!({"uuid":"e","fact":"f","episode_uuids":["a"],"source_descriptions":["d"],"episodes":["p"]});
        let out = shape_edges(vec![e.clone()], false, None);
        assert_eq!(out[0], json!({"uuid":"e","fact":"f","episodes":["p"]}));
        let out = shape_edges(vec![e.clone()], true, None);
        assert_eq!(out[0], e);
        let f = vec!["uuid".to_string(), "episode_uuids".to_string()];
        let out = shape_edges(vec![e], true, Some(&f));
        assert_eq!(out[0], json!({"uuid":"e","episode_uuids":["a"]}));
    }

    #[test]
    fn mention_annotation_boundaries() {
        let mut v = json!({});
        annotate_mentions(&mut v, 20, 20);
        assert_eq!(v, json!({"mention_count":20}));
        let mut v = json!({});
        annotate_mentions(&mut v, 21, 20);
        assert_eq!(v, json!({"mention_count":21,"mentions_truncated":true}));
        let mut v = json!({});
        annotate_mentions(&mut v, 3, 0);
        assert_eq!(v["mentions_truncated"], json!(true));
    }

    #[test]
    fn entity_needs_mentions_rule() {
        assert!(entity_needs_mentions(None));
        assert!(!entity_needs_mentions(Some(&["uuid".to_string()])));
        assert!(entity_needs_mentions(Some(&["mention_count".to_string()])));
    }
}
