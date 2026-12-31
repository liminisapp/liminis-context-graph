//! Cursor paging and the reply-size guard for the edge / entity reads (issue #1034, ADR-1034).
//!
//! The shared page assembly ([`finish`]) cuts a page at an item boundary when the reply would
//! pass the ceiling and mints the cursor that continues from the cut. Each read supplies its own
//! cursor positions: a keyset `(created_at, uuid)` for the list reads, a snapshot of ranked uuids
//! for the searches and the walk.

use super::*;
use crate::db::{EdgeAfter, EdgeOrder, RelFilter};
use crate::read_guard::{fit_prefix, serialized_len};
use crate::read_page::{
    created_pos, decode_cursor_strict, encode_cursor, is_paged, parse_created_pos,
    parse_cursor_strict, parse_page_size, shape_of, sorted_set, EDGES_BY_GROUP_TAG,
    FIND_ENTITIES_TAG, FIND_RELATIONSHIPS_TAG, NEIGHBORS_TAG, NODES_BY_GROUP_TAG,
    RELATIONSHIPS_TAG, WALK_TAG,
};

/// Bytes allowed for the fixed keys of a page (`count`, `next_cursor`, `truncated`).
const PAGE_KEYS_OVERHEAD: usize = 96;

/// Assembles `{<key>: items, count, ...extra}` and applies the reply-size guard.
///
/// `cursor_after(k)` is the cursor position that continues after the first `k` items of this
/// page (`k == items.len()` is the position after the whole page, `None` when nothing follows).
/// `paged` is true when the request carried `cursor` (`fields` alone does not page these reads): only then, or when the guard
/// cuts the page, does the reply carry `next_cursor` (byte-identity for plain calls).
#[allow(clippy::too_many_arguments)]
pub(super) fn finish(
    method: &str,
    key: &str,
    mut items: Vec<Value>,
    extra: serde_json::Map<String, Value>,
    tag: &str,
    shape: &str,
    paged: bool,
    cursor_after: impl Fn(usize) -> Option<Value>,
) -> Result<Value, Error> {
    let extra_len = serialized_len(&extra, usize::MAX).unwrap_or(0);
    let cursor_len = cursor_after(1.min(items.len()))
        .map(|pos| encode_cursor(tag, shape, pos).len() + 16)
        .unwrap_or(0);
    let fit = fit_prefix(method, &items, extra_len + PAGE_KEYS_OVERHEAD + cursor_len)?;
    let truncated = fit.truncated;
    if truncated {
        items.truncate(fit.count);
    }
    let kept = items.len();
    let next = cursor_after(kept).map(|pos| encode_cursor(tag, shape, pos));
    let mut out = serde_json::Map::new();
    out.insert(key.to_string(), Value::Array(items));
    out.insert("count".to_string(), json!(kept));
    for (k, v) in extra {
        out.insert(k, v);
    }
    if paged || truncated {
        out.insert("next_cursor".to_string(), json!(next));
    }
    if truncated {
        out.insert("truncated".to_string(), json!(true));
    }
    Ok(Value::Object(out))
}

/// Owned filters of `knowledge_list_relationships`.
#[derive(Default)]
struct RelFilterOwned {
    group_ids: Option<Vec<String>>,
    relation_types: Option<Vec<String>>,
    source_uuid: Option<String>,
    target_uuid: Option<String>,
    endpoint_uuid: Option<String>,
    source_kind: Option<String>,
    target_kind: Option<String>,
    valid_at: Option<String>,
    invalid_at: Option<String>,
}

fn opt_nonempty_string(p: &Value, key: &str) -> Result<Option<String>, Error> {
    match &p[key] {
        Value::Null => Ok(None),
        Value::String(s) if !s.is_empty() => Ok(Some(s.clone())),
        _ => Err(Error::InvalidArgument(format!(
            "{key} must be a non-empty string"
        ))),
    }
}

fn opt_timestamp(p: &Value, key: &str) -> Result<Option<String>, Error> {
    match &p[key] {
        Value::Null => Ok(None),
        Value::String(s) => {
            let odt = crate::db::parse_timestamp_str(s).ok_or_else(|| {
                Error::InvalidArgument(format!(
                    "{key} '{s}' is not a valid RFC-3339 or 'YYYY-MM-DD HH:MM:SS' timestamp"
                ))
            })?;
            odt.format(&time::format_description::well_known::Rfc3339)
                .map(Some)
                .map_err(|e| Error::InvalidArgument(format!("{key}: {e}")))
        }
        _ => Err(Error::InvalidArgument(format!(
            "{key} must be a timestamp string"
        ))),
    }
}

fn opt_kind(p: &Value, key: &str) -> Result<Option<String>, Error> {
    match &p[key] {
        Value::Null => Ok(None),
        Value::String(s) => crate::types::normalize_kind(Some(s))
            .map(Some)
            .map_err(|_| Error::InvalidArgument(format!("{key} '{s}' is not a valid kind"))),
        _ => Err(Error::InvalidArgument(format!("{key} must be a string"))),
    }
}

fn parse_rel_filters(p: &Value) -> Result<RelFilterOwned, Error> {
    let relation_types = match &p["relation_types"] {
        Value::Null => None,
        Value::Array(a) if !a.is_empty() => {
            let mut v = Vec::with_capacity(a.len());
            for t in a {
                match t.as_str() {
                    Some(s) if !s.is_empty() => v.push(s.to_string()),
                    _ => {
                        return Err(Error::InvalidArgument(
                            "relation_types must be an array of non-empty strings".to_string(),
                        ))
                    }
                }
            }
            Some(sorted_set(&v))
        }
        _ => {
            return Err(Error::InvalidArgument(
                "relation_types must be a non-empty array of strings".to_string(),
            ))
        }
    };
    Ok(RelFilterOwned {
        group_ids: extract_optional_group_ids(&p["group_ids"]),
        relation_types,
        source_uuid: opt_nonempty_string(p, "source_uuid")?,
        target_uuid: opt_nonempty_string(p, "target_uuid")?,
        endpoint_uuid: opt_nonempty_string(p, "endpoint_uuid")?,
        source_kind: opt_kind(p, "source_kind")?,
        target_kind: opt_kind(p, "target_kind")?,
        valid_at: opt_timestamp(p, "valid_at")?,
        invalid_at: opt_timestamp(p, "invalid_at")?,
    })
}

/// The belief params that change membership, only when the caller gave them explicitly (an
/// implicit `as_of` of "now" must not invalidate a cursor from one page to the next).
fn belief_shape(p: &Value) -> Value {
    json!({
        "believed_only": if p["believed_only"].is_null() { Value::Null } else { p["believed_only"].clone() },
        "as_of": if p["as_of"].is_null() { Value::Null } else { p["as_of"].clone() },
    })
}

fn edge_pos(order: EdgeOrder, created_us: Option<i64>, uuid: &str) -> Value {
    match order {
        EdgeOrder::CreatedAsc => {
            let mut v = created_pos(created_us, uuid);
            v["o"] = json!("created_asc");
            v
        }
        EdgeOrder::UuidDesc => json!({"o": "uuid_desc", "u": uuid}),
        // Internal window order of `knowledge_entity_context`; never reaches a cursor.
        EdgeOrder::CreatedDesc => json!({"o": "created_desc", "u": uuid}),
    }
}

fn parse_edge_pos(pos: &Value) -> Result<(EdgeOrder, EdgeAfter), Error> {
    match pos["o"].as_str() {
        Some("created_asc") => {
            let (c, u) = parse_created_pos(pos)?;
            Ok((EdgeOrder::CreatedAsc, EdgeAfter::Created(c, u)))
        }
        Some("uuid_desc") => {
            let u = pos["u"]
                .as_str()
                .ok_or_else(|| Error::InvalidCursor("malformed".to_string()))?;
            Ok((EdgeOrder::UuidDesc, EdgeAfter::UuidDesc(u.to_string())))
        }
        _ => Err(Error::InvalidCursor("malformed".to_string())),
    }
}

/// Adds the inclusive last-allowed `uuid` (`e`) to a legacy-order position. A cut unpaged
/// `knowledge_list_relationships` mints its continuation with it, so following the cursor ends
/// at the last row the caller's `num_results` originally selected.
fn with_end(mut pos: Value, end: &Option<String>) -> Value {
    if let (Some(e), Value::Object(_)) = (end, &pos) {
        pos["e"] = json!(e);
    }
    pos
}

/// The `e` bound of a legacy-order position, if the cursor carries one.
fn parse_edge_end(pos: &Value) -> Option<String> {
    pos["e"].as_str().map(str::to_string)
}

/// Edges as JSON, belief-annotated (and filtered) when asked.
fn edges_to_values(
    conn: &crate::db::Conn<'_>,
    edges: Vec<crate::types::RelatesToEdge>,
    belief: &Option<BeliefQuery>,
) -> Result<Vec<Value>, Error> {
    match belief {
        Some(q) => apply_belief(conn, edges, |e| e.uuid.as_str(), q),
        None => Ok(edges
            .into_iter()
            .map(|e| serde_json::to_value(e).unwrap_or(Value::Null))
            .collect()),
    }
}

