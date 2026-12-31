//! Server self-description for the socket (`knowledge_capabilities`, issue #854, ADR-0854).
//!
//! A raw-socket client can ask the running service what it is and what it supports: the crate
//! version, a `protocol_version` compatibility integer, a list of stable feature strings and the
//! list of IPC methods the dispatcher accepts. Everything here is static build information; it
//! needs no database and no lock, so it answers in degraded mode and while a write is held.
//!
//! # Adding a feature (read this when you ship a capability)
//!
//! **Later issues add their own feature string to [`FEATURES`] when they ship.** Nothing enforces
//! this, so it is a contributor duty (see CONTRIBUTING.md, "Release runbook").
//!
//! - Strings are `lower_snake_case`, carry no version suffix, and are kept **sorted** in the array
//!   (a unit test enforces sorting, uniqueness and the format).
//! - Every string must also get a row in the "Feature strings" table of
//!   `docs/ipc-mcp-reference.md` (Capabilities section), with the issue that introduced it; a
//!   test in `tests/it/capabilities.rs` fails when the registry and the table differ.
//! - Strings are **append-only**: once released, a feature string is never renamed or removed.
//!   Removing a capability is a breaking change and bumps [`PROTOCOL_VERSION`].
//!
//! # Protocol version
//!
//! [`PROTOCOL_VERSION`] is an integer starting at 1. It is bumped only on a breaking change to
//! the socket protocol (a removed or renamed method, a changed default scope, changed response
//! semantics). Purely additive changes (a new method, a new response field, a new feature
//! string) do not bump it; clients detect those through `features` and `methods`.
//!
//! # `methods`
//!
//! The dispatcher is a plain `match`, so it cannot be iterated. [`methods`] is built from
//! [`crate::write_policy::CLASSIFICATION`], which a test already requires to name exactly the
//! dispatched methods; `tests/it/capabilities.rs` additionally compares the advertised list with
//! the dispatch arms directly.

use serde_json::{json, Value};

/// The crate version, exactly as `--version` and MCP `initialize` report it.
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Socket-protocol compatibility integer. Bumped only on a breaking protocol change.
pub const PROTOCOL_VERSION: u32 = 1;

/// Stable feature strings. Sorted, `lower_snake_case`, append-only. Later issues add their own
/// string here when they ship (see the module docs).
pub const FEATURES: &[&str] = &[
    "belief_aware_passages",
    "cancel_on_disconnect",
    "chunk_join_inflight",
    "chunk_progress",
    "chunk_supersede",
    "delete_orphan_prune",
    "detached_batch",
    "document_max_bytes_env",
    "document_resume_partial",
    "edge_provenance_descriptions",
    "embedding_profiles",
    "entity_aliases",
    "entity_context",
    "entity_provenance",
    "episode_source_fields",
    "exact_source_match",
    "group_statement_collapse",
    "hybrid_passage_search",
    "implicit_default_group_warning",
    "lean_reads",
    "lint",
    "literal_object_edges",
    "literal_object_repoint",
    "move_document",
    "ontology_edge_direction",
    "ontology_hash",
    "ordered_ingest",
    "origin",
    "passage_expansion",
    "passage_legs",
    "passage_query_variants",
    "passage_rerank",
    "passages_exclude_superseded",
    "process_deadline",
    "process_document",
    "read_paging",
    "ready_for_reads",
    "reprocess_partial_failure",
    "request_size_limits",
    "retire_document",
    "search_min_score_env",
    "short_name_resolution",
    "short_name_resolution_document",
    "status_episode_breakdown",
    "strict_params",
    // Build support for the opt-in loopback TCP listener (#1042), reported whether or not it is
    // enabled; absent on Windows builds, which have no TCP listener.
    #[cfg(unix)]
    "tcp_listener",
    "test_providers",
    "unchanged_noop",
    "unknown_method_degraded",
    "unknown_params_warnings",
    "walk",
    "walk_provenance",
    "writable_groups",
    "zero_vector_record",
];

