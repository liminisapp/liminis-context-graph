//! Issue #937 (ADR-0937): `methods::METHODS` is the single table of dispatched methods and the
//! params each reads. Nothing structural ties it to the handlers (they read raw `Value`s), so
//! these tests do: the table equals the dispatch `match` arms, and a source scan checks that every
//! literal param read in a handler body is listed. (The MCP registry cross-check lives in
//! `crates/service/src/mcp/tools.rs`.)

use crate::common;

use std::collections::{BTreeMap, BTreeSet};

use lcg_core::methods::{self, METHODS};
use regex::Regex;

/// FR-002: a new `match` arm in `handle()` without a table row (or a row for a method that is no
/// longer dispatched) fails here. This is also the single place that lists non-public methods:
/// there are none — every dispatched method has a published schema.
#[test]
fn table_equals_dispatch_arms() {
    let table: BTreeSet<String> = METHODS.iter().map(|m| m.name.to_string()).collect();
    let arms = common::dispatched_methods();
    let missing_row: Vec<_> = arms.difference(&table).collect();
    let stale_row: Vec<_> = table.difference(&arms).collect();
    assert!(
        missing_row.is_empty() && stale_row.is_empty(),
        "methods::METHODS is out of step with handlers::handle: dispatched but not in the table \
         (add a row, params and schemas): {missing_row:?}; in the table but not dispatched: \
         {stale_row:?}"
    );
    assert_eq!(table.len(), METHODS.len(), "duplicate method rows");
}