/// `knowledge_list_relationships`: keyset-paged, filterable (ADR-1034). The page size, order and
/// every filter are pushed into the storage query; nothing is sliced in memory.
///
/// Unpaged calls (no `cursor`) keep the legacy `uuid DESC` order and `num_results`
/// cap byte-for-byte; paged calls walk `created_at ASC, uuid ASC` (NULL `created_at` last).
pub(super) async fn list_relationships(
    req: &IpcRequest,
    state: Arc<AppState>,
) -> Result<Value, Error> {
    let p = &req.params;
    let paged = is_paged(p);
    let page_size = parse_page_size(p, 1000, paged)?;
    let cursor = parse_cursor_strict(p)?;
    let f = parse_rel_filters(p)?;
    let belief = parse_belief_query(p)?;
    // Lean reads (issue #1033): endpoint mentions are opt-in.
    let include = crate::lean_reads::parse_include(&p["include"])?;
    let fields = crate::lean_reads::parse_fields(&p["fields"], crate::lean_reads::EDGE_FIELDS)?;
    crate::lean_reads::check_fields_vs_include(fields.as_deref(), include)?;

    let groups = f.group_ids.as_deref().map(sorted_set);
    let shape = shape_of(
        RELATIONSHIPS_TAG,
        &json!({
            "groups": groups,
            "relation_types": f.relation_types,
            "source_uuid": f.source_uuid,
            "target_uuid": f.target_uuid,
            "endpoint_uuid": f.endpoint_uuid,
            "source_kind": f.source_kind,
            "target_kind": f.target_kind,
            "valid_at": f.valid_at,
            "invalid_at": f.invalid_at,
            "belief": belief_shape(p),
        }),
    );
    // A cursor carries its own order, so a cursor minted by a cut unpaged call keeps walking the
    // legacy order; otherwise paged calls use the paged order.
    let (order, after, end_in) = match &cursor {
        Some(c) => {
            let pos = decode_cursor_strict(c, RELATIONSHIPS_TAG, &shape)?;
            let (o, a) = parse_edge_pos(&pos)?;
            let end = if o == EdgeOrder::UuidDesc {
                parse_edge_end(&pos)
            } else {
                None
            };
            (o, Some(a), end)
        }
        None if paged => (EdgeOrder::CreatedAsc, None, None),
        None => (EdgeOrder::UuidDesc, None, None),
    };
    // Legacy unpaged reads over-fetch under a belief filter (ADR-0705) and truncate afterwards.
    let legacy_unpaged = !paged;
    let fetch = if legacy_unpaged {
        if belief.as_ref().is_some_and(|b| b.filter) {
            page_size.saturating_mul(BELIEF_OVERFETCH)
        } else {
            page_size
        }
    } else {
        page_size + 1
    };

    let db = load_db(&state)?;
    let _guard = state.write_lock.read().await;
    let (items, positions, next_after_fetch) = tokio::task::spawn_blocking(move || {
        let conn = db.connect()?;
        let gid_refs: Vec<&str> = f
            .group_ids
            .as_deref()
            .map(|v| v.iter().map(String::as_str).collect())
            .unwrap_or_default();
        let filter = RelFilter {
            group_ids: f.group_ids.as_deref().map(|_| gid_refs.as_slice()),
            relation_types: f.relation_types.as_deref(),
            source_uuid: f.source_uuid.as_deref(),
            target_uuid: f.target_uuid.as_deref(),
            endpoint_uuid: f.endpoint_uuid.as_deref(),
            source_kind: f.source_kind.as_deref(),
            target_kind: f.target_kind.as_deref(),
            valid_at: f.valid_at.as_deref(),
            invalid_at: f.invalid_at.as_deref(),
        };
        let mut rows = conn.list_relationships_page(&filter, order, after.as_ref(), fetch)?;
        // A continuation of a cut unpaged call stops at the last row the original `num_results`
        // selected: rows past `end_in` (descending `uuid`) are not part of that selection.
        if let Some(end) = &end_in {
            let within = rows.iter().take_while(|(e, _)| e.uuid >= *end).count();
            rows.truncate(within);
        }
        let more = !legacy_unpaged && rows.len() > page_size;
        rows.truncate(if legacy_unpaged { fetch } else { page_size });
        let mut pos_of: HashMap<String, Value> = HashMap::with_capacity(rows.len());
        for (e, us) in &rows {
            pos_of.insert(e.uuid.clone(), edge_pos(order, *us, &e.uuid));
        }
        let next_after_fetch = if more {
            rows.last().map(|(e, us)| edge_pos(order, *us, &e.uuid))
        } else {
            None
        };
        let gid_slice = f.group_ids.as_deref().map(|_| gid_refs.as_slice());
        let mut facts: Vec<crate::types::RelatesToEdge> =
            rows.into_iter().map(|(e, _)| e).collect();
        // Uncapped, opt-in endpoint mentions (ADR-0012, #1023); the default skips the query.
        if include {
            let entity_uuids_owned = edge_endpoint_uuids(&facts);
            let entity_uuid_refs: Vec<&str> =
                entity_uuids_owned.iter().map(String::as_str).collect();
            let ep_info = conn
                .get_episode_info_for_entities(&entity_uuid_refs, gid_slice)
                .unwrap_or_default();
            for edge in &mut facts {
                enrich_edge_from_entity_ep_info(edge, &ep_info);
            }
        }
        let mut facts = edges_to_values(&conn, facts, &belief)?;
        if legacy_unpaged {
            facts.truncate(page_size);
        }
        attach_edge_provenance(&conn, &mut facts)?;
        // The last row of the original selection bounds every continuation of a cut legacy call.
        let end = if legacy_unpaged {
            facts
                .last()
                .and_then(|f| f["uuid"].as_str())
                .map(str::to_string)
        } else {
            end_in
        };
        let positions: Vec<Value> = facts
            .iter()
            .map(|f| {
                f["uuid"]
                    .as_str()
                    .and_then(|u| pos_of.get(u).cloned())
                    .map(|pos| with_end(pos, &end))
                    .unwrap_or(Value::Null)
            })
            .collect();
        let next_after_fetch = next_after_fetch.map(|pos| with_end(pos, &end));
        Ok::<_, crate::error::Error>((
            crate::lean_reads::shape_edges(facts, include, fields.as_deref()),
            positions,
            next_after_fetch,
        ))
    })
    .await??;
    drop(_guard);

    let n = items.len();
    finish(
        "knowledge_list_relationships",
        "edges",
        items,
        serde_json::Map::new(),
        RELATIONSHIPS_TAG,
        &shape,
        paged,
        |k| {
            if k < n {
                positions.get(k - 1).cloned()
            } else {
                next_after_fetch.clone()
            }
        },
    )
}

/// Page size of a group read: the default (or `num_results`) for a paged call, unlimited for an
/// unpaged one. An unpaged call returns the whole group and ignores `num_results`, as these two
/// reads always did before paging existed (the size guard still cuts an over-ceiling reply).
fn group_read_limit(p: &Value, paged: bool) -> Result<Option<usize>, Error> {
    if !paged {
        return Ok(None);
    }
    Ok(Some(parse_page_size(p, 1000, paged)?))
}

/// `knowledge_get_edges_by_group`. Always ordered `created_at, uuid` (the order was undefined
/// before ADR-1034). A paged call pushes the keyset and limit into storage; an unpaged call is
/// the legacy whole-group read, fetched in one ordered query and then cut by the size guard.
pub(super) async fn get_edges_by_group(
    req: &IpcRequest,
    state: Arc<AppState>,
) -> Result<Value, Error> {
    let p = &req.params;
    let paged = is_paged(p);
    let limit = group_read_limit(p, paged)?;
    let cursor = parse_cursor_strict(p)?;
    let group_ids = extract_optional_group_ids_preserve_empty(&p["group_ids"]);
    let belief = parse_belief_query(p)?;
    // Lean reads (issue #1033): endpoint mentions are opt-in; this read never populates them, so
    // `include` returns the keys as `[]` (ADR-0012, #410).
    let include = crate::lean_reads::parse_include(&p["include"])?;
    let fields = crate::lean_reads::parse_fields(&p["fields"], crate::lean_reads::EDGE_FIELDS)?;
    crate::lean_reads::check_fields_vs_include(fields.as_deref(), include)?;
    let shape = shape_of(
        EDGES_BY_GROUP_TAG,
        &json!({
            "groups": group_ids.as_deref().map(sorted_set),
            "belief": belief_shape(p),
        }),
    );
    let after = match &cursor {
        Some(c) => {
            let pos = decode_cursor_strict(c, EDGES_BY_GROUP_TAG, &shape)?;
            let (c, u) = parse_created_pos(&pos)?;
            Some(EdgeAfter::Created(c, u))
        }
        None => None,
    };

    // `Some(&[])` is a real filter that matches no group.
    if group_ids.as_ref().is_some_and(Vec::is_empty) {
        return finish(
            "knowledge_get_edges_by_group",
            "edges",
            vec![],
            serde_json::Map::new(),
            EDGES_BY_GROUP_TAG,
            &shape,
            paged,
            |_| None,
        );
    }

    let fetch = limit.map_or(i64::MAX as usize, |l| l.saturating_add(1));
    let db = load_db(&state)?;
    let _guard = state.write_lock.read().await;
    let (items, positions, next_after_fetch) = tokio::task::spawn_blocking(move || {
        let conn = db.connect()?;
        let gid_refs: Option<Vec<&str>> = group_ids
            .as_ref()
            .map(|v| v.iter().map(String::as_str).collect());
        let filter = RelFilter {
            group_ids: gid_refs.as_deref(),
            ..Default::default()
        };
        let mut rows =
            conn.list_relationships_page(&filter, EdgeOrder::CreatedAsc, after.as_ref(), fetch)?;
        let more = limit.is_some_and(|l| rows.len() > l);
        if let Some(l) = limit {
            rows.truncate(l);
        }
        let mut pos_of: HashMap<String, Value> = HashMap::with_capacity(rows.len());
        for (e, us) in &rows {
            pos_of.insert(
                e.uuid.clone(),
                edge_pos(EdgeOrder::CreatedAsc, *us, &e.uuid),
            );
        }
        let next_after_fetch = if more {
            rows.last()
                .map(|(e, us)| edge_pos(EdgeOrder::CreatedAsc, *us, &e.uuid))
        } else {
            None
        };
        let edges: Vec<crate::types::RelatesToEdge> = rows.into_iter().map(|(e, _)| e).collect();
        let facts = edges_to_values(&conn, edges, &belief)?;
        let positions: Vec<Value> = facts
            .iter()
            .map(|f| {
                f["uuid"]
                    .as_str()
                    .and_then(|u| pos_of.get(u).cloned())
                    .unwrap_or(Value::Null)
            })
            .collect();
        Ok::<_, crate::error::Error>((
            crate::lean_reads::shape_edges(facts, include, fields.as_deref()),
            positions,
            next_after_fetch,
        ))
    })
    .await??;
    drop(_guard);

    let n = items.len();
    finish(
        "knowledge_get_edges_by_group",
        "edges",
        items,
        serde_json::Map::new(),
        EDGES_BY_GROUP_TAG,
        &shape,
        paged,
        |k| {
            if k < n {
                positions.get(k - 1).cloned()
            } else {
                next_after_fetch.clone()
            }
        },
    )
}