/// Sorted, de-duplicated names of every IPC method the dispatcher accepts.
pub fn methods() -> Vec<&'static str> {
    let mut m: Vec<&'static str> = crate::write_policy::CLASSIFICATION
        .iter()
        .map(|(name, _)| *name)
        .collect();
    m.sort_unstable();
    m.dedup();
    m
}

/// Sorted, de-duplicated feature strings.
pub fn features() -> Vec<&'static str> {
    let mut f: Vec<&'static str> = FEATURES.to_vec();
    f.sort_unstable();
    f.dedup();
    f
}

/// The `knowledge_capabilities` result.
pub fn payload() -> Value {
    json!({
        "server_version": SERVER_VERSION,
        "protocol_version": PROTOCOL_VERSION,
        "features": features(),
        "methods": methods(),
        "limits": limits(),
    })
}

/// Default page size (`num_results`) of each read that takes `num_results` as its page size and
/// clamps it to `max_page_size`, as reported under `limits`. `knowledge_get_episodes` (`last_n`)
/// and `knowledge_list_entities` (ADR-0667) page on their own parameters, unclamped, so they are
/// not listed.
const DEFAULT_PAGE_SIZES: &[(&str, u64)] = &[
    ("knowledge_find_entities", 10),
    ("knowledge_find_relationships", 10),
    ("knowledge_get_edges_by_group", 1000),
    ("knowledge_get_entity_neighbors", 50),
    ("knowledge_get_nodes_by_group", 1000),
    ("knowledge_list_relationships", 1000),
    ("knowledge_walk", 100),
];

/// The read limits in force (issue #1034): the reply byte ceiling as configured, the row ceiling
/// (none: the page size is the row bound), and the default and maximum page sizes.
pub fn limits() -> Value {
    let defaults: serde_json::Map<String, Value> = DEFAULT_PAGE_SIZES
        .iter()
        .map(|(m, n)| ((*m).to_string(), json!(n)))
        .collect();
    json!({
        "response_max_bytes": crate::response_limits::configured_response_max_bytes(),
        "response_max_bytes_setting": crate::response_limits::RESPONSE_ENV_VAR,
        "row_ceiling": null,
        "max_page_size": crate::read_page::MAX_PAGE_SIZE,
        "default_page_size": defaults,
    })
}

/// Merges `server_version` and `protocol_version` into a JSON object (used by `health_check`).
pub fn with_version_fields(mut v: Value) -> Value {
    if let Some(obj) = v.as_object_mut() {
        obj.insert("server_version".to_string(), json!(SERVER_VERSION));
        obj.insert("protocol_version".to_string(), json!(PROTOCOL_VERSION));
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tcp_listener_is_advertised_exactly_on_unix_builds() {
        assert_eq!(features().contains(&"tcp_listener"), cfg!(unix));
    }

    #[test]
    fn features_are_sorted_unique_lower_snake_case() {
        let mut sorted = FEATURES.to_vec();
        sorted.sort_unstable();
        assert_eq!(FEATURES, sorted.as_slice(), "FEATURES must stay sorted");
        let mut dedup = sorted.clone();
        dedup.dedup();
        assert_eq!(dedup, sorted, "FEATURES must be duplicate-free");
        for f in FEATURES {
            assert!(
                !f.is_empty()
                    && f.chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
                "feature {f:?} is not lower_snake_case"
            );
        }
    }

    #[test]
    fn methods_are_sorted_unique_and_include_self_and_health_check() {
        let m = methods();
        let mut sorted = m.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(m, sorted);
        assert!(m.contains(&"health_check"));
        assert!(m.contains(&"knowledge_capabilities"));
    }

    #[test]
    fn payload_has_the_four_fields() {
        let p = payload();
        assert_eq!(p["server_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(p["protocol_version"], 1);
        assert!(p["features"].is_array());
        assert!(p["methods"].is_array());
    }

    #[test]
    fn with_version_fields_is_additive() {
        let v = with_version_fields(json!({"ok": true}));
        assert_eq!(v["ok"], true);
        assert_eq!(v["server_version"], SERVER_VERSION);
        assert_eq!(v["protocol_version"], 1);
    }
}
