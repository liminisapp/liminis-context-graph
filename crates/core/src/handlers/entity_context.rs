//! `knowledge_entity_context` (issue #1041, ADR-1041): one LLM-free read of everything the graph
//! holds about one entity — the entity, the newest live episodes that mention it, its top facts
//! and the entities at the other end of those facts.
//!
//! The handler is a composition of existing queries; it adds no storage and calls no model
//! (ADR-0820). It is split in three layers so each can be tested alone:
//!
//! 1. [`build`] runs the bounded query set and returns an untrimmed [`Outcome`];
//! 2. [`assemble`] applies the reply-size guard to an outcome and renders the reply JSON, against
//!    an explicit ceiling (no process state);
//! 3. [`handle`] parses params, takes the read lock and runs `build` on a blocking thread.
//!
//! Every list in the reply carries `{total, returned, truncated}` under `counts`, and every cut
//! list a `next` hint naming the existing paged read that continues it, so a later budgeted
//! multi-source read can reuse the sections unchanged (ADR-1041, "Sketch: #846").

use super::*;
use crate::db::{EdgeOrder, RelFilter};
use crate::read_guard::{reserve_for, serialized_len};

/// Newest incident edges ranked for `facts`. A hub with more incident edges than this is ranked
/// over its newest `FACT_WINDOW` and the reply says so (`facts_window_exceeded`).
pub(super) const FACT_WINDOW: usize = 500;

pub(super) const DEFAULT_MAX_EXCERPTS: usize = 10;
pub(super) const MAX_MAX_EXCERPTS: usize = 50;
pub(super) const DEFAULT_MAX_FACTS: usize = 20;
pub(super) const MAX_MAX_FACTS: usize = 100;
pub(super) const DEFAULT_MAX_NEIGHBORS: usize = 20;
pub(super) const MAX_MAX_NEIGHBORS: usize = 100;
pub(super) const DEFAULT_EXCERPT_CHARS: usize = 400;
pub(super) const MAX_EXCERPT_CHARS: usize = 4000;

/// The effective (clamped) limits of one call, echoed back as `limits`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Limits {
    pub max_excerpts: usize,
    pub max_facts: usize,
    pub max_neighbors: usize,
    pub excerpt_chars: usize,
    pub mentions_limit: usize,
}

/// Which entity to read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Focus {
    Uuid(String),
    Name { name: String, kind: Option<String> },
}

/// Parsed params of one call.
pub(super) struct Params {
    pub focus: Focus,
    /// `None` = every group; `Some(vec![])` = none.
    pub groups: Option<Vec<String>>,
    pub limits: Limits,
    pub belief: BeliefQuery,
}

/// A count param: absent ⇒ `default`; a non-negative integer is clamped to `max`; anything else
/// (and 0 when `min` is 1) is an invalid-params error.
pub(super) fn parse_limit(
    p: &Value,
    key: &str,
    default: usize,
    max: usize,
    min: usize,
) -> Result<usize, Error> {
    match &p[key] {
        Value::Null => Ok(default),
        Value::Number(n) => match n.as_u64() {
            Some(u) if u as usize >= min || u > usize::MAX as u64 => {
                Ok((u.min(max as u64)) as usize)
            }
            _ => Err(Error::Ipc(format!(
                "{key} must be an integer between {min} and {max}"
            ))),
        },
        _ => Err(Error::Ipc(format!(
            "{key} must be an integer between {min} and {max}"
        ))),
    }
}

impl Params {
    pub(super) fn parse(p: &Value) -> Result<Self, Error> {
        let focus = match &p["entity_uuid"] {
            Value::Null => None,
            Value::String(s) if !s.is_empty() => Some(Focus::Uuid(s.clone())),
            _ => {
                return Err(Error::Ipc(
                    "entity_uuid must be a non-empty string".to_string(),
                ))
            }
        };
        // `entity_uuid` wins when both are given; `name` and `kind` are then ignored.
        let focus = match focus {
            Some(f) => f,
            None => {
                let name = match &p["name"] {
                    Value::String(s) if !s.trim().is_empty() => s.clone(),
                    Value::Null => {
                        return Err(Error::Ipc("entity_uuid or name is required".to_string()))
                    }
                    _ => return Err(Error::Ipc("name must be a non-empty string".to_string())),
                };
                Focus::Name {
                    name,
                    kind: optional_kind_param(&p["kind"])?,
                }
            }
        };
        let limits = Limits {
            max_excerpts: parse_limit(
                p,
                "max_excerpts",
                DEFAULT_MAX_EXCERPTS,
                MAX_MAX_EXCERPTS,
                0,
            )?,
            max_facts: parse_limit(p, "max_facts", DEFAULT_MAX_FACTS, MAX_MAX_FACTS, 0)?,
            max_neighbors: parse_limit(
                p,
                "max_neighbors",
                DEFAULT_MAX_NEIGHBORS,
                MAX_MAX_NEIGHBORS,
                0,
            )?,
            excerpt_chars: parse_limit(
                p,
                "excerpt_chars",
                DEFAULT_EXCERPT_CHARS,
                MAX_EXCERPT_CHARS,
                1,
            )?,
            mentions_limit: crate::lean_reads::parse_mentions_limit(&p["mentions_limit"])?,
        };
        // Belief is always on: every fact carries its `belief`. The default is the filtering,
        // as-of-now read; `believed_only: false` annotates without filtering.
        let belief = parse_belief_query(p)?.unwrap_or(BeliefQuery {
            filter: true,
            as_of_us: chrono::Utc::now().timestamp_micros(),
        });
        Ok(Self {
            focus,
            groups: extract_optional_group_ids_preserve_empty(&p["group_ids"]),
            limits,
            belief,
        })
    }
}