/// `knowledge_get_nodes_by_group`. Same shape as [`get_edges_by_group`] over Entity nodes.
pub(super) async fn get_nodes_by_group(
    req: &IpcRequest,
    state: Arc<AppState>,
) -> Result<Value, Error> {
    let p = &req.params;
    let paged = is_paged(p);
    let limit = group_read_limit(p, paged)?;
    let cursor = parse_cursor_strict(p)?;
    let group_ids = extract_optional_group_ids_preserve_empty(&p["group_ids"]);
    // Optional projection (issue #1033). Mention lists are never populated here, so no cap or
    // `mention_count` applies.
    let fields = crate::lean_reads::parse_fields(&p["fields"], crate::read_page::ENTITY_FIELDS)?;
    let shape = shape_of(
        NODES_BY_GROUP_TAG,
        &json!({ "groups": group_ids.as_deref().map(sorted_set) }),
    );
    let after = match &cursor {
        Some(c) => Some(parse_created_pos(&decode_cursor_strict(
            c,
            NODES_BY_GROUP_TAG,
            &shape,
        )?)?),
        None => None,
    };
    if group_ids.as_ref().is_some_and(Vec::is_empty) {
        return finish(
            "knowledge_get_nodes_by_group",
            "nodes",
            vec![],
            serde_json::Map::new(),
            NODES_BY_GROUP_TAG,
            &shape,
            paged,
            |_| None,
        );
    }
    let fetch = limit.map_or(i64::MAX as usize, |l| l.saturating_add(1));
    let db = load_db(&state)?;
    let _guard = state.write_lock.read().await;
    let mut rows = tokio::task::spawn_blocking(move || {
        let conn = db.connect()?;
        let gid_refs: Option<Vec<&str>> = group_ids
            .as_ref()
            .map(|v| v.iter().map(String::as_str).collect());
        conn.get_entities_by_group_page(gid_refs.as_deref(), after.as_ref(), fetch)
    })
    .await??;
    drop(_guard);

    let more = limit.is_some_and(|l| rows.len() > l);
    if let Some(l) = limit {
        rows.truncate(l);
    }
    let positions: Vec<Value> = rows
        .iter()
        .map(|(e, us)| created_pos(*us, &e.uuid))
        .collect();
    let next_after_fetch = if more {
        positions.last().cloned()
    } else {
        None
    };
    let items: Vec<Value> = rows
        .into_iter()
        .map(|(n, _)| crate::lean_reads::entity_value_unenriched(n, fields.as_deref()))
        .collect();
    let n = items.len();
    finish(
        "knowledge_get_nodes_by_group",
        "nodes",
        items,
        serde_json::Map::new(),
        NODES_BY_GROUP_TAG,
        &shape,
        paged,
        |k| {
            if k < n {
                positions.get(k - 1).cloned()
            } else {
                next_after_fetch.clone()
            }
        },
    )
}

// ── snapshot cursors (ranked reads, the walk, and cut unpaged neighbors) ─────────────────────

/// Most uuids a snapshot cursor carries. A cursor is the hex of a JSON list, about 90 bytes per
/// edge uuid and over 200 per ranked hit, so this bounds it at roughly 450 KB to 1 MB. Larger result sets are walked with a keyset cursor instead.
pub(super) const MAX_SNAPSHOT: usize = 5000;

/// `{"o":"snap","s":[...]}`: the uuids still to return, in order.
fn snap_pos(remaining: &[String]) -> Value {
    json!({
        "o": "snap",
        "s": remaining.iter().map(|u| crate::read_page::pack_uuid(u)).collect::<Vec<_>>(),
    })
}

