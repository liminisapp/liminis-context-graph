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
    NODES_BY_GROUP_TAG, RELATIONSHIPS_TAG,
};

/// Bytes allowed for the fixed keys of a page (`count`, `next_cursor`, `truncated`).
const PAGE_KEYS_OVERHEAD: usize = 96;

/// Assembles `{<key>: items, count, ...extra}` and applies the reply-size guard.
///
/// `cursor_after(k)` is the cursor position that continues after the first `k` items of this
/// page (`k == items.len()` is the position after the whole page, `None` when nothing follows).
/// `paged` is true when the request carried `cursor` or `fields`: only then, or when the guard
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
/// Unpaged calls (no `cursor`, no `fields`) keep the legacy `uuid DESC` order and `num_results`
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
    let (order, after) = match &cursor {
        Some(c) => {
            let (o, a) = parse_edge_pos(&decode_cursor_strict(c, RELATIONSHIPS_TAG, &shape)?)?;
            (o, Some(a))
        }
        None if paged => (EdgeOrder::CreatedAsc, None),
        None => (EdgeOrder::UuidDesc, None),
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

/// Page size of a group read: `num_results` when given, else the default for a paged call, else
/// unlimited (the unpaged call that returns the whole group).
fn group_read_limit(p: &Value, paged: bool) -> Result<Option<usize>, Error> {
    if p["num_results"].is_null() && !paged {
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
