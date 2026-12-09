//! Paging cursor, field projection and optional-parameter parsing shared by the bulk read
//! handlers `knowledge_get_episodes` and `knowledge_list_entities` (issue #667, ADR-0667).
//!
//! A cursor is the lowercase-hex encoding of a JSON payload
//! `{"v":1,"t":"<tool tag>","shape":"<sha256 hex>","pos":{...}}`. `pos` is a keyset position
//! (stable under concurrent inserts and deletes, unlike an offset over a newest-first order);
//! `shape` hashes every input that changes result membership or order, so a cursor replayed
//! against a different query is rejected rather than silently paging a different result set.
//! `fields` is deliberately excluded from the shape: projection never changes membership.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::error::Error;
use crate::sha256_hex::to_hex as hex_encode;

/// Serialized keys of an episode item (embeddings are `#[serde(skip)]`, never projectable).
pub const EPISODE_FIELDS: &[&str] = &[
    "uuid",
    "name",
    "group_id",
    "created_at",
    "ingested_at",
    "source",
    "source_description",
    "content",
    "valid_at",
    "entity_edges",
    "attributes",
    "superseded_at",
    "superseded_by",
    "superseded_by_kind",
    "supersession_reason",
    "doc_id",
    "origin",
    // Document mode (issue #785, FR-013): present only on document-mode episodes.
    "revision_id",
    "revision_committed_at",
    "byte_start",
    "byte_end",
    "heading_path",
    "chunk_hash",
    // Source identity (issue #853, ADR-0853): absent on a legacy episode.
    "source_file",
    "chunk_id",
];

/// Serialized keys of an entity item (embeddings are `#[serde(skip)]`, never projectable).
pub const ENTITY_FIELDS: &[&str] = &[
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
    // Alternative names (issue #959, ADR-0959); `[]` when none.
    "aliases",
    // Mention total and the cut flag (issue #1033): `mentions_truncated` is present only when
    // the list was cut, so projecting it on an untruncated entity yields nothing.
    "mention_count",
    "mentions_truncated",
];

pub const EPISODES_TAG: &str = "episodes";
pub const ENTITIES_TAG: &str = "entities";
/// `knowledge_lint` (issue #755, ADR-0755).
pub const LINT_TAG: &str = "lint";

const CURSOR_VERSION: u64 = 1;

/// Parsed optional read-path parameters.
#[derive(Debug, Default, PartialEq)]
pub struct ReadOpts {
    /// Raw (still-encoded) cursor; `None` for an absent, null or empty cursor (first page).
    pub cursor: Option<String>,
    /// Validated projection; `None` returns the full shape.
    pub fields: Option<Vec<String>>,
    /// Non-empty name prefix; `None` means no filter.
    pub name_prefix: Option<String>,
    /// True when any of `cursor` / `fields` / `name_prefix` was present in the request (a JSON
    /// `null` counts). Only then does the response carry `next_cursor` (FR-017 byte-identity).
    pub paged: bool,
}

fn has_key(p: &Value, key: &str) -> bool {
    p.as_object().is_some_and(|o| o.contains_key(key))
}

/// Parses `cursor`, `fields` and `name_prefix` out of the request params, validating `fields`
/// against `allowed`. Errors are `Error::Ipc` (the same `-32000` as other validation errors).
pub fn parse_read_opts(p: &Value, allowed: &[&str]) -> Result<ReadOpts, Error> {
    let paged = has_key(p, "cursor") || has_key(p, "fields") || has_key(p, "name_prefix");

    let cursor = match &p["cursor"] {
        Value::Null => None,
        Value::String(s) if s.is_empty() => None,
        Value::String(s) => Some(s.clone()),
        _ => return Err(Error::Ipc("cursor must be a string".to_string())),
    };

    let name_prefix = match &p["name_prefix"] {
        Value::Null => None,
        Value::String(s) if s.is_empty() => None,
        Value::String(s) => Some(s.clone()),
        _ => return Err(Error::Ipc("name_prefix must be a string".to_string())),
    };

    let fields = match &p["fields"] {
        Value::Null => None,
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
            Some(out)
        }
        _ => return Err(Error::Ipc("fields must be an array of strings".to_string())),
    };

    Ok(ReadOpts {
        cursor,
        fields,
        name_prefix,
        paged,
    })
}