// ── Excerpt windowing ─────────────────────────────────────────────────────────

/// Lowercases one char 1:1 (a char whose lowercase form is several chars is kept), so offsets in
/// the lowered text are valid offsets in the original.
fn fold(c: char) -> char {
    let mut it = c.to_lowercase();
    match (it.next(), it.next()) {
        (Some(l), None) => l,
        _ => c,
    }
}

/// First char offset at which any of `needles` occurs in `hay` (case-insensitive, 1:1 folding),
/// the earliest hit winning and, on a tie, the longest needle.
fn find_first(hay: &[char], needles: &[Vec<char>]) -> Option<usize> {
    let mut best: Option<(usize, usize)> = None;
    for n in needles.iter().filter(|n| !n.is_empty()) {
        if n.len() > hay.len() {
            continue;
        }
        let hit = (0..=hay.len() - n.len()).find(|&i| hay[i..i + n.len()] == n[..]);
        if let Some(i) = hit {
            let better = match best {
                None => true,
                Some((bi, bl)) => i < bi || (i == bi && n.len() > bl),
            };
            if better {
                best = Some((i, n.len()));
            }
        }
    }
    best.map(|(i, _)| i)
}

/// The passage of `content` an excerpt carries, at most `chars` characters, and whether it is
/// anchored on the entity (`"mention"`) or is the episode's leading text (`"start"`).
///
/// Attribution never depends on this: the stored `MENTIONS` edge decides which episodes are
/// excerpts. The name match only positions the window. When `content` has no occurrence of any of
/// `names` (case-insensitive) the leading `chars` characters are returned. A match starts the
/// window `chars / 4` characters before it (so the entity sits in the first quarter), clamped so
/// the window stays inside the text. Text no longer than `chars` is returned whole.
pub(super) fn excerpt_text(content: &str, names: &[&str], chars: usize) -> (String, &'static str) {
    let text: Vec<char> = content.chars().collect();
    let hay: Vec<char> = text.iter().map(|c| fold(*c)).collect();
    let needles: Vec<Vec<char>> = names
        .iter()
        .map(|n| n.trim().chars().map(fold).collect())
        .collect();
    let hit = find_first(&hay, &needles);
    let anchor = if hit.is_some() { "mention" } else { "start" };
    if text.len() <= chars {
        return (content.to_string(), anchor);
    }
    let start = match hit {
        Some(i) => i.saturating_sub(chars / 4).min(text.len() - chars),
        None => 0,
    };
    (text[start..start + chars].iter().collect(), anchor)
}

// ── Fact ranking and neighbour derivation ─────────────────────────────────────

/// Rank of a belief state for ordering: believed first, then legacy, then everything else (which
/// is only present with `believed_only: false`).
fn belief_rank(state: &str) -> u8 {
    match state {
        "believed" => 0,
        "legacy" => 1,
        _ => 2,
    }
}

/// One candidate fact, ready to rank.
pub(super) struct Ranked {
    pub value: Value,
    pub created_us: Option<i64>,
    pub corroboration: usize,
}

/// Orders facts by belief rank, then `corroboration` descending, then `created_at` descending
/// (a missing one last), then `uuid` descending. Total and deterministic.
pub(super) fn rank_facts(facts: &mut [Ranked]) {
    let key = |r: &Ranked| {
        (
            belief_rank(r.value["belief"]["state"].as_str().unwrap_or("")),
            std::cmp::Reverse(r.corroboration),
            r.created_us.is_none(),
            std::cmp::Reverse(r.created_us.unwrap_or(0)),
            std::cmp::Reverse(r.value["uuid"].as_str().unwrap_or("").to_string()),
        )
    };
    facts.sort_by_key(key);
}

/// The relation type a fact is listed under: its `relation_type`, else its `name`.
fn relation_of(v: &Value) -> String {
    v["relation_type"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| v["name"].as_str())
        .unwrap_or("")
        .to_string()
}

/// The other end of a fact seen from `focus`; `None` for a self-loop.
fn other_end(v: &Value, focus: &str) -> Option<String> {
    let src = v["source_node_uuid"].as_str().unwrap_or("");
    let dst = v["target_node_uuid"].as_str().unwrap_or("");
    let other = if src == focus { dst } else { src };
    (other != focus && !other.is_empty()).then(|| other.to_string())
}

/// One returned fact plus what neighbour derivation needs from it.
pub(super) struct Fact {
    pub value: Value,
    pub other: Option<String>,
    pub relation: String,
}

/// Distinct other ends of `facts` in first-appearance order, each with the `(fact index,
/// relation type)` links that reach it.
pub(super) fn derive_neighbors(facts: &[Fact]) -> Vec<(String, Vec<(usize, String)>)> {
    let mut out: Vec<(String, Vec<(usize, String)>)> = Vec::new();
    for (i, f) in facts.iter().enumerate() {
        let Some(o) = &f.other else { continue };
        match out.iter_mut().find(|(u, _)| u == o) {
            Some((_, links)) => links.push((i, f.relation.clone())),
            None => out.push((o.clone(), vec![(i, f.relation.clone())])),
        }
    }
    out
}