/// Methods that stream `{"type":"progress",...}` frames are exactly the ones that take a
/// `progress_tx` in the dispatch arms (`knowledge_recover*` do not stream).
#[test]
fn streaming_flag_matches_the_dispatch_arms() {
    let src = include_str!("../../src/handlers.rs");
    let start = src
        .find("    match req.method.as_str() {\n        \"health_check\"")
        .unwrap();
    let end = start + src[start..].find("Method not found").unwrap();
    let arms = &src[start..end];
    let re = Regex::new(r#"(?m)^        "(\w+)" =>"#).unwrap();
    let marks: Vec<_> = re.captures_iter(arms).map(|c| c.get(0).unwrap()).collect();
    let names: Vec<_> = re
        .captures_iter(arms)
        .map(|c| c.get(1).unwrap().as_str())
        .collect();
    let mut want = BTreeSet::new();
    for (i, name) in names.iter().enumerate() {
        let to = marks.get(i + 1).map_or(arms.len(), |m| m.start());
        if arms[marks[i].start()..to].contains("progress_tx") {
            want.insert(name.to_string());
        }
    }
    let have: BTreeSet<String> = METHODS
        .iter()
        .filter(|m| m.streams)
        .map(|m| m.name.to_string())
        .collect();
    assert_eq!(have, want, "METHODS[].streams vs arms taking progress_tx");
    for m in ["knowledge_recover", "knowledge_recover_full"] {
        assert!(!methods::find(m).unwrap().streams, "{m} does not stream");
    }
}

/// Literal keys that handler bodies index but that are *output* fields, cursor internals or
/// local flags, not request params. Each entry says why; the list should only shrink.
const NOT_PARAMS: &[(&str, &str, &str)] = &[
    ("knowledge_status", "episode_breakdown", "output field"),
    (
        "knowledge_status",
        "episode_breakdown_unavailable",
        "output field",
    ),
    ("knowledge_status", "queryable", "output field"),
    (
        "knowledge_process_chunk",
        "left_alone_episode_uuids",
        "output field",
    ),
    (
        "knowledge_process_document",
        "deadline_exceeded",
        "output field",
    ),
    ("knowledge_find_relationships", "uuid", "output field"),
    (
        "knowledge_get_episodes",
        "created_at_us",
        "decoded paging-cursor member",
    ),
    (
        "knowledge_get_episodes",
        "uuid",
        "decoded paging-cursor member",
    ),
    ("knowledge_list_entities", "uuid", "output field"),
    (
        "knowledge_rebuild_from_wal",
        "cross_group_rebind",
        "output field",
    ),
    ("knowledge_rebuild_from_wal", "generation", "output field"),
    (
        "knowledge_rebuild_from_wal",
        "indices_built",
        "output field",
    ),
    (
        "knowledge_rebuild_from_wal",
        "lookup_key_backfill_ok",
        "output field",
    ),
    (
        "knowledge_rebuild_from_wal",
        "previous_generation",
        "output field",
    ),
    (
        "knowledge_rebuild_from_wal",
        "reset_detected",
        "output field",
    ),
    ("knowledge_search_passages", "expansion", "output field"),
    ("knowledge_apply_corrections", "message", "output field"),
    ("knowledge_merge_entities", "plan", "output field"),
];

/// For each dispatch arm, the `handle_*` functions it calls; every literal `["x"]` / `.get("x")`
/// read in those bodies must be one of the method's declared params (or a documented non-param).
/// Reads inside shared helpers (`parse_belief_query`, `parse_read_opts`, ...) are not seen by this
/// scan; the MCP registry cross-check covers them.
#[test]
fn literal_param_reads_in_handler_bodies_are_declared() {
    let src = include_str!("../../src/handlers.rs");
    let start = src
        .find("    match req.method.as_str() {\n        \"health_check\"")
        .unwrap();
    let end = start + src[start..].find("Method not found").unwrap();
    let arms = &src[start..end];

    let arm_re = Regex::new(r#"(?m)^        "(\w+)" =>"#).unwrap();
    let marks: Vec<_> = arm_re.captures_iter(arms).collect();
    let call_re = Regex::new(r"\b(handle_\w+)\(").unwrap();

    let fn_re = Regex::new(r"(?m)^(?:pub(?:\(crate\))? )?(?:async )?fn (\w+)").unwrap();
    let fns: Vec<(String, usize)> = fn_re
        .captures_iter(src)
        .map(|c| (c[1].to_string(), c.get(0).unwrap().start()))
        .collect();
    let body_of = |name: &str| -> Option<&str> {
        let i = fns.iter().position(|(n, _)| n == name)?;
        let to = fns.get(i + 1).map_or(src.len(), |f| f.1);
        Some(&src[fns[i].1..to])
    };

    let idx_re = Regex::new(r#"\["(\w+)"\]"#).unwrap();
    let get_re = Regex::new(r#"\.get\("(\w+)"\)"#).unwrap();

    let mut undeclared: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (i, cap) in marks.iter().enumerate() {
        let method = &cap[1];
        let from = cap.get(0).unwrap().start();
        let to = marks
            .get(i + 1)
            .map_or(arms.len(), |c| c.get(0).unwrap().start());
        let spec = methods::find(method).unwrap_or_else(|| panic!("{method} not in table"));
        for h in call_re.captures_iter(&arms[from..to]) {
            let Some(body) = body_of(&h[1]) else { continue };
            for re in [&idx_re, &get_re] {
                for k in re.captures_iter(body) {
                    let key = &k[1];
                    let declared = spec.params.contains(&key)
                        || NOT_PARAMS.iter().any(|(m, n, _)| *m == method && *n == key);
                    if !declared {
                        undeclared
                            .entry(method.to_string())
                            .or_default()
                            .insert(key.to_string());
                    }
                }
            }
        }
    }
    assert!(
        undeclared.is_empty(),
        "handler bodies read params missing from methods::METHODS (add them to the method's \
         `params`, or to NOT_PARAMS with a reason if they are output fields): {undeclared:?}"
    );
}

#[test]
fn not_params_entries_are_real_and_not_declared() {
    for (m, k, _) in NOT_PARAMS {
        let spec = methods::find(m).unwrap_or_else(|| panic!("NOT_PARAMS names unknown {m}"));
        assert!(
            !spec.params.contains(k),
            "{m}.{k} is declared; drop the allowlist entry"
        );
    }
}