/// Keeps only `fields` (in the requested order) from a serialized item.
pub fn project(item: Value, fields: &[String]) -> Value {
    let mut out = serde_json::Map::with_capacity(fields.len());
    for f in fields {
        if let Some(v) = item.get(f.as_str()) {
            out.insert(f.clone(), v.clone());
        }
    }
    Value::Object(out)
}

/// Hashes every input that affects result membership or order. `groups` is sorted and
/// deduplicated so equivalent group sets hash identically; `None` (all groups) is distinct from
/// every explicit set.
pub fn shape_hash(
    tag: &str,
    groups: Option<&[String]>,
    kind: Option<&str>,
    name_prefix: Option<&str>,
) -> String {
    let groups = groups.map(|g| {
        let mut g: Vec<&str> = g.iter().map(String::as_str).collect();
        g.sort_unstable();
        g.dedup();
        g
    });
    let canonical = json!([tag, groups, kind, name_prefix]).to_string();
    hex_encode(&Sha256::digest(canonical.as_bytes()))
}

/// Shape of a `knowledge_get_episodes` query narrowed by a `uuids` filter (issue #857): the base
/// [`shape_hash`] folded with the sorted, de-duplicated uuid set, so a cursor minted under one
/// `uuids` set is rejected under another. Used only when `uuids` is present, so [`shape_hash`] —
/// and every live cursor — is untouched.
pub fn episodes_uuids_shape_hash(base: &str, uuids: &[String]) -> String {
    let mut u: Vec<&str> = uuids.iter().map(String::as_str).collect();
    u.sort_unstable();
    u.dedup();
    let canonical = json!([base, "uuids", u]).to_string();
    hex_encode(&Sha256::digest(canonical.as_bytes()))
}

/// Shape of a `knowledge_get_episodes` query narrowed to the mentions of one entity (issue
/// #1033): the base shape folded with `entity_uuid`, so a cursor minted without the filter, or
/// under another entity, is rejected. Used only when `entity_uuid` is present, so every existing
/// cursor shape is untouched.
pub fn episodes_entity_shape_hash(base: &str, entity_uuid: &str) -> String {
    let canonical = json!([base, "entity_uuid", entity_uuid]).to_string();
    hex_encode(&Sha256::digest(canonical.as_bytes()))
}

/// Shape of a `knowledge_lint` query (issue #755). Covers everything that changes which findings
/// exist or in what order: the groups, the selected categories, the near-duplicate threshold, the
/// minimum-mentions bound and the normalised single-valued relation set. The page `limit` is
/// excluded (it never changes membership). A separate function so [`shape_hash`] — and with it every
/// live `episodes` / `entities` cursor — is untouched.
pub fn lint_shape_hash(
    groups: Option<&[String]>,
    categories: &[&str],
    near_duplicate_threshold: f64,
    min_mentions: usize,
    single_valued: &[String],
) -> String {
    let groups = groups.map(|g| {
        let mut g: Vec<&str> = g.iter().map(String::as_str).collect();
        g.sort_unstable();
        g.dedup();
        g
    });
    let mut cats: Vec<&str> = categories.to_vec();
    cats.sort_unstable();
    cats.dedup();
    let mut sv: Vec<&str> = single_valued.iter().map(String::as_str).collect();
    sv.sort_unstable();
    sv.dedup();
    let canonical = json!([
        LINT_TAG,
        groups,
        cats,
        near_duplicate_threshold,
        min_mentions,
        sv
    ])
    .to_string();
    hex_encode(&Sha256::digest(canonical.as_bytes()))
}

pub fn encode_cursor(tag: &str, shape: &str, pos: Value) -> String {
    let payload = json!({ "v": CURSOR_VERSION, "t": tag, "shape": shape, "pos": pos });
    hex_encode(payload.to_string().as_bytes())
}