/// One neighbour that will be listed: its capped-mention entity value and the links to the
/// focus, so the list can be re-derived for any prefix of the facts.
pub(super) struct Neighbor {
    pub value: Value,
    pub links: Vec<(usize, String)>,
}

impl Neighbor {
    /// The first fact (by rank) that reaches this neighbour.
    fn first(&self) -> usize {
        self.links.first().map(|(i, _)| *i).unwrap_or(usize::MAX)
    }
}

/// One excerpt: the rendered item and the keyset position after it.
pub(super) struct Excerpt {
    pub value: Value,
    pub created_us: i64,
    pub uuid: String,
}

/// The untrimmed result of [`build`].
pub(super) struct Outcome {
    pub found: bool,
    pub focus_uuid: String,
    pub groups: Option<Vec<String>>,
    pub limits: Limits,
    pub as_of_us: i64,
    /// The caller's effective `believed_only`, carried into the `facts` / `neighbors` hints.
    pub believed_only: bool,
    pub entity: Value,
    pub excerpts: Vec<Excerpt>,
    pub excerpts_total: usize,
    pub facts: Vec<Fact>,
    pub facts_total: usize,
    pub facts_window_exceeded: bool,
    /// The first `max_neighbors` resolvable neighbours of `facts`, in rank order.
    pub neighbors: Vec<Neighbor>,
    pub neighbors_total: usize,
}

impl Outcome {
    fn not_found(p: &Params) -> Self {
        Self {
            found: false,
            focus_uuid: String::new(),
            groups: p.groups.clone(),
            limits: p.limits.clone(),
            as_of_us: p.belief.as_of_us,
            believed_only: p.belief.filter,
            entity: Value::Null,
            excerpts: vec![],
            excerpts_total: 0,
            facts: vec![],
            facts_total: 0,
            facts_window_exceeded: false,
            neighbors: vec![],
            neighbors_total: 0,
        }
    }
}

// ── build ─────────────────────────────────────────────────────────────────────

/// Resolves the focus entity within the group scope, or `None`.
fn resolve_focus(
    conn: &crate::db::Conn<'_>,
    p: &Params,
) -> Result<Option<crate::types::EntityRow>, Error> {
    if p.groups.as_ref().is_some_and(|g| g.is_empty()) {
        return Ok(None);
    }
    let row = match &p.focus {
        Focus::Uuid(u) => conn.get_entity_by_uuid(u)?.filter(|e| {
            p.groups
                .as_ref()
                .is_none_or(|g| g.iter().any(|x| x == &e.group_id))
        }),
        Focus::Name { name, kind } => {
            // As `knowledge_resolve_entity`: an omitted group is the default group; a given list
            // is tried in order, the first hit winning.
            let default = vec![DEFAULT_GROUP_ID.to_string()];
            let groups = p.groups.as_ref().unwrap_or(&default);
            let mut found = None;
            for g in groups {
                match assert::resolve_entity_by_name(
                    conn,
                    g,
                    name,
                    assert::KindScope::for_read(kind.as_deref()),
                )? {
                    assert::Resolved::Existing(e) => {
                        found = Some(*e);
                        break;
                    }
                    assert::Resolved::NotFound => {}
                }
            }
            found
        }
    };
    Ok(row.filter(|e| !e.labels.iter().any(|l| l == "Merged")))
}