/// The uuids of a snapshot position, or `None` when `pos` is not one.
fn parse_snap(pos: &Value) -> Result<Option<Vec<String>>, Error> {
    if pos["o"].as_str() != Some("snap") {
        return Ok(None);
    }
    let bad = || Error::InvalidCursor("malformed".to_string());
    let arr = pos["s"].as_array().ok_or_else(bad)?;
    arr.iter()
        .map(|v| {
            v.as_str()
                .and_then(crate::read_page::unpack_uuid)
                .ok_or_else(bad)
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

/// Adds the paging keys to a reply object.
fn page_keys(mut out: Value, paged: bool, truncated: bool, next: Option<String>) -> Value {
    if paged || truncated {
        out["next_cursor"] = json!(next);
    }
    if truncated {
        out["truncated"] = json!(true);
    }
    out
}

/// Bytes a continuation cursor takes out of the reply budget (`0` when there is none). A snapshot
/// cursor is the hex of a JSON list of the remaining uuids, about 90 bytes per edge and over 200
/// per ranked hit, so when it alone would take more than half the ceiling the read fails with an
/// accurate `response_too_large` instead of the misleading "a single item is larger than the
/// limit" the item check would report.
fn cursor_overhead(
    method: &str,
    tag: &str,
    shape: &str,
    pos: Option<Value>,
) -> Result<usize, Error> {
    let Some(pos) = pos else { return Ok(0) };
    let len = encode_cursor(tag, shape, pos).len() + 16;
    let ceiling = crate::response_limits::response_max_bytes();
    if len > ceiling / 2 {
        return Err(crate::read_guard::too_large(
            method,
            ceiling,
            len,
            &format!(
                "the continuation cursor alone would be {len} bytes, more than half the limit; \
                 raise it, lower `num_results`, or narrow the request"
            ),
        ));
    }
    Ok(len)
}

/// The largest end `t` in `[from, to]` for which `len_of(t)` is within `budget` (`len_of` grows
/// with `t`); `from` when not even one entry fits.
fn trim_snapshot(from: usize, to: usize, budget: usize, len_of: impl Fn(usize) -> usize) -> usize {
    let from = from.min(to);
    let (mut lo, mut hi) = (from, to);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if len_of(mid) <= budget {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

// ── knowledge_get_entity_neighbors ───────────────────────────────────────────────────────────

/// Where a neighbors call reads from.
enum NeighborSource {
    /// No cursor, no `fields`: the legacy out-then-in `uuid DESC` read, byte-identical.
    Legacy,
    /// Paged: `created_at, uuid` order across both directions, from a keyset position.
    Keyset(Option<EdgeAfter>),
    /// A continuation of a cut legacy read, or a snapshot: the uuids still to return.
    Snapshot(Vec<String>),
}

/// `knowledge_get_entity_neighbors`: pages the **edges**; each page carries those edges and the
/// nodes they reach (a node reached on several pages is repeated: dedupe by uuid; every edge
/// appears exactly once). Paged calls merge the outgoing and incoming keyset queries in
/// `created_at, uuid` order, each limited in storage to one page plus one row.
pub(super) async fn get_entity_neighbors(
    req: &IpcRequest,
    state: Arc<AppState>,
) -> Result<Value, Error> {
    use crate::lean_reads as lean;

    let p = &req.params;
    let entity_uuid = p["entity_uuid"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Ipc("entity_uuid is required".to_string()))?
        .to_string();
    let paged = is_paged(p);
    let page_size = parse_page_size(p, 50, paged)?;
    let cursor = parse_cursor_strict(p)?;
    let group_ids = extract_optional_group_ids(&p["group_ids"]);
    let belief = parse_belief_query(p)?;
    // Lean reads (issue #1033): endpoint mentions on edges are opt-in; node mentions are capped.
    let include = lean::parse_include(&p["include"])?;
    let mentions_limit = lean::parse_mentions_limit(&p["mentions_limit"])?;
    let edge_fields = lean::parse_fields(&p["fields"], lean::EDGE_FIELDS)?;
    let node_fields = lean::parse_fields(&p["node_fields"], crate::read_page::ENTITY_FIELDS)?;
    lean::check_fields_vs_include(edge_fields.as_deref(), include)?;
    let node_needs_mentions = lean::entity_needs_mentions(node_fields.as_deref());

    let shape = shape_of(
        NEIGHBORS_TAG,
        &json!({
            "entity_uuid": entity_uuid,
            "groups": group_ids.as_deref().map(sorted_set),
            "belief": belief_shape(p),
        }),
    );
    let source = match &cursor {
        Some(c) => {
            let pos = decode_cursor_strict(c, NEIGHBORS_TAG, &shape)?;
            match parse_snap(&pos)? {
                Some(s) => NeighborSource::Snapshot(s),
                None => {
                    let (o, a) = parse_edge_pos(&pos)?;
                    if o != EdgeOrder::CreatedAsc {
                        return Err(Error::InvalidCursor("malformed".to_string()));
                    }
                    NeighborSource::Keyset(Some(a))
                }
            }
        }
        None if paged => NeighborSource::Keyset(None),
        None => NeighborSource::Legacy,
    };
    let legacy = matches!(source, NeighborSource::Legacy);
    let fetch = if legacy && belief.as_ref().is_some_and(|b| b.filter) {
        page_size.saturating_mul(BELIEF_OVERFETCH)
    } else {
        page_size
    };
    let center = entity_uuid.clone();

    struct Fetched {
        /// Edge values (shaped), their cursor positions and the other endpoint of each.
        edges: Vec<Value>,
        /// Position after edge `i`.
        after: Vec<Option<Value>>,
        /// The other endpoint of edge `i`.
        neighbor_of: Vec<String>,
        /// Position after the whole window when more follows it.
        after_window: Option<Value>,
        /// Every candidate node, in the order the storage layer returned them.
        nodes: Vec<(String, Value)>,
        /// Legacy reads report the nodes of edges a belief filter dropped too.
        legacy_node_uuids: Vec<String>,
        /// Snapshot continuation: the cursor's uuids, and for each edge its index in them. The
        /// cursor position after an edge is built on demand (one per reply), not per edge.
        snap_all: Option<Vec<String>>,
        snap_idx: Vec<Option<usize>>,
        /// The uuid of each edge, taken before `fields` projection (which may drop `uuid`), so a
        /// cut legacy read can mint its continuation whatever `fields` asked for.
        edge_uuids: Vec<String>,
    }

    let db = load_db(&state)?;
    let _guard = state.write_lock.read().await;
    let f: Fetched = tokio::task::spawn_blocking(move || {
        let conn = db.connect()?;
        let gid_refs: Vec<&str> = group_ids
            .as_deref()
            .map(|v| v.iter().map(String::as_str).collect())
            .unwrap_or_default();
        let gid_slice = group_ids.as_deref().map(|_| gid_refs.as_slice());

        // 1. The window of edges, with the cursor position after each.
        let mut after_window: Option<Value> = None;
        let mut positions: Vec<Option<Value>> = Vec::new();
        let mut snap_all: Option<Vec<String>> = None;
        let mut snap_index: HashMap<String, usize> = HashMap::new();
        let (mut edges, legacy_neighbor_uuids): (Vec<crate::types::RelatesToEdge>, Vec<String>) =
            match &source {
                NeighborSource::Legacy => {
                    let (e, n) = conn.get_entity_neighbors(&center, gid_slice, fetch)?;
                    (e, n)
                }
                NeighborSource::Keyset(after) => {
                    let out_filter = RelFilter {
                        group_ids: gid_slice,
                        source_uuid: Some(&center),
                        ..Default::default()
                    };
                    let in_filter = RelFilter {
                        group_ids: gid_slice,
                        target_uuid: Some(&center),
                        ..Default::default()
                    };
                    let mut rows = conn.list_relationships_page(
                        &out_filter,
                        EdgeOrder::CreatedAsc,
                        after.as_ref(),
                        page_size + 1,
                    )?;
                    rows.extend(conn.list_relationships_page(
                        &in_filter,
                        EdgeOrder::CreatedAsc,
                        after.as_ref(),
                        page_size + 1,
                    )?);
                    rows.sort_by(|(a, ua), (b, ub)| {
                        (ua.is_none(), ua.unwrap_or(0), &a.uuid).cmp(&(
                            ub.is_none(),
                            ub.unwrap_or(0),
                            &b.uuid,
                        ))
                    });
                    rows.dedup_by(|a, b| a.0.uuid == b.0.uuid);
                    let more = rows.len() > page_size;
                    rows.truncate(page_size);
                    for (e, us) in &rows {
                        positions.push(Some(edge_pos(EdgeOrder::CreatedAsc, *us, &e.uuid)));
                    }
                    if more {
                        after_window = positions.last().cloned().flatten();
                    }
                    (rows.into_iter().map(|(e, _)| e).collect(), vec![])
                }
                NeighborSource::Snapshot(uuids) => {
                    let window: Vec<&String> = uuids.iter().take(page_size).collect();
                    let refs: Vec<&str> = window.iter().map(|u| u.as_str()).collect();
                    let mut by_uuid: HashMap<String, crate::types::RelatesToEdge> = conn
                        .get_edges_by_uuids(&refs)?
                        .into_iter()
                        .map(|e| (e.uuid.clone(), e))
                        .collect();
                    let mut out = Vec::new();
                    for (i, u) in window.iter().enumerate() {
                        // An edge deleted since the snapshot simply drops out.
                        if let Some(e) = by_uuid.remove(u.as_str()) {
                            out.push(e);
                            positions.push(None);
                            snap_index.insert(u.to_string(), i);
                        }
                    }
                    if uuids.len() > page_size {
                        after_window = Some(snap_pos(&uuids[page_size..]));
                    }
                    snap_all = Some(uuids.clone());
                    (out, vec![])
                }
            };
        let legacy_node_uuids = if legacy {
            legacy_neighbor_uuids
        } else {
            vec![]
        };
        if matches!(source, NeighborSource::Legacy) {
            // Legacy order is kept; a cut continues as a snapshot of this reply's remaining edges.
            positions = edges.iter().map(|_| None).collect();
        }

        // 2. Endpoint mentions on opt-in (uncapped, ADR-0012).
        if include {
            let all_entity_uuids_owned = edge_endpoint_uuids(&edges);
            let all_entity_uuid_refs: Vec<&str> =
                all_entity_uuids_owned.iter().map(String::as_str).collect();
            let ep_info = conn
                .get_episode_info_for_entities(&all_entity_uuid_refs, gid_slice)
                .unwrap_or_default();
            for edge in &mut edges {
                enrich_edge_from_entity_ep_info(edge, &ep_info);
            }
        }
        let neighbor_of_raw: HashMap<String, String> = edges
            .iter()
            .map(|e| {
                let n = if e.source_node_uuid == center {
                    e.target_node_uuid.clone()
                } else {
                    e.source_node_uuid.clone()
                };
                (e.uuid.clone(), n)
            })
            .collect();
        let pos_of: HashMap<String, Option<Value>> = edges
            .iter()
            .zip(positions.iter())
            .map(|(e, p)| (e.uuid.clone(), p.clone()))
            .collect();

        // 3. Belief, provenance, shaping.
        let mut edge_values: Vec<Value> = match &belief {
            Some(q) => {
                let mut v = apply_belief(&conn, edges, |e| e.uuid.as_str(), q)?;
                if legacy {
                    v.truncate(page_size);
                }
                v
            }
            None => edges
                .into_iter()
                .map(|e| serde_json::to_value(e).unwrap_or(Value::Null))
                .collect(),
        };
        attach_edge_provenance(&conn, &mut edge_values)?;
        let after: Vec<Option<Value>> = edge_values
            .iter()
            .map(|v| {
                v["uuid"]
                    .as_str()
                    .and_then(|u| pos_of.get(u).cloned())
                    .flatten()
            })
            .collect();
        let edge_uuids: Vec<String> = edge_values
            .iter()
            .map(|v| v["uuid"].as_str().unwrap_or_default().to_string())
            .collect();
        let snap_idx: Vec<Option<usize>> = edge_values
            .iter()
            .map(|v| v["uuid"].as_str().and_then(|u| snap_index.get(u).copied()))
            .collect();
        let neighbor_of: Vec<String> = edge_values
            .iter()
            .map(|v| {
                v["uuid"]
                    .as_str()
                    .and_then(|u| neighbor_of_raw.get(u).cloned())
                    .unwrap_or_default()
            })
            .collect();
        let edge_values = lean::shape_edges(edge_values, include, edge_fields.as_deref());

        // 4. Candidate nodes: every endpoint reached by the window, mentions capped.
        let mut want: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for u in neighbor_of.iter().chain(legacy_node_uuids.iter()) {
            if seen.insert(u.clone()) {
                want.push(u.clone());
            }
        }
        let rows = conn.get_entities_by_uuids(&want)?;
        let pages = if node_needs_mentions {
            let refs: Vec<&str> = rows.iter().map(|n| n.uuid.as_str()).collect();
            conn.entity_mentions_capped(&refs, gid_slice, mentions_limit)?
        } else {
            HashMap::new()
        };
        let nodes: Vec<(String, Value)> = rows
            .into_iter()
            .map(|n| {
                let page = pages.get(&n.uuid);
                (
                    n.uuid.clone(),
                    lean::entity_value(n, page, node_fields.as_deref()),
                )
            })
            .collect();
        Ok::<_, crate::error::Error>(Fetched {
            edges: edge_values,
            after,
            neighbor_of,
            after_window,
            nodes,
            legacy_node_uuids,
            snap_all,
            snap_idx,
            edge_uuids,
        })
    })
    .await??;
    drop(_guard);

    let n = f.edges.len();
    // The cursor after the first `k` edges of this page.
    let legacy_remaining = |k: usize| -> Option<Value> {
        // A cut legacy read continues as a snapshot of the edges it did not return.
        let rest: Vec<String> = f.edge_uuids[k..].to_vec();
        (!rest.is_empty()).then(|| snap_pos(&rest))
    };
    let cursor_after = |k: usize| -> Option<Value> {
        if legacy {
            if k < n {
                legacy_remaining(k)
            } else {
                None
            }
        } else if k < n {
            match &f.snap_all {
                Some(all) => f
                    .snap_idx
                    .get(k - 1)
                    .copied()
                    .flatten()
                    .map(|i| snap_pos(&all[i + 1..])),
                None => f.after.get(k - 1).cloned().flatten(),
            }
        } else {
            f.after_window.clone()
        }
    };
    let reply = |k: usize| -> Value {
        let reached: std::collections::HashSet<&str> =
            f.neighbor_of[..k].iter().map(String::as_str).collect();
        let legacy_all = legacy && k == n;
        let legacy_set: std::collections::HashSet<&str> =
            f.legacy_node_uuids.iter().map(String::as_str).collect();
        let nodes: Vec<&Value> = f
            .nodes
            .iter()
            .filter(|(u, _)| {
                if legacy_all {
                    legacy_set.contains(u.as_str()) || reached.contains(u.as_str())
                } else {
                    reached.contains(u.as_str())
                }
            })
            .map(|(_, v)| v)
            .collect();
        json!({
            "center_uuid": p["entity_uuid"].as_str().unwrap_or(""),
            "nodes": nodes,
            "edges": &f.edges[..k],
            "count": nodes.len(),
            "node_count": nodes.len(),
            "edge_count": k,
        })
    };
    // An unpaged call only pays for a cursor when the guard cuts it.
    let m = "knowledge_get_entity_neighbors";
    let cursor_cost = |pos| cursor_overhead(m, NEIGHBORS_TAG, &shape, pos);
    let fit = if legacy {
        let whole = crate::read_guard::fit_count(m, n, PAGE_KEYS_OVERHEAD, reply)?;
        if whole.truncated {
            let o = PAGE_KEYS_OVERHEAD + cursor_cost(cursor_after(1.min(n)))?;
            crate::read_guard::fit_count(m, n, o, reply)?
        } else {
            whole
        }
    } else {
        let o = PAGE_KEYS_OVERHEAD + cursor_cost(cursor_after(1.min(n)))?;
        crate::read_guard::fit_count(m, n, o, reply)?
    };
    let k = fit.count;
    let next = cursor_after(k);
    if fit.truncated && legacy {
        let remaining = n - k;
        if remaining > MAX_SNAPSHOT {
            return Err(crate::read_guard::too_large(
                "knowledge_get_entity_neighbors",
                crate::response_limits::response_max_bytes(),
                0,
                "the unpaged read is too large to continue; page it with cursor \"\" and a \
                 smaller num_results",
            ));
        }
    }
    Ok(page_keys(
        reply(k),
        paged,
        fit.truncated,
        next.map(|pos| encode_cursor(NEIGHBORS_TAG, &shape, pos)),
    ))
}

// ── ranked searches: knowledge_find_entities / knowledge_find_relationships ──────────────────

/// Hits a paged ranked walk covers: one search of this many top hits, taken once per walk.
const RANKED_POOL: usize = 500;

/// One ranked hit as a snapshot cursor carries it: the uuid and the evidence the search
/// produced, so a later page renders the hit exactly as the first page would have (scores are
/// rounded to six decimals).
#[derive(Clone, Debug)]
struct RankEntry {
    uuid: String,
    rrf: f64,
    text_match: bool,
    bm25: Option<f64>,
    a: Option<f64>,
    b: Option<f64>,
}

fn q6(x: f64) -> f64 {
    (x * 1e6).round() / 1e6
}

impl RankEntry {
    fn to_json(&self) -> Value {
        json!([
            crate::read_page::pack_uuid(&self.uuid),
            q6(self.rrf),
            self.text_match,
            self.bm25.map(q6),
            self.a.map(q6),
            self.b.map(q6),
        ])
    }

    fn from_json(v: &Value) -> Option<Self> {
        let a = v.as_array()?;
        Some(Self {
            uuid: crate::read_page::unpack_uuid(a.first()?.as_str()?)?,
            rrf: a.get(1)?.as_f64()?,
            text_match: a.get(2)?.as_bool()?,
            bm25: a.get(3)?.as_f64(),
            a: a.get(4)?.as_f64(),
            b: a.get(5)?.as_f64(),
        })
    }
}

fn ranked_pos(entries: &[RankEntry]) -> Value {
    json!({"o": "rank", "r": entries.iter().map(RankEntry::to_json).collect::<Vec<_>>()})
}

fn parse_ranked_pos(pos: &Value) -> Result<Vec<RankEntry>, Error> {
    let bad = || Error::InvalidCursor("malformed".to_string());
    if pos["o"].as_str() != Some("rank") {
        return Err(bad());
    }
    pos["r"]
        .as_array()
        .ok_or_else(bad)?
        .iter()
        .map(|v| RankEntry::from_json(v).ok_or_else(bad))
        .collect()
}

/// Runs `f`, and on a missing full-text / vector index builds the indices once and retries (the
/// behaviour both search reads always had).
async fn with_index_retry<T, Fut>(
    state: &Arc<AppState>,
    f: impl Fn() -> Result<Fut, Error>,
) -> Result<T, Error>
where
    Fut: std::future::Future<Output = Result<T, Error>>,
{
    match f()?.await {
        Ok(v) => Ok(v),
        Err(e) if is_missing_index_error(&e) => {
            if state.indices_built.load(Ordering::Acquire) {
                return Err(Error::Ipc(MISSING_INDEX_USER_MSG.to_string()));
            }
            build_indices_once(state).await?;
            f()?.await.map_err(|e2| {
                if is_missing_index_error(&e2) {
                    Error::Ipc(MISSING_INDEX_USER_MSG.to_string())
                } else {
                    e2
                }
            })
        }
        Err(e) => Err(e),
    }
}

/// How a ranked call gets its hits.
enum RankedSource {
    /// No cursor: the legacy single search of `num_results` hits.
    Legacy,
    /// A paged call's first page: one search of the pool.
    Fresh,
    /// A later page: the snapshot carried by the cursor.
    Snapshot(Vec<RankEntry>),
}

fn origins_shape(p: &Value) -> Value {
    match p["origins"].as_array() {
        Some(a) => {
            let mut v: Vec<String> = a
                .iter()
                .filter_map(|o| o.as_str().map(str::to_string))
                .collect();
            v.sort_unstable();
            v.dedup();
            json!(v)
        }
        None => Value::Null,
    }
}

/// The page assembly shared by both ranked reads. `rendered[i]` is `(value, window index)`;
/// `entries` is the full remaining snapshot, of which `window_len` leading entries were rendered.
#[allow(clippy::too_many_arguments)]
fn finish_ranked(
    method: &str,
    key: &str,
    tag: &str,
    shape: &str,
    rendered: Vec<(Value, usize)>,
    entries: &[RankEntry],
    window_len: usize,
    paged: bool,
    legacy: bool,
) -> Result<Value, Error> {
    let idx: Vec<usize> = rendered.iter().map(|(_, i)| *i).collect();
    let items: Vec<Value> = rendered.into_iter().map(|(v, _)| v).collect();
    let n = items.len();
    // A legacy call over-fetches (`origins` / belief filters) and keeps only `num_results` hits; a
    // continuation covers just those, never the over-fetched tail. A paged call's snapshot carries
    // as many of the top-ranked hits as fit in a quarter of the ceiling (the cursor is hex, over
    // 200 bytes per hit), so a small ceiling shortens the ranked set instead of failing the read.
    let full_to = if legacy {
        idx.last().map_or(0, |i| i + 1).min(entries.len())
    } else {
        entries.len()
    };
    let budget = crate::response_limits::response_max_bytes() / 4;
    // Where the snapshot of a cursor that continues from `from` ends. It is sized for that very
    // `from` (the entry after the last hit the page keeps), and always carries at least one entry
    // while a tail exists, so a cut page never ends the walk early.
    let to_for = |from: usize| -> usize {
        if legacy || from >= full_to {
            return full_to;
        }
        let t = trim_snapshot(from, full_to, budget, |t| {
            encode_cursor(tag, shape, ranked_pos(&entries[from..t])).len() + 16
        });
        t.max(from + 1)
    };
    let from_after = |k: usize| -> usize {
        if k < n {
            idx[k - 1] + 1
        } else {
            window_len
        }
    };
    let cursor_after = |k: usize| -> Option<Value> {
        let from = from_after(k);
        let to = to_for(from);
        let rest = &entries[from.min(to)..to];
        // A legacy (unpaged) call that is not cut has no next page.
        if rest.is_empty() || (legacy && k >= n) {
            None
        } else {
            Some(ranked_pos(rest))
        }
    };
    // The cursor of a cut page continues from at or after the first kept hit's successor, so its
    // size never passes the one probed here (a trimmed snapshot is reserved at the full budget).
    let cursor_cost = |pos| -> Result<usize, Error> {
        let len = cursor_overhead(method, tag, shape, pos)?;
        let probe_from = from_after(1.min(n));
        Ok(if !legacy && to_for(probe_from) < full_to {
            len.max(budget)
        } else {
            len
        })
    };
    let fit = if legacy {
        let whole = crate::read_guard::fit_prefix(method, &items, PAGE_KEYS_OVERHEAD)?;
        if whole.truncated {
            let o = PAGE_KEYS_OVERHEAD + cursor_cost(cursor_after(1.min(n)))?;
            crate::read_guard::fit_prefix(method, &items, o)?
        } else {
            whole
        }
    } else {
        let o = PAGE_KEYS_OVERHEAD + cursor_cost(cursor_after(1.min(n)))?;
        crate::read_guard::fit_prefix(method, &items, o)?
    };
    let k = fit.count;
    let next = if fit.truncated {
        let pos = cursor_after(k);
        if let Some(Value::Object(m)) = &pos {
            if m["r"].as_array().is_some_and(|r| r.len() > MAX_SNAPSHOT) {
                return Err(crate::read_guard::too_large(
                    method,
                    crate::response_limits::response_max_bytes(),
                    0,
                    "the ranked result is too large to continue; page it with cursor \"\" and a \
                     smaller num_results",
                ));
            }
        }
        pos
    } else {
        cursor_after(k)
    };
    let mut items = items;
    items.truncate(k);
    let mut out = serde_json::Map::new();
    out.insert(key.to_string(), Value::Array(items));
    out.insert("count".to_string(), json!(k));
    Ok(page_keys(
        Value::Object(out),
        paged,
        fit.truncated,
        next.map(|pos| encode_cursor(tag, shape, pos)),
    ))
}

/// `knowledge_find_entities` (ADR-1034). A paged walk ranks once, takes the top
/// [`RANKED_POOL`] hits and carries the remaining ranked uuids with their evidence in the cursor,
/// so every later page is the next slice of that one ranking: no re-ranking, no re-embedding, and
/// writes between pages cannot reorder, duplicate or skip a hit (a hit deleted meanwhile drops
/// out). `num_results` is the page size.
pub(super) async fn find_entities(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let p = &req.params;
    let query = p["query"].as_str().unwrap_or("").to_string();
    let group_ids = extract_optional_group_ids_preserve_empty(&p["group_ids"]);
    let paged = is_paged(p);
    let limit = parse_page_size(p, 10, paged)?;
    let cursor = parse_cursor_strict(p)?;
    // Optional kind filter (issue #615): omitted ⇒ all kinds (D2's read rule).
    let kind = optional_kind_param(&p["kind"])?;
    let min_similarity = optional_min_similarity_param(&p["min_similarity"])?;
    // Optional origin filter (issue #752, FR-014). Applied after fusion, so legacy reads
    // over-fetch like the belief filter and truncate afterwards.
    let origins = crate::origin::parse_origins_param(p)?;
    let include_episodes = parse_include_episodes(&p["include_episodes"])?;
    // Lean reads (issue #1033).
    let mentions_limit_given = !p["mentions_limit"].is_null();
    let mentions_limit = crate::lean_reads::parse_mentions_limit(&p["mentions_limit"])?;
    let episode_cap = if mentions_limit_given {
        mentions_limit
    } else {
        crate::origin_reads::ENTITY_EPISODE_CAP
    };
    let fields =
        crate::lean_reads::parse_fields(&p["fields"], crate::lean_reads::FIND_ENTITY_FIELDS)?;

    let shape = shape_of(
        FIND_ENTITIES_TAG,
        &json!({
            "query": query,
            "groups": group_ids.as_deref().map(sorted_set),
            "kind": kind,
            "min_similarity": min_similarity,
            "origins": origins_shape(p),
        }),
    );
    let source = match &cursor {
        Some(c) => RankedSource::Snapshot(parse_ranked_pos(&decode_cursor_strict(
            c,
            FIND_ENTITIES_TAG,
            &shape,
        )?)?),
        None if paged => RankedSource::Fresh,
        None => RankedSource::Legacy,
    };
    let legacy = matches!(source, RankedSource::Legacy);

    // 1. The ranked hits of this call (fresh search, or the snapshot's window).
    let (hits, entries, window_len): (Vec<crate::types::ScoredEntity>, Vec<RankEntry>, usize) =
        match source {
            RankedSource::Snapshot(entries) => {
                let window_len = entries.len().min(limit);
                let uuids: Vec<String> = entries[..window_len]
                    .iter()
                    .map(|e| e.uuid.clone())
                    .collect();
                let db = load_db(&state)?;
                let guard = state.write_lock.read().await;
                let rows = tokio::task::spawn_blocking(move || {
                    db.connect()?.get_entities_by_uuids(&uuids)
                })
                .await??;
                drop(guard);
                let mut by_uuid: HashMap<String, crate::types::EntityRow> =
                    rows.into_iter().map(|r| (r.uuid.clone(), r)).collect();
                let hits = entries[..window_len]
                    .iter()
                    .filter_map(|e| {
                        by_uuid
                            .remove(&e.uuid)
                            .map(|entity| crate::types::ScoredEntity {
                                entity,
                                search: crate::types::EntitySearchEvidence {
                                    rrf_score: e.rrf,
                                    text_match: e.text_match,
                                    bm25_score: e.bm25,
                                    name_similarity: e.a,
                                    summary_similarity: e.b,
                                },
                            })
                    })
                    .collect();
                (hits, entries, window_len)
            }
            _ => {
                let search_limit = if legacy {
                    if origins.is_some() {
                        limit.saturating_mul(BELIEF_OVERFETCH)
                    } else {
                        limit
                    }
                } else {
                    RANKED_POOL.max(limit)
                };
                let st = Arc::clone(&state);
                let (q, g, k) = (query.clone(), group_ids.clone(), kind.clone());
                let hits = with_index_retry(&state, || {
                    let db = load_db(&st)?;
                    let (q, g, k) = (q.clone(), g.clone(), k.clone());
                    let emb = Arc::clone(&st.embedder);
                    Ok(async move {
                        search::hybrid_entity_search_scored(
                            db,
                            emb,
                            &q,
                            g,
                            search_limit,
                            k,
                            min_similarity,
                        )
                        .await
                    })
                })
                .await?;
                let entries: Vec<RankEntry> = hits
                    .iter()
                    .map(|h| RankEntry {
                        uuid: h.entity.uuid.clone(),
                        rrf: h.search.rrf_score,
                        text_match: h.search.text_match,
                        bm25: h.search.bm25_score,
                        a: h.search.name_similarity,
                        b: h.search.summary_similarity,
                    })
                    .collect();
                let window_len = if legacy {
                    hits.len()
                } else {
                    hits.len().min(limit)
                };
                let mut hits = hits;
                hits.truncate(window_len);
                (hits, entries, window_len)
            }
        };

    // 2. Render the window: `support` (always) and the `origins` filter (opt-in).
    let db = load_db(&state)?;
    let guard = state.write_lock.read().await;
    let mut rendered =
        tokio::task::spawn_blocking(move || -> Result<Vec<(Value, String)>, Error> {
            let conn = db.connect()?;
            let uuids: Vec<String> = hits.iter().map(|e| e.entity.uuid.clone()).collect();
            let sup = crate::origin_reads::entity_support_with_episodes(
                &conn,
                &uuids,
                origins.as_deref(),
                chrono::Utc::now().timestamp_micros(),
                include_episodes,
                episode_cap,
            )?;
            let mut out = Vec::with_capacity(hits.len());
            for e in hits {
                let s = &sup[&e.entity.uuid];
                if origins.is_some() && !s.matches {
                    continue;
                }
                let mut v = serde_json::to_value(&e).unwrap_or(Value::Null);
                s.annotate(&mut v);
                s.annotate_provenance(&mut v);
                let v = match &fields {
                    Some(f) => crate::read_page::project(v, f),
                    None => v,
                };
                out.push((v, e.entity.uuid.clone()));
            }
            Ok(out)
        })
        .await??;
    drop(guard);
    if legacy {
        rendered.truncate(limit);
    }
    let pos_of: HashMap<&str, usize> = entries[..window_len.min(entries.len())]
        .iter()
        .enumerate()
        .map(|(i, e)| (e.uuid.as_str(), i))
        .collect();
    let rendered: Vec<(Value, usize)> = rendered
        .into_iter()
        .map(|(v, u)| {
            let i = pos_of.get(u.as_str()).copied().unwrap_or(0);
            (v, i)
        })
        .collect();
    finish_ranked(
        "knowledge_find_entities",
        "nodes",
        FIND_ENTITIES_TAG,
        &shape,
        rendered,
        &entries,
        window_len,
        paged,
        legacy,
    )
}

/// `knowledge_find_relationships` (ADR-1034): the same ranked-snapshot walk as
/// [`find_entities`], over facts.
pub(super) async fn find_relationships(
    req: &IpcRequest,
    state: Arc<AppState>,
) -> Result<Value, Error> {
    let p = &req.params;
    let query = p["query"].as_str().unwrap_or("").to_string();
    let group_ids = extract_optional_group_ids_preserve_empty(&p["group_ids"]);
    let paged = is_paged(p);
    let limit = parse_page_size(p, 10, paged)?;
    let cursor = parse_cursor_strict(p)?;
    let min_similarity = optional_min_similarity_param(&p["min_similarity"])?;
    let belief = parse_belief_query(p)?;
    let origins = crate::origin::parse_origins_param(p)?;
    // Lean reads (issue #1033): endpoint mentions are opt-in; this read never populates them, so
    // `include` returns the keys as `[]` (ADR-0012, #410).
    let include = crate::lean_reads::parse_include(&p["include"])?;
    let fields = crate::lean_reads::parse_fields(&p["fields"], crate::lean_reads::EDGE_FIELDS)?;
    crate::lean_reads::check_fields_vs_include(fields.as_deref(), include)?;

    let shape = shape_of(
        FIND_RELATIONSHIPS_TAG,
        &json!({
            "query": query,
            "groups": group_ids.as_deref().map(sorted_set),
            "min_similarity": min_similarity,
            "origins": origins_shape(p),
            "belief": belief_shape(p),
        }),
    );
    let source = match &cursor {
        Some(c) => RankedSource::Snapshot(parse_ranked_pos(&decode_cursor_strict(
            c,
            FIND_RELATIONSHIPS_TAG,
            &shape,
        )?)?),
        None if paged => RankedSource::Fresh,
        None => RankedSource::Legacy,
    };
    let legacy = matches!(source, RankedSource::Legacy);

    let (hits, entries, window_len): (Vec<crate::types::ScoredEdge>, Vec<RankEntry>, usize) =
        match source {
            RankedSource::Snapshot(entries) => {
                let window_len = entries.len().min(limit);
                let uuids: Vec<String> = entries[..window_len]
                    .iter()
                    .map(|e| e.uuid.clone())
                    .collect();
                let db = load_db(&state)?;
                let guard = state.write_lock.read().await;
                let rows = tokio::task::spawn_blocking(move || {
                    db.connect()?.get_relates_to_by_uuids(&uuids)
                })
                .await??;
                drop(guard);
                let mut by_uuid: HashMap<String, crate::types::RelatesToEdge> =
                    rows.into_iter().map(|r| (r.uuid.clone(), r)).collect();
                let hits = entries[..window_len]
                    .iter()
                    .filter_map(|e| {
                        by_uuid
                            .remove(&e.uuid)
                            .map(|edge| crate::types::ScoredEdge {
                                edge,
                                search: crate::types::EdgeSearchEvidence {
                                    rrf_score: e.rrf,
                                    text_match: e.text_match,
                                    bm25_score: e.bm25,
                                    fact_similarity: e.a,
                                },
                            })
                    })
                    .collect();
                (hits, entries, window_len)
            }
            _ => {
                // Belief and origin filtering happen after fusion, so a legacy read over-fetches
                // when either is on and truncates afterwards.
                let search_limit = if legacy {
                    if belief.as_ref().is_some_and(|b| b.filter) || origins.is_some() {
                        limit.saturating_mul(BELIEF_OVERFETCH)
                    } else {
                        limit
                    }
                } else {
                    RANKED_POOL.max(limit)
                };
                let st = Arc::clone(&state);
                let (q, g) = (query.clone(), group_ids.clone());
                let hits = with_index_retry(&state, || {
                    let db = load_db(&st)?;
                    let (q, g) = (q.clone(), g.clone());
                    let emb = Arc::clone(&st.embedder);
                    Ok(async move {
                        search::hybrid_edge_search_scored(
                            db,
                            emb,
                            &q,
                            g,
                            search_limit,
                            min_similarity,
                        )
                        .await
                    })
                })
                .await?;
                let entries: Vec<RankEntry> = hits
                    .iter()
                    .map(|h| RankEntry {
                        uuid: h.edge.uuid.clone(),
                        rrf: h.search.rrf_score,
                        text_match: h.search.text_match,
                        bm25: h.search.bm25_score,
                        a: h.search.fact_similarity,
                        b: None,
                    })
                    .collect();
                let window_len = if legacy {
                    hits.len()
                } else {
                    hits.len().min(limit)
                };
                let mut hits = hits;
                hits.truncate(window_len);
                (hits, entries, window_len)
            }
        };

    let db = load_db(&state)?;
    let support_as_of_us = belief
        .as_ref()
        .map_or_else(|| chrono::Utc::now().timestamp_micros(), |b| b.as_of_us);
    let guard = state.write_lock.read().await;
    let mut rendered =
        tokio::task::spawn_blocking(move || -> Result<Vec<(Value, String)>, Error> {
            let conn = db.connect()?;
            // `support` (always) and the `origins` filter (opt-in), from each edge's producing
            // episodes and its same-fact siblings (issue #752).
            let keys: Vec<crate::origin_reads::EdgeKey> = hits
                .iter()
                .map(|e| crate::origin_reads::EdgeKey {
                    uuid: e.edge.uuid.clone(),
                    group_id: e.edge.group_id.clone(),
                    source_uuid: e.edge.source_node_uuid.clone(),
                    target_uuid: e.edge.target_node_uuid.clone(),
                    name: e.edge.name.clone(),
                })
                .collect();
            let sup = crate::origin_reads::edge_support(
                &conn,
                &keys,
                origins.as_deref(),
                // Evaluate liveness at the belief query's instant when one is present, so `as_of` +
                // `origins` / `support` agree with the `belief` block; otherwise "now".
                support_as_of_us,
            )?;
            let hits: Vec<_> = if origins.is_some() {
                hits.into_iter()
                    .filter(|e| sup[&e.edge.uuid].matches)
                    .collect()
            } else {
                hits
            };
            let mut vals: Vec<Value> = match &belief {
                Some(q) => apply_belief(&conn, hits, |e| e.edge.uuid.as_str(), q)?,
                None => hits
                    .iter()
                    .map(|e| serde_json::to_value(e).unwrap_or(Value::Null))
                    .collect(),
            };
            for v in &mut vals {
                if let Some(s) = v["uuid"].as_str().and_then(|u| sup.get(u)) {
                    s.clone().annotate(v);
                }
            }
            let uuids: Vec<String> = vals
                .iter()
                .map(|v| v["uuid"].as_str().unwrap_or("").to_string())
                .collect();
            let shaped = crate::lean_reads::shape_edges(vals, include, fields.as_deref());
            Ok(shaped.into_iter().zip(uuids).collect())
        })
        .await??;
    drop(guard);
    if legacy {
        rendered.truncate(limit);
    }
    let pos_of: HashMap<&str, usize> = entries[..window_len.min(entries.len())]
        .iter()
        .enumerate()
        .map(|(i, e)| (e.uuid.as_str(), i))
        .collect();
    let rendered: Vec<(Value, usize)> = rendered
        .into_iter()
        .map(|(v, u)| (v, pos_of.get(u.as_str()).copied().unwrap_or(0)))
        .collect();
    finish_ranked(
        "knowledge_find_relationships",
        "edges",
        FIND_RELATIONSHIPS_TAG,
        &shape,
        rendered,
        &entries,
        window_len,
        paged,
        legacy,
    )
}

// ── knowledge_walk ───────────────────────────────────────────────────────────────────────────

/// `{"o":"walk","w":[[hop, packed uuid], ...]}`: the walk's remaining `(hop, edge)` pairs.
fn walk_pos(entries: &[(usize, String)]) -> Value {
    json!({
        "o": "walk",
        "w": entries
            .iter()
            .map(|(h, u)| json!([h, crate::read_page::pack_uuid(u)]))
            .collect::<Vec<_>>(),
    })
}

fn parse_walk_pos(pos: &Value) -> Result<Vec<(usize, String)>, Error> {
    let bad = || Error::InvalidCursor("malformed".to_string());
    if pos["o"].as_str() != Some("walk") {
        return Err(bad());
    }
    pos["w"]
        .as_array()
        .ok_or_else(bad)?
        .iter()
        .map(|v| {
            let a = v.as_array().ok_or_else(bad)?;
            let h = a.first().and_then(Value::as_u64).ok_or_else(bad)? as usize;
            let u = a
                .get(1)
                .and_then(Value::as_str)
                .and_then(crate::read_page::unpack_uuid)
                .ok_or_else(bad)?;
            Ok((h, u))
        })
        .collect()
}

/// `knowledge_walk` (ADR-1034). The traversal runs in Rust and cannot be limited in storage, so
/// every call runs it (the first page of a paged walk records the walk's flattened
/// `(hop, edge uuid)` order, in the walk's own deterministic order, as a snapshot in the cursor;
/// later pages re-run the walk and serve the next slice of *that* order, dropping an edge the
/// graph no longer produces and never adding a new one). A page's `hops` hold only that page's
/// edges (hop numbers preserved), and its `facts_text` covers those edges. A paged walk of more
/// than [`MAX_SNAPSHOT`] edges is refused: narrow `hops` or `group_ids`.
pub(super) async fn walk(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    use crate::walk as wk;
    let p = &req.params;
    let paged = is_paged(p);
    let page_size = parse_page_size(p, 100, paged)?;
    let cursor = parse_cursor_strict(p)?;
    let group_ids = extract_optional_group_ids(&p["group_ids"])
        .unwrap_or_else(|| vec![DEFAULT_GROUP_ID.to_string()]);
    // Pure param parsing and shape validation live in `walk::parse_request`, so a caller that
    // builds walk requests (lcg-eval graph-qa, #821) can check them with the same code.
    let wk::ParsedWalkRequest { start, mut plan } = wk::parse_request(p)?;
    let (mode, direction_mode) = (plan.mode, plan.direction_mode);
    // Lean reads (issue #1033): walk edges never carry endpoint mentions, so `include` is
    // validated and otherwise ignored (a walk reply never changes); `fields` projects each edge.
    crate::lean_reads::parse_include(&p["include"])?;
    let edge_fields =
        crate::lean_reads::parse_fields(&p["fields"], crate::lean_reads::WALK_EDGE_FIELDS)?;

    let shape = shape_of(
        WALK_TAG,
        &json!({
            "start": start,
            "groups": sorted_set(&group_ids),
            "hops": p["hops"],
            "mode": p["mode"],
            "direction_mode": p["direction_mode"],
            "answer_type": p["answer_type"],
            "query": p["query"],
        }),
    );
    let snapshot = match &cursor {
        Some(c) => Some(parse_walk_pos(&decode_cursor_strict(c, WALK_TAG, &shape)?)?),
        None => None,
    };
    let legacy = !paged;

    // Embed the hop phrases and the query (query-side instruction). An embedder failure is an
    // explicit error, never a walk over zero vectors.
    let mut hop_embs = Vec::with_capacity(plan.hops.len());
    for h in &plan.hops {
        hop_embs.push(state.embedder.embed(&h.phrase, EmbedRole::Query).await?);
    }
    let query_emb = match plan.query.as_deref() {
        Some(q) if plan.answer_type.is_some() => {
            Some(state.embedder.embed(q, EmbedRole::Query).await?)
        }
        _ => None,
    };
    let embeddings = wk::WalkEmbeddings {
        hops: hop_embs,
        query: query_emb,
    };

    // One effective ontology per walked group: `signature_mismatch` is checked against the
    // ontology of each edge's own group.
    let ontologies: std::collections::HashMap<String, Option<Arc<crate::ontology::Ontology>>> =
        group_ids
            .iter()
            .map(|g| (g.clone(), state.peek_or_load_ontology(g)))
            .collect();
    let db = load_db(&state)?;
    let guard = state.write_lock.read().await;
    let gids = group_ids.clone();
    let start_name = start.clone();
    let result = tokio::task::spawn_blocking(move || {
        let conn = db.connect()?;
        let starts = resolve_walk_start(&conn, &gids, &start_name)?;
        if starts.is_empty() {
            return Ok::<_, Error>(None);
        }
        plan.start = starts.iter().map(|e| e.uuid.clone()).collect();
        let graph = DbWalkGraph {
            conn: &conn,
            group_ids: gids,
        };
        let resolve = |gid: &str| ontologies.get(gid).and_then(|o| o.as_deref());
        let outcome = wk::run_with_ontologies(&graph, &resolve, &plan, &embeddings)?;
        Ok(Some((starts, outcome)))
    })
    .await??;
    drop(guard);

    let (starts, outcome) = match result {
        Some(r) => r,
        None => {
            return Ok(json!({
                "found": false,
                "start": start,
                "message": format!(
                    "start {start:?} did not resolve to any entity in group(s) {group_ids:?}"
                ),
                "start_entities": [],
                "start_entity_count": 0,
                "hops": [],
                "fallbacks": wk::WalkFallbacks::default(),
                "completion_hop_ran": false,
                "dead_end_at": null,
                "facts_text": "",
            }));
        }
    };
    let start_entities: Vec<Value> = starts
        .iter()
        .map(|e| {
            json!({
                "uuid": e.uuid,
                "name": e.name,
                "type": wk::primary_type(&e.labels),
                "group_id": e.group_id,
            })
        })
        .collect();

    // The walk's flattened edge order: (position of the hop in `outcome.hops`, edge index).
    let flat: Vec<(usize, usize)> = outcome
        .hops
        .iter()
        .enumerate()
        .flat_map(|(hi, h)| (0..h.edges.len()).map(move |ei| (hi, ei)))
        .collect();
    let flat_key = |&(hi, ei): &(usize, usize)| {
        (
            outcome.hops[hi].hop,
            outcome.hops[hi].edges[ei].uuid.clone(),
        )
    };
    // `entries`: the ordered `(hop, uuid)` list this walk serves from; `window`: the leading
    // `window_len` of them resolved to edges of this run (an entry the graph no longer produces
    // drops out), each with its index in `entries`.
    #[allow(clippy::type_complexity)]
    let (entries, window_len, window): (
        Vec<(usize, String)>,
        usize,
        Vec<((usize, usize), usize)>,
    ) = match snapshot {
        None => {
            let entries: Vec<(usize, String)> = flat.iter().map(flat_key).collect();
            if !legacy && entries.len() > MAX_SNAPSHOT {
                return Err(Error::Ipc(format!(
                        "the walk returns {} edges, more than a paged walk can carry ({MAX_SNAPSHOT}): \
                         narrow `hops` or `group_ids`",
                        entries.len()
                    )));
            }
            let window_len = if legacy {
                entries.len()
            } else {
                entries.len().min(page_size)
            };
            let window = (0..window_len).map(|i| (flat[i], i)).collect();
            (entries, window_len, window)
        }
        Some(entries) => {
            let at: HashMap<(usize, String), (usize, usize)> =
                flat.iter().map(|f| (flat_key(f), *f)).collect();
            let window_len = entries.len().min(page_size);
            let window = entries[..window_len]
                .iter()
                .enumerate()
                .filter_map(|(i, k)| at.get(k).map(|f| (*f, i)))
                .collect();
            (entries, window_len, window)
        }
    };

    let n = window.len();
    let envelope = |hops: Vec<Value>, facts_text: String| -> Value {
        json!({
            "found": true,
            "start": start,
            "group_ids": group_ids,
            "mode": mode,
            "direction_mode": direction_mode,
            "start_entity_count": start_entities.len(),
            "start_entities": start_entities,
            "hops": hops,
            "fallbacks": outcome.fallbacks,
            "completion_hop_ran": outcome.completion_hop_ran,
            "dead_end_at": outcome.dead_end_at,
            "facts_text": facts_text,
        })
    };
    let edge_value = |e: &wk::WalkEdge| -> Value {
        let v = serde_json::to_value(e).unwrap_or(Value::Null);
        match &edge_fields {
            Some(f) => crate::read_page::project(v, f),
            None => v,
        }
    };
    // The reply for the first `k` window edges. The unpaged, uncut reply is the walk verbatim.
    let reply = |k: usize| -> Value {
        if legacy && k == n {
            let hops: Vec<Value> = outcome
                .hops
                .iter()
                .map(|h| {
                    json!({
                        "hop": h.hop,
                        "completion": h.completion,
                        "candidate_count": h.candidate_count,
                        "count": h.edges.len(),
                        "edges": h.edges.iter().map(&edge_value).collect::<Vec<_>>(),
                    })
                })
                .collect();
            return envelope(hops, outcome.facts_text.clone());
        }
        // Regroup the kept edges by hop, keeping hop order.
        let mut kept: Vec<wk::WalkHop> = Vec::new();
        for ((hi, ei), _) in &window[..k] {
            let src = &outcome.hops[*hi];
            if kept.last().map(|h| h.hop) != Some(src.hop) {
                kept.push(wk::WalkHop {
                    hop: src.hop,
                    completion: src.completion,
                    candidate_count: src.candidate_count,
                    edges: Vec::new(),
                });
            }
            kept.last_mut()
                .expect("just pushed")
                .edges
                .push(src.edges[*ei].clone());
        }
        // A walk with no edges at all keeps its (empty) hop headers.
        if kept.is_empty() && flat.is_empty() {
            kept = outcome.hops.clone();
        }
        let hops: Vec<Value> = kept
            .iter()
            .map(|h| {
                json!({
                    "hop": h.hop,
                    "completion": h.completion,
                    "candidate_count": h.candidate_count,
                    "count": h.edges.len(),
                    "edges": h.edges.iter().map(&edge_value).collect::<Vec<_>>(),
                })
            })
            .collect();
        envelope(hops, wk::facts_text(&kept))
    };
    let cursor_after = |k: usize| -> Option<Value> {
        let from = if k < n {
            window[k - 1].1 + 1
        } else {
            window_len
        };
        let rest = &entries[from.min(entries.len())..];
        if rest.is_empty() || (legacy && k >= n) {
            None
        } else {
            Some(walk_pos(rest))
        }
    };
    let cursor_cost = |pos| cursor_overhead("knowledge_walk", WALK_TAG, &shape, pos);
    let fit = if legacy {
        let whole = crate::read_guard::fit_count("knowledge_walk", n, PAGE_KEYS_OVERHEAD, reply)?;
        if whole.truncated {
            let o = PAGE_KEYS_OVERHEAD + cursor_cost(cursor_after(1.min(n)))?;
            crate::read_guard::fit_count("knowledge_walk", n, o, reply)?
        } else {
            whole
        }
    } else {
        let o = PAGE_KEYS_OVERHEAD + cursor_cost(cursor_after(1.min(n)))?;
        crate::read_guard::fit_count("knowledge_walk", n, o, reply)?
    };
    let k = fit.count;
    let next = cursor_after(k);
    if fit.truncated {
        if let Some(Value::Object(m)) = &next {
            if m["w"].as_array().is_some_and(|w| w.len() > MAX_SNAPSHOT) {
                return Err(crate::read_guard::too_large(
                    "knowledge_walk",
                    crate::response_limits::response_max_bytes(),
                    0,
                    "the walk is too large to continue; page it with cursor \"\" and a smaller \
                     num_results, or narrow `hops` / `group_ids`",
                ));
            }
        }
    }
    Ok(page_keys(
        reply(k),
        paged,
        fit.truncated,
        next.map(|pos| encode_cursor(WALK_TAG, &shape, pos)),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cut legacy ranked read continues over the hits it was asked for, not the over-fetched
    /// tail (`origins` / belief filters over-fetch by `BELIEF_OVERFETCH`).
    #[tokio::test]
    async fn cut_legacy_ranked_continuation_excludes_the_overfetched_tail() {
        let entries: Vec<RankEntry> = (0..12)
            .map(|i| RankEntry {
                uuid: format!("00000000-0000-0000-0000-{i:012}"),
                rrf: 0.5,
                text_match: true,
                bm25: None,
                a: None,
                b: None,
            })
            .collect();
        // Asked for 4 hits; over-fetch rendered the survivors at ranks 0, 2, 5 and 7.
        let idx = [0usize, 2, 5, 7];
        let big = "x".repeat(1000);
        let rendered: Vec<(Value, usize)> = idx
            .iter()
            .map(|i| (json!({"uuid": entries[*i].uuid, "pad": big}), *i))
            .collect();
        let shape = "shape";
        // 16 MiB / 4096 = the 4 KiB ceiling: four 1000-byte items do not fit.
        let out = crate::response_limits::with_ceiling_divisor(4096, async {
            finish_ranked(
                "knowledge_find_entities",
                "nodes",
                FIND_ENTITIES_TAG,
                shape,
                rendered,
                &entries,
                entries.len(),
                false,
                true,
            )
        })
        .await
        .unwrap();
        assert_eq!(out["truncated"], json!(true), "{out}");
        let kept = out["count"].as_u64().unwrap() as usize;
        assert!(kept >= 1 && kept < idx.len(), "{out}");
        let cursor = out["next_cursor"].as_str().expect("a continuation");
        let pos = crate::read_page::decode_cursor_strict(cursor, FIND_ENTITIES_TAG, shape).unwrap();
        let rest = parse_ranked_pos(&pos).unwrap();
        // Everything after the last kept hit, up to the last hit that was asked for (rank 7).
        let expect: Vec<&str> = entries[idx[kept - 1] + 1..=7]
            .iter()
            .map(|e| e.uuid.as_str())
            .collect();
        assert_eq!(
            rest.iter().map(|e| e.uuid.as_str()).collect::<Vec<_>>(),
            expect
        );
    }

    /// A paged ranked read over a big pool under a small ceiling must not fail with a misleading
    /// "single item larger than the limit": the snapshot it carries is shortened to fit.
    #[tokio::test]
    async fn paged_ranked_snapshot_is_shortened_to_fit_a_small_ceiling() {
        let entries: Vec<RankEntry> = (0..500)
            .map(|i| RankEntry {
                uuid: format!("00000000-0000-0000-0000-{i:012}"),
                rrf: 0.031_25,
                text_match: true,
                bm25: Some(1.5),
                a: Some(0.5),
                b: Some(0.25),
            })
            .collect();
        let rendered = vec![(json!({"uuid": entries[0].uuid}), 0usize)];
        let shape = "shape";
        let ceiling = 4096;
        // 16 MiB / 4096 = the 4 KiB floor: the full 500-hit cursor (tens of KiB) cannot fit.
        let out = crate::response_limits::with_ceiling_divisor(4096, async {
            finish_ranked(
                "knowledge_find_entities",
                "nodes",
                FIND_ENTITIES_TAG,
                shape,
                rendered,
                &entries,
                1,
                true,
                false,
            )
        })
        .await
        .expect("a tiny item must not fail because the snapshot is large");
        assert_eq!(out["count"], json!(1), "{out}");
        let cursor = out["next_cursor"].as_str().expect("a continuation");
        assert!(
            cursor.len() <= ceiling / 4 + 16,
            "cursor is {} bytes",
            cursor.len()
        );
        let pos = crate::read_page::decode_cursor_strict(cursor, FIND_ENTITIES_TAG, shape).unwrap();
        let rest = parse_ranked_pos(&pos).unwrap();
        assert!(
            !rest.is_empty() && rest.len() < 499,
            "{} entries",
            rest.len()
        );
        // It is the head of the ranking: the next hits in order.
        assert_eq!(rest[0].uuid, entries[1].uuid);
    }
    fn rank_entries(n: usize) -> Vec<RankEntry> {
        (0..n)
            .map(|i| RankEntry {
                uuid: format!("00000000-0000-0000-0000-{i:012}"),
                rrf: 0.031_25,
                text_match: true,
                bm25: Some(1.5),
                a: Some(0.5),
                b: Some(0.25),
            })
            .collect()
    }

    /// A multi-hit page at the 4 KiB floor must always continue from the first hit it did not
    /// render, cut or not: the snapshot trim is sized for that position, never for the first
    /// hit's, so the cursor can neither be `null` early nor skip hits.
    #[tokio::test]
    async fn paged_ranked_small_ceiling_cursor_continues_after_every_rendered_hit() {
        let entries = rank_entries(500);
        let shape = "shape";
        // (rendered hits, bytes of padding per hit): a cut page, then an uncut one.
        for (window, pad) in [(20usize, 300usize), (8, 10)] {
            let rendered: Vec<(Value, usize)> = (0..window)
                .map(|i| (json!({"uuid": entries[i].uuid, "pad": "x".repeat(pad)}), i))
                .collect();
            let out = crate::response_limits::with_ceiling_divisor(4096, async {
                finish_ranked(
                    "knowledge_find_entities",
                    "nodes",
                    FIND_ENTITIES_TAG,
                    shape,
                    rendered,
                    &entries,
                    window,
                    true,
                    false,
                )
            })
            .await
            .expect("a page of small hits fits");
            let k = out["count"].as_u64().unwrap() as usize;
            assert!(k >= 1 && k <= window, "{out}");
            assert_eq!(
                out["truncated"] == json!(true),
                k < window,
                "truncated iff cut: {out}"
            );
            if pad == 300 {
                assert!(k < window, "the ceiling should cut this page");
            }
            let cursor = out["next_cursor"]
                .as_str()
                .unwrap_or_else(|| panic!("a tail exists, so the cursor must too: {out}"));
            assert!(serde_json::to_string(&out).unwrap().len() <= 4096);
            let pos =
                crate::read_page::decode_cursor_strict(cursor, FIND_ENTITIES_TAG, shape).unwrap();
            let rest = parse_ranked_pos(&pos).unwrap();
            assert!(!rest.is_empty());
            assert_eq!(
                rest[0].uuid, entries[k].uuid,
                "continues at the first unrendered hit"
            );
        }
    }
}