/// Decodes a cursor, checking version, tool tag and query shape. Returns the keyset position.
pub fn decode_cursor(cursor: &str, tag: &str, shape: &str) -> Result<Value, Error> {
    let bad = |why: &str| Error::Ipc(format!("invalid cursor: {why}"));
    let bytes = hex_decode(cursor).ok_or_else(|| bad("malformed"))?;
    let payload: Value = serde_json::from_slice(&bytes).map_err(|_| bad("malformed"))?;
    if payload["v"].as_u64() != Some(CURSOR_VERSION) {
        return Err(bad("unsupported version"));
    }
    if payload["t"].as_str() != Some(tag) || payload["shape"].as_str() != Some(shape) {
        return Err(bad("cursor does not belong to this query"));
    }
    match payload.get("pos") {
        Some(pos) if pos.is_object() => Ok(pos.clone()),
        _ => Err(bad("malformed")),
    }
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.is_ascii() || !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

// ── Issue #1034 (ADR-1034): cursors for the remaining edge / entity reads ──────────────────────

/// `knowledge_list_relationships`.
pub const RELATIONSHIPS_TAG: &str = "relationships";
/// `knowledge_get_edges_by_group`.
pub const EDGES_BY_GROUP_TAG: &str = "edges_by_group";
/// `knowledge_get_nodes_by_group`.
pub const NODES_BY_GROUP_TAG: &str = "nodes_by_group";
/// `knowledge_get_entity_neighbors`.
pub const NEIGHBORS_TAG: &str = "neighbors";
/// `knowledge_walk`.
pub const WALK_TAG: &str = "walk";
/// `knowledge_find_entities`.
pub const FIND_ENTITIES_TAG: &str = "find_entities";
/// `knowledge_find_relationships`.
pub const FIND_RELATIONSHIPS_TAG: &str = "find_relationships";
/// `knowledge_job_status` (issue #1039): the entries of one detached ingest job.
pub const JOB_STATUS_TAG: &str = "job_status";

/// Largest page a paged-mode request may ask for; a larger `num_results` is clamped to it.
pub const MAX_PAGE_SIZE: usize = 10_000;

/// Canonical JSON: object keys sorted recursively (the workspace enables `preserve_order`, so
/// the serialized key order would otherwise depend on how the caller built the object).
fn canonical(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            let mut out = serde_json::Map::new();
            for k in keys {
                out.insert(k.clone(), canonical(&m[k]));
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

/// Shape hash of a read's membership- and order-affecting params. `params` is a JSON object the
/// handler assembles from exactly those params (group scope, filters, query, kind, ...), with
/// set-valued entries already sorted and de-duplicated by the handler. `fields`, `num_results`
/// and other presentation params must not be put in it. The tag is hashed too, so shapes of
/// different reads never collide. Separate from [`shape_hash`], which stays byte-identical.
pub fn shape_of(tag: &str, params: &Value) -> String {
    let c = json!([tag, canonical(params)]).to_string();
    hex_encode(&Sha256::digest(c.as_bytes()))
}

/// Sorted, de-duplicated copy of a string list, for building a [`shape_of`] input.
pub fn sorted_set(items: &[String]) -> Vec<String> {
    let mut v: Vec<String> = items.to_vec();
    v.sort_unstable();
    v.dedup();
    v
}

/// Like [`decode_cursor`] but a failure is [`Error::InvalidCursor`] (`-32602`).
pub fn decode_cursor_strict(cursor: &str, tag: &str, shape: &str) -> Result<Value, Error> {
    decode_cursor(cursor, tag, shape).map_err(|e| match e {
        Error::Ipc(m) => Error::InvalidCursor(m.trim_start_matches("invalid cursor: ").to_string()),
        other => other,
    })
}

/// Whether the request is in paged mode for the #1034 reads: a `cursor` key (an empty string or a
/// JSON null counts) is present. Unlike `knowledge_get_episodes` / `knowledge_list_entities`
/// (ADR-0667), `fields` alone does not page these reads: the #1033 edge and entity reads already
/// answered `fields` without a `next_cursor`, and that reply must stay byte-identical.
pub fn is_paged(p: &Value) -> bool {
    has_key(p, "cursor")
}

/// Parses `cursor` for a #1034 read: absent, null and `""` start a walk; anything but a string is
/// invalid-params.
pub fn parse_cursor_strict(p: &Value) -> Result<Option<String>, Error> {
    match &p["cursor"] {
        Value::Null => Ok(None),
        Value::String(s) if s.is_empty() => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        _ => Err(Error::InvalidArgument(
            "cursor must be a string".to_string(),
        )),
    }
}

/// The requested page size (`num_results`): `default` when absent or null, otherwise a positive
/// integer or [`Error::InvalidArgument`]. In `paged` mode a value over [`MAX_PAGE_SIZE`] is clamped
/// to it; an unpaged call is left as asked (byte-identity with earlier releases).
pub fn parse_page_size(p: &Value, default: usize, paged: bool) -> Result<usize, Error> {
    let n = match &p["num_results"] {
        Value::Null => return Ok(default),
        Value::Number(n) => match n.as_i64() {
            Some(i) if i > 0 => i as usize,
            _ => {
                return Err(Error::InvalidArgument(
                    "num_results must be a positive integer".to_string(),
                ))
            }
        },
        _ => {
            return Err(Error::InvalidArgument(
                "num_results must be a positive integer".to_string(),
            ))
        }
    };
    Ok(if paged { n.min(MAX_PAGE_SIZE) } else { n })
}

/// Keyset position `{c: created_at µs | null, u: uuid}` for a `created_at`-ordered list.
pub fn created_pos(created_us: Option<i64>, uuid: &str) -> Value {
    json!({ "c": created_us, "u": uuid })
}

/// Reads a position written by [`created_pos`].
pub fn parse_created_pos(pos: &Value) -> Result<(Option<i64>, String), Error> {
    let bad = || Error::InvalidCursor("malformed".to_string());
    let u = pos["u"].as_str().ok_or_else(bad)?.to_string();
    let c = match &pos["c"] {
        Value::Null => None,
        v => Some(v.as_i64().ok_or_else(bad)?),
    };
    Ok((c, u))
}

/// Packs a uuid for a snapshot cursor: a canonical hyphenated uuid becomes its 32 hex digits,
/// anything else is kept verbatim behind a `~` marker.
pub fn pack_uuid(u: &str) -> String {
    match uuid::Uuid::parse_str(u) {
        Ok(id) if id.hyphenated().to_string() == u => id.simple().to_string(),
        _ => format!("~{u}"),
    }
}

/// Inverse of [`pack_uuid`].
pub fn unpack_uuid(p: &str) -> Option<String> {
    if let Some(raw) = p.strip_prefix('~') {
        return Some(raw.to_string());
    }
    uuid::Uuid::parse_str(p)
        .ok()
        .map(|id| id.hyphenated().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(p: Value) -> Result<ReadOpts, Error> {
        parse_read_opts(&p, EPISODE_FIELDS)
    }

    #[test]
    fn no_params_is_not_paged() {
        let o = opts(json!({"last_n": 5})).unwrap();
        assert_eq!(o, ReadOpts::default());
        assert!(!o.paged);
    }

    #[test]
    fn any_paging_param_marks_paged() {
        assert!(opts(json!({"cursor": ""})).unwrap().paged);
        assert!(opts(json!({"cursor": null})).unwrap().paged);
        assert!(opts(json!({"fields": ["uuid"]})).unwrap().paged);
        assert!(opts(json!({"name_prefix": ""})).unwrap().paged);
    }

    #[test]
    fn empty_cursor_and_prefix_mean_absent() {
        let o = opts(json!({"cursor": "", "name_prefix": ""})).unwrap();
        assert_eq!(o.cursor, None);
        assert_eq!(o.name_prefix, None);
    }

    #[test]
    fn fields_validation() {
        assert!(opts(json!({"fields": []})).is_err());
        assert!(opts(json!({"fields": "uuid"})).is_err());
        assert!(opts(json!({"fields": [1]})).is_err());
        let e = opts(json!({"fields": ["uuid", "bogus"]})).unwrap_err();
        assert!(e.to_string().contains("bogus"), "{e}");
        // Embeddings are never projectable.
        assert!(opts(json!({"fields": ["content_embedding"]})).is_err());
        let o = opts(json!({"fields": ["name", "uuid", "name"]})).unwrap();
        assert_eq!(o.fields, Some(vec!["name".to_string(), "uuid".to_string()]));
    }

    #[test]
    fn non_string_cursor_and_prefix_rejected() {
        assert!(opts(json!({"cursor": 3})).is_err());
        assert!(opts(json!({"name_prefix": ["a"]})).is_err());
    }

    #[test]
    fn project_keeps_only_requested_keys() {
        let item = json!({"uuid": "u", "name": "n", "content": "big"});
        let out = project(item, &["name".to_string(), "uuid".to_string()]);
        assert_eq!(out, json!({"name": "n", "uuid": "u"}));
    }

    #[test]
    fn cursor_round_trip() {
        let shape = shape_hash(EPISODES_TAG, Some(&["g".to_string()]), None, None);
        let c = encode_cursor(EPISODES_TAG, &shape, json!({"uuid": "x"}));
        let pos = decode_cursor(&c, EPISODES_TAG, &shape).unwrap();
        assert_eq!(pos, json!({"uuid": "x"}));
    }

    #[test]
    fn cursor_rejects_tamper_and_wrong_shape() {
        let shape = shape_hash(ENTITIES_TAG, None, None, None);
        let c = encode_cursor(ENTITIES_TAG, &shape, json!({"uuid": "x"}));
        assert!(decode_cursor("zz", ENTITIES_TAG, &shape).is_err());
        assert!(decode_cursor(&c[..c.len() - 1], ENTITIES_TAG, &shape).is_err());
        assert!(decode_cursor(&hex_encode(b"not json"), ENTITIES_TAG, &shape).is_err());
        // Different tool tag.
        assert!(decode_cursor(&c, EPISODES_TAG, &shape).is_err());
        // Different groups / kind / prefix.
        for other in [
            shape_hash(ENTITIES_TAG, Some(&["g".to_string()]), None, None),
            shape_hash(ENTITIES_TAG, None, Some("Person"), None),
            shape_hash(ENTITIES_TAG, None, None, Some("al")),
        ] {
            assert!(decode_cursor(&c, ENTITIES_TAG, &other).is_err());
        }
    }

    #[test]
    fn shape_hash_ignores_group_order_and_duplicates() {
        let a = shape_hash(
            EPISODES_TAG,
            Some(&["b".to_string(), "a".to_string(), "a".to_string()]),
            None,
            None,
        );
        let b = shape_hash(
            EPISODES_TAG,
            Some(&["a".to_string(), "b".to_string()]),
            None,
            None,
        );
        assert_eq!(a, b);
    }

    #[test]
    fn existing_shape_hash_is_unchanged_by_lint_support() {
        // Pinned: live `episodes` / `entities` cursors must keep decoding after #755.
        let canonical = json!(["episodes", ["g"], null, null]).to_string();
        assert_eq!(
            shape_hash(EPISODES_TAG, Some(&["g".to_string()]), None, None),
            hex_encode(&Sha256::digest(canonical.as_bytes()))
        );
    }

    #[test]
    fn episodes_uuids_shape_is_set_based_and_leaves_base_untouched() {
        let base = shape_hash(EPISODES_TAG, Some(&["g".to_string()]), None, None);
        let a = episodes_uuids_shape_hash(&base, &["x".to_string(), "y".to_string()]);
        let reordered =
            episodes_uuids_shape_hash(&base, &["y".to_string(), "x".to_string(), "x".to_string()]);
        let other = episodes_uuids_shape_hash(&base, &["x".to_string()]);
        assert_eq!(a, reordered);
        assert_ne!(a, other);
        assert_ne!(a, base);
    }

    #[test]
    fn lint_shape_covers_every_query_input() {
        let g = ["g".to_string()];
        let sv = ["manager".to_string()];
        let base = lint_shape_hash(Some(&g), &["weak_support"], 0.9, 3, &sv);
        assert_eq!(
            base,
            lint_shape_hash(Some(&g), &["weak_support"], 0.9, 3, &sv)
        );
        for other in [
            lint_shape_hash(None, &["weak_support"], 0.9, 3, &sv),
            lint_shape_hash(Some(&g), &["orphan_entity"], 0.9, 3, &sv),
            lint_shape_hash(Some(&g), &["weak_support"], 0.8, 3, &sv),
            lint_shape_hash(Some(&g), &["weak_support"], 0.9, 4, &sv),
            lint_shape_hash(Some(&g), &["weak_support"], 0.9, 3, &[]),
        ] {
            assert_ne!(base, other);
        }
        // Category and group order are irrelevant.
        assert_eq!(
            lint_shape_hash(Some(&g), &["a", "b"], 0.9, 3, &sv),
            lint_shape_hash(Some(&g), &["b", "a"], 0.9, 3, &sv)
        );
        // A lint cursor never decodes as an episodes cursor.
        let c = encode_cursor(LINT_TAG, &base, json!({"c": 0}));
        assert!(decode_cursor(&c, EPISODES_TAG, &base).is_err());
    }

    #[test]
    fn shape_of_is_key_order_independent_and_tag_scoped() {
        let a = shape_of(WALK_TAG, &json!({"a": 1, "b": {"x": 1, "y": 2}}));
        let b = shape_of(WALK_TAG, &json!({"b": {"y": 2, "x": 1}, "a": 1}));
        assert_eq!(a, b);
        assert_ne!(
            a,
            shape_of(NEIGHBORS_TAG, &json!({"a": 1, "b": {"x": 1, "y": 2}}))
        );
        assert_ne!(
            a,
            shape_of(WALK_TAG, &json!({"a": 2, "b": {"x": 1, "y": 2}}))
        );
    }

    #[test]
    fn strict_decode_maps_to_invalid_cursor() {
        let shape = shape_of(RELATIONSHIPS_TAG, &json!({}));
        let c = encode_cursor(RELATIONSHIPS_TAG, &shape, created_pos(Some(5), "u"));
        let pos = decode_cursor_strict(&c, RELATIONSHIPS_TAG, &shape).unwrap();
        assert_eq!(parse_created_pos(&pos).unwrap(), (Some(5), "u".to_string()));
        for bad in [
            decode_cursor_strict("zz", RELATIONSHIPS_TAG, &shape),
            decode_cursor_strict(&c, EDGES_BY_GROUP_TAG, &shape),
            decode_cursor_strict(
                &c,
                RELATIONSHIPS_TAG,
                &shape_of(RELATIONSHIPS_TAG, &json!({"x": 1})),
            ),
        ] {
            assert!(matches!(bad, Err(Error::InvalidCursor(_))), "{bad:?}");
        }
    }

    #[test]
    fn page_size_validation_and_clamp() {
        assert_eq!(parse_page_size(&json!({}), 50, false).unwrap(), 50);
        assert_eq!(
            parse_page_size(&json!({"num_results": 7}), 50, false).unwrap(),
            7
        );
        for bad in [json!(0), json!(-1), json!("3"), json!(1.5)] {
            assert!(matches!(
                parse_page_size(&json!({"num_results": bad}), 50, false),
                Err(Error::InvalidArgument(_))
            ));
        }
        assert_eq!(
            parse_page_size(&json!({"num_results": 99999}), 50, true).unwrap(),
            MAX_PAGE_SIZE
        );
        assert_eq!(
            parse_page_size(&json!({"num_results": 99999}), 50, false).unwrap(),
            99999
        );
    }

    #[test]
    fn uuid_pack_round_trip() {
        let id = uuid::Uuid::new_v4().to_string();
        let packed = pack_uuid(&id);
        assert_eq!(packed.len(), 32);
        assert_eq!(unpack_uuid(&packed).unwrap(), id);
        // An uppercase canonical uuid must round-trip verbatim, not come back lowercased.
        let upper = id.to_ascii_uppercase();
        assert!(pack_uuid(&upper).starts_with('~'));
        assert_eq!(unpack_uuid(&pack_uuid(&upper)).unwrap(), upper);
        for raw in ["e1", "0123456789abcdef0123456789abcdef", "ABC-def"] {
            assert_eq!(unpack_uuid(&pack_uuid(raw)).unwrap(), raw);
        }
    }

    #[test]
    fn is_paged_and_cursor_parse() {
        assert!(!is_paged(&json!({"num_results": 3})));
        assert!(is_paged(&json!({"cursor": ""})));
        assert!(!is_paged(&json!({"fields": ["uuid"]})));
        assert_eq!(parse_cursor_strict(&json!({"cursor": ""})).unwrap(), None);
        assert!(parse_cursor_strict(&json!({"cursor": 3})).is_err());
    }

    #[test]
    fn hex_round_trip_non_ascii() {
        let s = "héllo";
        assert_eq!(hex_decode(&hex_encode(s.as_bytes())).unwrap(), s.as_bytes());
        assert!(hex_decode("é0").is_none());
    }
}