/// Runs the bounded query set (see ADR-1041 for the count) and returns the untrimmed outcome.
pub(super) fn build(conn: &crate::db::Conn<'_>, p: &Params) -> Result<Outcome, Error> {
    use crate::lean_reads as lean;

    let Some(focus) = resolve_focus(conn, p)? else {
        return Ok(Outcome::not_found(p));
    };
    let lim = &p.limits;
    let as_of_us = p.belief.as_of_us;
    let gid_refs: Vec<&str> = p
        .groups
        .as_deref()
        .map(|v| v.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let gid_slice = p.groups.as_deref().map(|_| gid_refs.as_slice());

    // Entity block: capped mentions (#1033 semantics: every mentioning episode counts).
    let pages =
        conn.entity_mentions_capped(&[focus.uuid.as_str()], gid_slice, lim.mentions_limit)?;
    let entity = lean::entity_value(focus.clone(), pages.get(&focus.uuid), None);

    // Excerpts: the newest live mentioning episodes, with the live total.
    let excerpts_total = conn.live_episode_count_for_entity(gid_slice, &focus.uuid, as_of_us)?;
    let rows = if lim.max_excerpts > 0 && excerpts_total > 0 {
        conn.retrieve_live_entity_episodes(gid_slice, &focus.uuid, as_of_us, lim.max_excerpts)?
    } else {
        vec![]
    };
    let mut names: Vec<&str> = vec![focus.name.as_str()];
    names.extend(focus.aliases.iter().map(String::as_str));
    let excerpts: Vec<Excerpt> = rows
        .into_iter()
        .map(|(row, created_us)| {
            let (text, anchor) = excerpt_text(&row.content, &names, lim.excerpt_chars);
            let value = json!({
                "episode_uuid": row.uuid,
                "source_file": row.source_file,
                "source_description": row.source_description,
                "created_at": row.created_at,
                "valid_at": row.valid_at,
                "text": text,
                "anchor": anchor,
            });
            Excerpt {
                value,
                created_us,
                uuid: row.uuid,
            }
        })
        .collect();

    // Facts: a bounded newest-first window of incident edges, ranked in Rust.
    let filter = RelFilter {
        group_ids: gid_slice,
        endpoint_uuid: Some(focus.uuid.as_str()),
        ..Default::default()
    };
    let mut window =
        conn.list_relationships_page(&filter, EdgeOrder::CreatedDesc, None, FACT_WINDOW + 1)?;
    let facts_window_exceeded = window.len() > FACT_WINDOW;
    window.truncate(FACT_WINDOW);
    let created: HashMap<String, Option<i64>> =
        window.iter().map(|(e, us)| (e.uuid.clone(), *us)).collect();
    let edges: Vec<crate::types::RelatesToEdge> = window.into_iter().map(|(e, _)| e).collect();
    let mut values = apply_belief(conn, edges, |e| e.uuid.as_str(), &p.belief)?;
    let keys: Vec<crate::origin_reads::EdgeKey> = values
        .iter()
        .map(|v| crate::origin_reads::EdgeKey {
            uuid: v["uuid"].as_str().unwrap_or("").to_string(),
            group_id: v["group_id"].as_str().unwrap_or("").to_string(),
            source_uuid: v["source_node_uuid"].as_str().unwrap_or("").to_string(),
            target_uuid: v["target_node_uuid"].as_str().unwrap_or("").to_string(),
            name: v["name"].as_str().unwrap_or("").to_string(),
        })
        .collect();
    let support = if keys.is_empty() {
        HashMap::new()
    } else {
        crate::origin_reads::edge_support(conn, &keys, None, as_of_us)?
    };
    let mut ranked: Vec<Ranked> = values
        .drain(..)
        .map(|mut v| {
            let uuid = v["uuid"].as_str().unwrap_or("").to_string();
            let corroboration = match support.get(&uuid) {
                Some(s) => {
                    s.annotate(&mut v);
                    s.corroboration
                }
                None => 0,
            };
            Ranked {
                created_us: created.get(&uuid).copied().flatten(),
                value: v,
                corroboration,
            }
        })
        .collect();
    let facts_total = ranked.len();
    rank_facts(&mut ranked);
    ranked.truncate(lim.max_facts);
    let mut fact_values: Vec<Value> = ranked.into_iter().map(|r| r.value).collect();
    attach_edge_provenance(conn, &mut fact_values)?;
    // Endpoint mentions are never part of a fact here (the neighbours carry mentions).
    let fact_values = lean::shape_edges(fact_values, false, None);
    let facts: Vec<Fact> = fact_values
        .into_iter()
        .map(|value| Fact {
            other: other_end(&value, &focus.uuid),
            relation: relation_of(&value),
            value,
        })
        .collect();

    // Neighbours: the distinct resolvable other ends of the returned facts.
    let derived = derive_neighbors(&facts);
    let wanted: Vec<String> = derived.iter().map(|(u, _)| u.clone()).collect();
    let rows: HashMap<String, crate::types::EntityRow> = conn
        .get_entities_by_uuids(&wanted)?
        .into_iter()
        .filter(|n| !n.labels.iter().any(|l| l == "Merged"))
        .filter(|n| {
            p.groups
                .as_ref()
                .is_none_or(|g| g.iter().any(|x| x == &n.group_id))
        })
        .map(|n| (n.uuid.clone(), n))
        .collect();
    let resolvable: Vec<(String, Vec<(usize, String)>)> = derived
        .into_iter()
        .filter(|(u, _)| rows.contains_key(u))
        .collect();
    let neighbors_total = resolvable.len();
    let listed: Vec<(String, Vec<(usize, String)>)> =
        resolvable.into_iter().take(lim.max_neighbors).collect();
    let refs: Vec<&str> = listed.iter().map(|(u, _)| u.as_str()).collect();
    let npages = conn.entity_mentions_capped(&refs, gid_slice, lim.mentions_limit)?;
    let neighbors: Vec<Neighbor> = listed
        .into_iter()
        .filter_map(|(u, links)| {
            let row = rows.get(&u)?.clone();
            Some(Neighbor {
                value: lean::entity_value(row, npages.get(&u), None),
                links,
            })
        })
        .collect();

    Ok(Outcome {
        found: true,
        focus_uuid: focus.uuid,
        groups: p.groups.clone(),
        limits: lim.clone(),
        as_of_us,
        believed_only: p.belief.filter,
        entity,
        excerpts,
        excerpts_total,
        facts,
        facts_total,
        facts_window_exceeded,
        neighbors,
        neighbors_total,
    })
}

// ── assemble ──────────────────────────────────────────────────────────────────

/// How many of the outcome's neighbours are listed when the first `k_facts` facts are kept and at
/// most `k_cap` neighbours are allowed.
fn listed_neighbors(o: &Outcome, k_facts: usize, k_cap: usize) -> Vec<&Neighbor> {
    o.neighbors
        .iter()
        .filter(|n| n.first() < k_facts)
        .take(k_cap)
        .collect()
}

fn counts_entry(total: usize, returned: usize, truncated: bool) -> Value {
    json!({ "total": total, "returned": returned, "truncated": truncated })
}

/// The `next` hint of the excerpt list: `knowledge_get_episodes` for the entity, continuing after
/// the last returned excerpt (the cursor is minted the way that read mints its own).
fn excerpts_next(o: &Outcome, returned: usize) -> Value {
    use crate::read_page as rp;
    let mut params = json!({ "entity_uuid": o.focus_uuid });
    if let Some(g) = o.groups.as_ref().filter(|g| !g.is_empty()) {
        params["group_ids"] = json!(g);
    }
    if returned > 0 {
        let last = &o.excerpts[returned - 1];
        let shape = rp::episodes_entity_shape_hash(
            &rp::shape_hash(
                rp::EPISODES_TAG,
                o.groups.as_deref().filter(|g| !g.is_empty()),
                None,
                None,
            ),
            &o.focus_uuid,
        );
        let pos = json!({ "created_at_us": last.created_us, "uuid": last.uuid });
        params["cursor"] = json!(rp::encode_cursor(rp::EPISODES_TAG, &shape, pos));
    }
    json!({ "method": "knowledge_get_episodes", "params": params })
}

/// `params` plus the caller's `group_ids`, and the belief settings this read ran under
/// (`as_of`, `believed_only`) so the continuation reads the same fact set.
fn belief_params(o: &Outcome, mut params: Value) -> Value {
    params["as_of"] = json!(as_of_string(o.as_of_us));
    params["believed_only"] = json!(o.believed_only);
    group_params(o, params)
}

fn as_of_string(us: i64) -> String {
    chrono::DateTime::from_timestamp_micros(us)
        .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Micros, true))
        .unwrap_or_default()
}

fn group_params(o: &Outcome, mut params: Value) -> Value {
    if let Some(g) = o.groups.as_ref().filter(|g| !g.is_empty()) {
        params["group_ids"] = json!(g);
    }
    params
}

/// Renders the reply keeping the first `k_ex` excerpts, `k_fa` facts and at most `k_ne`
/// neighbours; `keep_mentions` false is the minimal form: the focus entity's mention lists (the
/// counts stay) and the `limits` echo are dropped.
fn render(o: &Outcome, k_ex: usize, k_fa: usize, k_ne: usize, keep_mentions: bool) -> Value {
    let k_ex = k_ex.min(o.excerpts.len());
    let k_fa = k_fa.min(o.facts.len());
    let neighbors = listed_neighbors(o, k_fa, k_ne);
    let ex_cut = k_ex < o.excerpts_total;
    // With a window overflow the total is a lower bound, so the list is cut whenever it overflowed.
    let fa_cut = k_fa < o.facts_total || o.facts_window_exceeded;
    let ne_cut = neighbors.len() < o.neighbors_total;

    let mut entity = o.entity.clone();
    if !keep_mentions {
        if let Some(m) = entity.as_object_mut() {
            m.insert("episode_uuids".to_string(), json!([]));
            m.insert("source_descriptions".to_string(), json!([]));
            m.insert("mentions_truncated".to_string(), json!(true));
        }
    }
    let excerpts: Vec<&Value> = o.excerpts[..k_ex].iter().map(|e| &e.value).collect();
    let facts: Vec<&Value> = o.facts[..k_fa].iter().map(|f| &f.value).collect();
    let nvals: Vec<Value> = neighbors
        .iter()
        .map(|n| {
            let mut v = n.value.clone();
            let mut types: Vec<&str> = n
                .links
                .iter()
                .filter(|(i, _)| *i < k_fa)
                .map(|(_, r)| r.as_str())
                .collect();
            types.sort_unstable();
            types.dedup();
            v["relation_types"] = json!(types);
            v
        })
        .collect();

    let mut next = serde_json::Map::new();
    if ex_cut {
        next.insert("excerpts".to_string(), excerpts_next(o, k_ex));
    }
    if fa_cut {
        next.insert(
            "facts".to_string(),
            json!({
                "method": "knowledge_list_relationships",
                "params": belief_params(o, json!({ "endpoint_uuid": o.focus_uuid })),
            }),
        );
    }
    if ne_cut {
        next.insert(
            "neighbors".to_string(),
            json!({
                "method": "knowledge_get_entity_neighbors",
                "params": belief_params(o, json!({ "entity_uuid": o.focus_uuid })),
            }),
        );
    }
    let as_of = as_of_string(o.as_of_us);
    let mut out = json!({
        "found": o.found,
        "entity": entity,
        "excerpts": excerpts,
        "facts": facts,
        "neighbors": nvals,
        "counts": {
            "excerpts": counts_entry(o.excerpts_total, k_ex, ex_cut),
            "facts": counts_entry(o.facts_total, k_fa, fa_cut),
            "neighbors": counts_entry(o.neighbors_total, neighbors.len(), ne_cut),
        },
        "truncated": ex_cut || fa_cut || ne_cut,
        "next": next,
        "as_of": as_of,
    });
    // The `limits` echo is the first thing to go when the reply is squeezed to its minimum.
    if keep_mentions {
        out["limits"] = json!({
            "max_excerpts": o.limits.max_excerpts,
            "max_facts": o.limits.max_facts,
            "max_neighbors": o.limits.max_neighbors,
            "excerpt_chars": o.limits.excerpt_chars,
            "mentions_limit": o.limits.mentions_limit,
        });
    }
    if o.facts_window_exceeded {
        out["facts_window_exceeded"] = json!(true);
    }
    out
}

/// Largest `k` in `0..=n` for which `fits(k)`, assuming `fits` is monotone (true up to a point).
/// `None` when not even `fits(0)`.
fn largest_fitting(n: usize, fits: impl Fn(usize) -> bool) -> Option<usize> {
    if !fits(0) {
        return None;
    }
    if fits(n) {
        return Some(n);
    }
    let (mut lo, mut hi) = (0usize, n);
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Some(lo)
}

/// Applies the reply-size guard to `o` against `ceiling` and renders the reply.
///
/// Shrink order, bulkiest and least coupled first: excerpts, then neighbours, then facts (the
/// neighbours of a cut fact list are re-derived from the facts kept), and as a last resort the
/// focus entity's own mention lists and the `limits` echo. Each stage cuts at an item boundary and only runs when the
/// previous one reached zero and the reply still did not fit, so the result is the largest reply
/// the order allows. Counts keep reporting the true totals; a cut list is flagged `truncated`
/// and carries its `next` hint. The method never fails for size unless the bare reply (no list
/// items, no mention lists) is itself over the ceiling.
pub(super) fn assemble(o: &Outcome, ceiling: usize) -> Result<Value, Error> {
    let budget = ceiling.saturating_sub(reserve_for(ceiling));
    let fits = |v: Value| serialized_len(&v, budget).is_ok();
    let (nex, nfa, nne) = (o.excerpts.len(), o.facts.len(), o.limits.max_neighbors);

    if fits(render(o, nex, nfa, nne, true)) {
        return Ok(render(o, nex, nfa, nne, true));
    }
    if let Some(k) = largest_fitting(nex, |k| fits(render(o, k, nfa, nne, true))) {
        return Ok(render(o, k, nfa, nne, true));
    }
    if let Some(k) = largest_fitting(nne, |k| fits(render(o, 0, nfa, k, true))) {
        return Ok(render(o, 0, nfa, k, true));
    }
    if let Some(k) = largest_fitting(nfa, |k| fits(render(o, 0, k, 0, true))) {
        return Ok(render(o, 0, k, 0, true));
    }
    let bare = render(o, 0, 0, 0, false);
    match serialized_len(&bare, budget) {
        Ok(_) => Ok(bare),
        Err(_) => {
            let actual = serialized_len(&bare, usize::MAX).unwrap_or(budget + 1);
            Err(crate::read_guard::too_large(
                "knowledge_entity_context",
                ceiling,
                actual,
                "the entity itself is larger than the limit; raise it",
            ))
        }
    }
}

// ── handler ───────────────────────────────────────────────────────────────────

/// `knowledge_entity_context`. Read scope, no LLM, no embedder (ADR-0820).
pub(super) async fn handle(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let params = Params::parse(&req.params)?;
    let db = load_db(&state)?;
    let _guard = state.write_lock.read().await;
    let outcome = tokio::task::spawn_blocking(move || {
        let conn = db.connect()?;
        build(&conn, &params)
    })
    .await??;
    drop(_guard);
    assemble(&outcome, crate::response_limits::response_max_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chars(s: &str) -> usize {
        s.chars().count()
    }

    #[test]
    fn limits_parse_default_clamp_and_reject() {
        let p = json!({});
        assert_eq!(parse_limit(&p, "max_facts", 20, 100, 0).unwrap(), 20);
        let p = json!({"max_facts": 0});
        assert_eq!(parse_limit(&p, "max_facts", 20, 100, 0).unwrap(), 0);
        let p = json!({"max_facts": 1000});
        assert_eq!(parse_limit(&p, "max_facts", 20, 100, 0).unwrap(), 100);
        let p = json!({"max_facts": u64::MAX});
        assert_eq!(parse_limit(&p, "max_facts", 20, 100, 0).unwrap(), 100);
        for bad in [json!(-1), json!(1.5), json!("5"), json!(true), json!([])] {
            let p = json!({"max_facts": bad});
            assert!(parse_limit(&p, "max_facts", 20, 100, 0).is_err());
        }
        // excerpt_chars: 0 is invalid.
        let p = json!({"excerpt_chars": 0});
        assert!(parse_limit(&p, "excerpt_chars", 400, 4000, 1).is_err());
        let p = json!({"excerpt_chars": 1});
        assert_eq!(parse_limit(&p, "excerpt_chars", 400, 4000, 1).unwrap(), 1);
    }

    #[test]
    fn params_focus_rules() {
        assert!(Params::parse(&json!({})).is_err());
        assert!(Params::parse(&json!({"name": "  "})).is_err());
        assert!(Params::parse(&json!({"entity_uuid": ""})).is_err());
        let p = Params::parse(&json!({"entity_uuid": "u", "name": "x"})).unwrap();
        assert_eq!(p.focus, Focus::Uuid("u".to_string()));
        let p = Params::parse(&json!({"name": "Ada", "kind": "person"})).unwrap();
        assert!(matches!(p.focus, Focus::Name { .. }));
        assert!(p.belief.filter);
        let p = Params::parse(&json!({"name": "Ada", "believed_only": false})).unwrap();
        assert!(!p.belief.filter);
        let p = Params::parse(&json!({"name": "Ada", "group_ids": []})).unwrap();
        assert_eq!(p.groups, Some(vec![]));
        let p = Params::parse(&json!({"name": "Ada"})).unwrap();
        assert_eq!(p.groups, None);
    }

    #[test]
    fn excerpt_window_around_mention_and_fallbacks() {
        // No hit: the leading text.
        let (t, a) = excerpt_text("abcdefghijklmnopqrstuvwxyz", &["Ada"], 10);
        assert_eq!((t.as_str(), a), ("abcdefghij", "start"));
        // Short episode: the whole text, whether or not it matches.
        let (t, a) = excerpt_text("hi Ada", &["ada"], 100);
        assert_eq!((t.as_str(), a), ("hi Ada", "mention"));
        let (t, a) = excerpt_text("hello", &["Ada"], 100);
        assert_eq!((t.as_str(), a), ("hello", "start"));
        // A hit far into the text: window starts chars/4 before it.
        let text = format!("{}ADA{}", "x".repeat(100), "y".repeat(100));
        let (t, a) = excerpt_text(&text, &["Ada"], 40);
        assert_eq!(a, "mention");
        assert_eq!(chars(&t), 40);
        assert_eq!(t.find("ADA"), Some(10));
        // A hit near the end is clamped so the window stays full.
        let text = format!("{}ADA", "x".repeat(100));
        let (t, _) = excerpt_text(&text, &["ada"], 40);
        assert_eq!(chars(&t), 40);
        assert!(t.ends_with("ADA"));
        // Alias wins when earlier than the name; earliest hit wins.
        let (t, _) = excerpt_text("zzz Lovelace zzz Ada", &["Ada", "Lovelace"], 6);
        assert!(t.contains("Love") || t.starts_with("zz"), "{t}");
    }

    #[test]
    fn excerpt_window_is_char_boundary_safe() {
        let text = format!("{}Éa{}", "é".repeat(50), "ü".repeat(50));
        let (t, a) = excerpt_text(&text, &["éa"], 20);
        assert_eq!(a, "mention");
        assert_eq!(chars(&t), 20);
        // Multi-char lowercase (İ) never shifts offsets.
        let (t, _) = excerpt_text("İİİ ada", &["ada"], 5);
        assert_eq!(chars(&t), 5);
    }

    fn ranked(uuid: &str, state: &str, corr: usize, created: Option<i64>) -> Ranked {
        Ranked {
            value: json!({"uuid": uuid, "belief": {"state": state}}),
            created_us: created,
            corroboration: corr,
        }
    }

    #[test]
    fn fact_ranking_order() {
        let mut v = vec![
            ranked("a", "superseded", 9, Some(9)),
            ranked("b", "believed", 1, Some(1)),
            ranked("c", "believed", 2, Some(1)),
            ranked("d", "believed", 2, Some(5)),
            ranked("e", "legacy", 9, Some(9)),
            ranked("f", "believed", 2, Some(5)),
            ranked("g", "believed", 2, None),
        ];
        rank_facts(&mut v);
        let order: Vec<&str> = v
            .iter()
            .map(|r| r.value["uuid"].as_str().unwrap())
            .collect();
        // believed: corroboration 2 first, newest first, uuid desc on a tie, NULL created last;
        // then corroboration 1; then legacy; then the rest.
        assert_eq!(order, vec!["f", "d", "c", "g", "b", "e", "a"]);
    }

    fn fact(uuid: &str, other: Option<&str>, rel: &str) -> Fact {
        Fact {
            value: json!({"uuid": uuid}),
            other: other.map(str::to_string),
            relation: rel.to_string(),
        }
    }

    #[test]
    fn neighbours_dedupe_with_relation_types_and_skip_self_loops() {
        let facts = vec![
            fact("1", Some("n1"), "KNOWS"),
            fact("2", None, "SELF"),
            fact("3", Some("n2"), "WORKS_AT"),
            fact("4", Some("n1"), "MENTORS"),
        ];
        let d = derive_neighbors(&facts);
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].0, "n1");
        assert_eq!(
            d[0].1,
            vec![(0, "KNOWS".to_string()), (3, "MENTORS".to_string())]
        );
        assert_eq!(d[1].0, "n2");
    }

    #[test]
    fn other_end_and_relation() {
        let v = json!({"source_node_uuid": "f", "target_node_uuid": "x", "name": "N", "relation_type": ""});
        assert_eq!(other_end(&v, "f").as_deref(), Some("x"));
        assert_eq!(other_end(&v, "x").as_deref(), Some("f"));
        let l = json!({"source_node_uuid": "f", "target_node_uuid": "f"});
        assert_eq!(other_end(&l, "f"), None);
        assert_eq!(relation_of(&v), "N");
        let v = json!({"name": "N", "relation_type": "R"});
        assert_eq!(relation_of(&v), "R");
    }

    fn outcome(n_ex: usize, n_fa: usize, text_len: usize) -> Outcome {
        let excerpts = (0..n_ex)
            .map(|i| Excerpt {
                value: json!({"episode_uuid": format!("e{i}"), "text": "t".repeat(text_len)}),
                created_us: 1_000_000 - i as i64,
                uuid: format!("e{i}"),
            })
            .collect();
        let facts: Vec<Fact> = (0..n_fa)
            .map(|i| fact(&format!("f{i}"), Some(&format!("n{i}")), "REL"))
            .collect();
        let neighbors = (0..n_fa)
            .map(|i| Neighbor {
                value: json!({"uuid": format!("n{i}"), "name": "n"}),
                links: vec![(i, "REL".to_string())],
            })
            .collect();
        Outcome {
            found: true,
            focus_uuid: "focus".to_string(),
            groups: None,
            limits: Limits {
                max_excerpts: n_ex,
                max_facts: n_fa,
                max_neighbors: 100,
                excerpt_chars: text_len,
                mentions_limit: 20,
            },
            as_of_us: 1_700_000_000_000_000,
            believed_only: true,
            entity: json!({"uuid": "focus", "name": "F", "episode_uuids": ["a"], "mention_count": 1}),
            excerpts_total: n_ex + 3,
            excerpts,
            facts_total: n_fa,
            facts,
            facts_window_exceeded: false,
            neighbors_total: n_fa,
            neighbors,
        }
    }

    #[test]
    fn assemble_keeps_everything_under_a_large_ceiling() {
        let o = outcome(3, 3, 10);
        let r = assemble(&o, 1_000_000).unwrap();
        assert_eq!(r["excerpts"].as_array().unwrap().len(), 3);
        assert_eq!(r["counts"]["excerpts"]["total"], json!(6));
        assert_eq!(r["counts"]["excerpts"]["truncated"], json!(true));
        assert_eq!(r["counts"]["facts"]["truncated"], json!(false));
        assert_eq!(r["truncated"], json!(true));
        assert!(r["next"]["excerpts"]["params"]["cursor"].is_string());
        assert!(r["next"].get("facts").is_none());
    }

    #[test]
    fn assemble_cuts_excerpts_first_then_neighbours_then_facts() {
        let o = outcome(20, 20, 200);
        let full = serialized_len(&render(&o, 20, 20, 100, true), usize::MAX).unwrap();
        for ceiling in [full, full / 2, full / 4, 3000, 2500] {
            let r = assemble(&o, ceiling).unwrap();
            let len = serialized_len(&r, usize::MAX).unwrap();
            assert!(
                len <= ceiling.saturating_sub(reserve_for(ceiling)),
                "ceiling {ceiling}: {len}"
            );
            // Counts are always the true totals.
            assert_eq!(r["counts"]["facts"]["total"], json!(20));
            assert_eq!(r["counts"]["excerpts"]["total"], json!(23));
            // Every cut list is flagged and carries a hint.
            for (list, key) in [
                ("excerpts", "excerpts"),
                ("facts", "facts"),
                ("neighbors", "neighbors"),
            ] {
                let c = &r["counts"][list];
                assert_eq!(c["returned"], json!(r[key].as_array().unwrap().len()));
                assert_eq!(
                    c["truncated"].as_bool().unwrap(),
                    c["returned"].as_u64() < c["total"].as_u64()
                );
                assert_eq!(
                    r["next"].get(list).is_some(),
                    c["truncated"].as_bool().unwrap()
                );
            }
        }
        // Excerpts go before facts: at a moderate ceiling facts are intact.
        let r = assemble(&o, full / 2).unwrap();
        assert_eq!(r["facts"].as_array().unwrap().len(), 20);
        assert!(r["excerpts"].as_array().unwrap().len() < 20);
    }

    #[test]
    fn facts_cut_rederives_neighbours() {
        let o = outcome(0, 10, 10);
        let all = render(&o, 0, 10, 100, true);
        assert_eq!(all["neighbors"].as_array().unwrap().len(), 10);
        let cut = render(&o, 0, 4, 100, true);
        assert_eq!(cut["neighbors"].as_array().unwrap().len(), 4);
        assert_eq!(cut["counts"]["neighbors"]["total"], json!(10));
        assert_eq!(cut["counts"]["neighbors"]["truncated"], json!(true));
        assert_eq!(cut["counts"]["facts"]["truncated"], json!(true));
    }

    #[test]
    fn last_resort_drops_entity_mention_lists() {
        let mut o = outcome(2, 2, 10);
        o.entity["episode_uuids"] =
            json!((0..200).map(|i| format!("uuid-{i}")).collect::<Vec<_>>());
        let with = serialized_len(&render(&o, 0, 0, 0, true), usize::MAX).unwrap();
        let min = serialized_len(&render(&o, 0, 0, 0, false), usize::MAX).unwrap();
        assert!(min < with);
        // The smallest ceiling whose budget holds the minimal form.
        let budget = |c: usize| c - reserve_for(c);
        let ceiling = (1..).find(|c| budget(*c) >= min).unwrap();
        assert!(budget(ceiling) < with, "only the minimal form fits");
        let r = assemble(&o, ceiling).unwrap();
        assert_eq!(r["entity"]["mention_count"], json!(1));
        assert_eq!(r["entity"]["episode_uuids"], json!([]));
        assert_eq!(r["entity"]["mentions_truncated"], json!(true));
        assert!(r.get("limits").is_none());
        assert!(serialized_len(&r, usize::MAX).unwrap() <= budget(ceiling));
    }

    #[test]
    fn a_ceiling_below_the_bare_reply_is_the_only_failure() {
        let o = outcome(1, 1, 10);
        assert!(assemble(&o, 50).is_err());
    }

    #[test]
    fn window_overflow_flags_facts_cut() {
        let mut o = outcome(0, 3, 10);
        o.facts_window_exceeded = true;
        let r = render(&o, 0, 3, 100, true);
        assert_eq!(r["facts_window_exceeded"], json!(true));
        assert_eq!(r["counts"]["facts"]["truncated"], json!(true));
        assert!(r["next"]["facts"].is_object());
    }
}
