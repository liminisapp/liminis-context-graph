//! The dispatch method table (issue #937, ADR-0937): one row per method `handlers::handle`
//! dispatches, with the top-level params the method reads.
//!
//! Three things hang off it:
//!
//! * **Existence** — `handle` checks [`find`] *before* the degraded-mode guard, so an unknown method
//!   is `Method not found` whether or not the database is open (FR-013).
//! * **Unknown-param detection** — [`unknown_params`] lists the top-level request keys a method does
//!   not read. By default the call proceeds and the result carries a `warnings` entry
//!   ([`merge_warnings`]); with `_strict: true` it is rejected before any side effect (FR-008..010).
//! * **The schema completeness gate** — the published params/result/progress schemas are keyed by
//!   this table (`contract::METHODS`), and a test fails when a dispatched method is missing from it
//!   or from the published schemas (FR-002).
//!
//! Handlers read `req.params` as a raw `serde_json::Value`, so nothing structural ties a row's
//! `params` to what the handler actually reads. Three tests do instead: the table equals the
//! dispatch `match` arms; a source scan checks every literal param read in each handler body is
//! listed here; and the MCP tool registry's `input_schema` properties equal these lists.

use serde_json::Value;

/// One dispatched method.
pub struct MethodSpec {
    pub name: &'static str,
    /// Every top-level `params` key the method reads, aliases included (`group_id` next to
    /// `group_ids` where a handler accepts both). Excludes [`RESERVED_KEYS`], which every method
    /// accepts.
    pub params: &'static [&'static str],
    /// True when the method can stream `{"type":"progress",...}` frames for `_progress_token`.
    pub streams: bool,
}

/// Transport/engine keys every method accepts and never reports as unknown (FR-010):
/// `_progress_token` selects streaming (ADR-0005); `_strict` is the opt-in strict mode (ADR-0937).
pub const RESERVED_KEYS: &[&str] = &["_progress_token", "_strict"];

/// The strict-mode switch.
pub const STRICT_KEY: &str = "_strict";

/// Every dispatched method, in `handlers::handle` arm order.
pub const METHODS: &[MethodSpec] = &[
    MethodSpec {
        name: "health_check",
        params: &[],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_status",
        params: &["include_episode_breakdown"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_capabilities",
        params: &[],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_process_chunk",
        params: &[
            "attributes",
            "chunk_id",
            "chunk_text",
            "deadline_ms",
            "doc_id",
            "group_id",
            "origin",
            "reference_time",
            "same_revision_episode_uuids",
            "source_file",
            "supersede",
        ],
        streams: true,
    },
    MethodSpec {
        name: "knowledge_process_document",
        params: &[
            "attributes",
            "content",
            "deadline_ms",
            "doc_id",
            "effective_at",
            "extraction_concurrency",
            "group_id",
            "origin",
            "reference_time",
            "source_path",
            "title",
        ],
        streams: true,
    },
    MethodSpec {
        name: "knowledge_process_batch",
        params: &["deadline_ms", "detach", "extraction_concurrency", "items"],
        streams: true,
    },
    MethodSpec {
        name: "knowledge_job_status",
        params: &["cursor", "job_id", "num_results"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_job_cancel",
        params: &["job_id"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_preview_chunks",
        params: &["content"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_add_episode",
        params: &[
            "attributes",
            "doc_id",
            "episode_body",
            "group_id",
            "name",
            "origin",
            "reference_time",
            "source",
            "source_description",
        ],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_find_entities",
        params: &[
            "cursor",
            "fields",
            "group_ids",
            "include_episodes",
            "kind",
            "mentions_limit",
            "min_similarity",
            "num_results",
            "origins",
            "query",
        ],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_resolve_entity",
        params: &["fields", "group_id", "kind", "name"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_find_relationships",
        params: &[
            "as_of",
            "believed_only",
            "cursor",
            "fields",
            "group_ids",
            "include",
            "min_similarity",
            "num_results",
            "origins",
            "query",
        ],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_get_episodes",
        params: &[
            "cursor",
            "entity_uuid",
            "fields",
            "group_id",
            "group_ids",
            "last_n",
            "name_prefix",
            "uuids",
        ],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_lint",
        params: &[
            "categories",
            "cursor",
            "group_id",
            "group_ids",
            "limit",
            "min_mentions",
            "near_duplicate_threshold",
            "single_valued_relations",
        ],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_delete_episode",
        params: &["episode_uuid"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_get_nodes_by_group",
        params: &["cursor", "fields", "group_ids", "num_results"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_get_edges_by_group",
        params: &[
            "as_of",
            "believed_only",
            "cursor",
            "fields",
            "group_ids",
            "include",
            "num_results",
        ],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_get_edges_by_uuids",
        params: &["as_of", "believed_only", "fields", "include", "uuids"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_get_correction_changes",
        params: &["episode_uuid"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_get_affected_work",
        params: &["edge_uuid"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_query_cypher",
        params: &["query"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_build_indices",
        params: &[],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_delete_by_source",
        params: &["group_ids", "prune_orphans", "source_file"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_delete_chunk_episode",
        params: &["chunk_id", "group_ids", "prune_orphans"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_mark_chunk_removed",
        params: &["chunk_id", "group_ids", "origin"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_supersede_document",
        params: &[
            "effective_at",
            "group_id",
            "superseded_doc_id",
            "superseding_doc_id",
        ],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_retire_document",
        params: &["doc_id", "effective_at", "group_id", "origin"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_stamp_origin",
        params: &["dry_run", "group_id", "rules"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_move_document",
        params: &["dry_run", "group_id", "moves"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_delete_by_group",
        params: &["confirm", "dry_run", "group_ids"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_reload_ontology",
        params: &["group_id"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_clear_all",
        params: &["confirm", "preserve_wal"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_dump_wal",
        params: &["group_id", "target_dir"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_prepare_checkpoint",
        params: &[],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_strip_wal_embeddings",
        params: &["dry_run", "group_id"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_wal_mark_create",
        params: &["group_id", "name"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_wal_mark_list",
        params: &["group_id"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_wal_mark_delete",
        params: &["group_id", "name"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_rebuild_from_wal",
        params: &["dry_run", "force_clear", "from_seq", "group_id", "to_seq"],
        streams: true,
    },
    MethodSpec {
        name: "knowledge_rebuild_status",
        params: &["job_id"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_recover",
        params: &["strategy"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_recover_full",
        params: &[],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_close",
        params: &[],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_search_passages",
        params: &[
            "belief_aware",
            "expand",
            "group_ids",
            "include_superseded",
            "min_score",
            "mode",
            "num_results",
            "origins",
            "queries",
            "query",
            "rerank",
            "rerank_candidates",
        ],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_list_entities",
        params: &[
            "cursor",
            "fields",
            "group_ids",
            "kind",
            "mentions_limit",
            "name_prefix",
            "num_results",
        ],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_list_relationships",
        params: &[
            "as_of",
            "believed_only",
            "cursor",
            "endpoint_uuid",
            "fields",
            "group_ids",
            "include",
            "invalid_at",
            "num_results",
            "relation_types",
            "source_kind",
            "source_uuid",
            "target_kind",
            "target_uuid",
            "valid_at",
        ],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_get_entity_neighbors",
        params: &[
            "as_of",
            "believed_only",
            "cursor",
            "entity_uuid",
            "fields",
            "group_ids",
            "include",
            "mentions_limit",
            "node_fields",
            "num_results",
        ],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_entity_context",
        params: &[
            "as_of",
            "believed_only",
            "entity_uuid",
            "excerpt_chars",
            "group_ids",
            "kind",
            "max_excerpts",
            "max_facts",
            "max_neighbors",
            "mentions_limit",
            "name",
        ],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_get_ontology",
        params: &["group_id", "include_asserted"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_walk",
        params: &[
            "answer_type",
            "cursor",
            "direction_mode",
            "fields",
            "group_ids",
            "hops",
            "include",
            "include_provenance",
            "mode",
            "num_results",
            "query",
            "start",
        ],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_get_entities_by_source",
        params: &[
            "fields",
            "group_ids",
            "mentions_limit",
            "num_results",
            "source",
        ],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_validate_corrections",
        params: &[],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_apply_corrections",
        params: &["dry_run"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_merge_entities",
        params: &[
            "alias_names",
            "alias_uuids",
            "canonical_name",
            "canonical_uuid",
            "dry_run",
            "group_id",
            "kind",
            "merge_all_by_name",
        ],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_add_cross_group_edge",
        params: &[
            "fact",
            "group_id",
            "name",
            "relation_type",
            "source",
            "source_kind",
            "target",
            "target_kind",
            "valid_at",
        ],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_rebind_pointers",
        params: &["source_group_id"],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_assert_entity",
        params: &[
            "aliases",
            "attributes",
            "entity_uuid",
            "group_id",
            "kind",
            "labels",
            "name",
            "summary",
        ],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_assert_relationship",
        params: &[
            "attributes",
            "fact",
            "group_id",
            "predicate",
            "relation_type",
            "source_kind",
            "source_name",
            "target_kind",
            "target_name",
            "valid_at",
        ],
        streams: false,
    },
    MethodSpec {
        name: "knowledge_reprocess_entity_types",
        params: &["dry_run", "group_id", "scope"],
        streams: true,
    },
    MethodSpec {
        name: "knowledge_canonicalize_relations",
        params: &["dry_run", "embedding_threshold", "group_id"],
        streams: true,
    },
    MethodSpec {
        name: "knowledge_backfill_relation_types",
        params: &["dry_run", "group_id"],
        streams: true,
    },
    MethodSpec {
        name: "knowledge_reembed_missing",
        params: &["dry_run", "group_id", "kinds"],
        streams: true,
    },
    MethodSpec {
        name: "knowledge_backfill_summary_embeddings",
        params: &["dry_run", "group_id"],
        streams: true,
    },
    MethodSpec {
        name: "knowledge_reprocess_relation_types",
        params: &["dry_run", "group_id", "scope"],
        streams: true,
    },
];

/// The row for `name`, or `None` when lcg has no such method.
pub fn find(name: &str) -> Option<&'static MethodSpec> {
    METHODS.iter().find(|m| m.name == name)
}

/// Top-level keys of `params` that `method` does not read and that are not reserved, in request
/// order. Empty for an unknown method (it gets `Method not found`, not param warnings), for
/// non-object params, and when every key is recognised. Never descends into values, so free-form
/// members (`attributes`, `knowledge_query_cypher`'s `params`, ontology/corrections payloads) are
/// untouched.
pub fn unknown_params(method: &str, params: &Value) -> Vec<String> {
    let (Some(spec), Some(obj)) = (find(method), params.as_object()) else {
        return Vec::new();
    };
    obj.keys()
        .filter(|k| !spec.params.contains(&k.as_str()) && !RESERVED_KEYS.contains(&k.as_str()))
        .cloned()
        .collect()
}

/// True when the request opted in to strict mode with `_strict: true`.
pub fn is_strict(params: &Value) -> bool {
    params.get(STRICT_KEY) == Some(&Value::Bool(true))
}

/// `Some(<rendered value>)` when `_strict` is present but not a JSON boolean. `handle` rejects such
/// a request with `-32602`; only an exact `true` enables strict mode and only `false` (or absence)
/// leaves it off.
pub fn invalid_strict(params: &Value) -> Option<String> {
    match params.get(STRICT_KEY) {
        None | Some(Value::Bool(_)) => None,
        Some(other) => Some(other.to_string()),
    }
}

/// The warning text for one unknown param.
pub fn unknown_param_warning(method: &str, param: &str) -> String {
    format!("unknown param '{param}' for {method}: ignored")
}

/// Adds one `warnings` entry per unknown param to `result`.
///
/// * no `warnings` key: it is created as an array of strings;
/// * `warnings` already an array: the entries are appended (existing entries untouched);
/// * a `warnings` of any other type, or a result that is not an object: left as it is, and the
///   warnings go to stderr instead, so a response is never reshaped to carry them.
///
/// With no unknown params the result is returned unchanged — no `warnings` key, not even `[]`
/// (SC-006).
///
/// Unlike `write_policy::annotate_implicit_default`, this does **not** skip `{"success": false}`
/// soft failures, on purpose. That annotation says "this write succeeded, into the default
/// group", which is meaningless on a failure. An unknown-param warning says "part of your request
/// was ignored", and that is most useful precisely when the call did not do what the client
/// wanted (a misspelled param is often the reason); suppressing it there would leave a failed
/// response silently clean (SC-005). `warnings` therefore does not imply success.
pub fn merge_warnings(method: &str, unknown: &[String], mut result: Value) -> Value {
    if unknown.is_empty() {
        return result;
    }
    let entries: Vec<Value> = unknown
        .iter()
        .map(|p| Value::String(unknown_param_warning(method, p)))
        .collect();
    let Some(obj) = result.as_object_mut() else {
        log_unmerged(method, unknown);
        return result;
    };
    match obj.get_mut("warnings") {
        None => {
            obj.insert("warnings".to_string(), Value::Array(entries));
        }
        Some(Value::Array(arr)) => arr.extend(entries),
        Some(_) => log_unmerged(method, unknown),
    }
    result
}

fn log_unmerged(method: &str, unknown: &[String]) {
    eprintln!(
        "lcg: {method}: unknown param(s) {unknown:?} ignored; result shape cannot carry `warnings`"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn find_knows_dispatched_methods_only() {
        assert!(find("knowledge_status").is_some());
        assert!(find("knowledge_recover_autonomous").is_none());
    }

    #[test]
    fn names_are_unique() {
        let mut names: Vec<&str> = METHODS.iter().map(|m| m.name).collect();
        let n = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), n);
    }

    #[test]
    fn reserved_keys_and_known_params_are_not_unknown() {
        let p = json!({"include_episode_breakdown": true, "_progress_token": "t", "_strict": true});
        assert!(unknown_params("knowledge_status", &p).is_empty());
    }

    #[test]
    fn misspelled_params_are_reported_in_request_order() {
        let p = json!({"offset": 3, "last_n": 2, "center_node_uuid": "x"});
        assert_eq!(
            unknown_params("knowledge_get_episodes", &p),
            vec!["offset", "center_node_uuid"]
        );
    }

    #[test]
    fn no_params_method_reports_everything() {
        let p = json!({"anything": 1});
        assert_eq!(
            unknown_params("knowledge_build_indices", &p),
            vec!["anything"]
        );
    }

    #[test]
    fn unknown_method_and_non_object_params_report_nothing() {
        assert!(unknown_params("nope", &json!({"a": 1})).is_empty());
        assert!(unknown_params("knowledge_status", &Value::Null).is_empty());
    }

    #[test]
    fn nested_free_form_members_are_not_descended_into() {
        let p = json!({"query": "MATCH (n) RETURN n", "params": {"zzz": 1}});
        assert_eq!(unknown_params("knowledge_query_cypher", &p), vec!["params"]);
        let p = json!({"name": "n", "attributes": {"zzz": 1}});
        assert!(unknown_params("knowledge_assert_entity", &p).is_empty());
    }

    #[test]
    fn strict_only_for_boolean_true() {
        assert!(is_strict(&json!({"_strict": true})));
        assert!(!is_strict(&json!({"_strict": false})));
        assert!(!is_strict(&json!({"_strict": "true"})));
        assert!(!is_strict(&json!({})));
    }

    #[test]
    fn non_boolean_strict_is_invalid() {
        assert_eq!(
            invalid_strict(&json!({"_strict": "true"})).as_deref(),
            Some("\"true\"")
        );
        assert_eq!(invalid_strict(&json!({"_strict": 1})).as_deref(), Some("1"));
        assert_eq!(
            invalid_strict(&json!({"_strict": null})).as_deref(),
            Some("null")
        );
        assert!(invalid_strict(&json!({"_strict": true})).is_none());
        assert!(invalid_strict(&json!({"_strict": false})).is_none());
        assert!(invalid_strict(&json!({})).is_none());
    }

    #[test]
    fn merge_creates_appends_and_leaves_clean_results_alone() {
        let u = vec!["offset".to_string()];
        let m = "knowledge_get_episodes";
        // Clean: byte-identical, no `warnings` key.
        let clean = json!({"episodes": []});
        assert_eq!(merge_warnings(m, &[], clean.clone()), clean);
        // Absent: created.
        let out = merge_warnings(m, &u, json!({"episodes": []}));
        assert_eq!(
            out["warnings"],
            json!(["unknown param 'offset' for knowledge_get_episodes: ignored"])
        );
        // A `success: false` soft failure carries the warning too (documented on the function).
        let out = merge_warnings(m, &u, json!({"success": false, "error": "x"}));
        assert_eq!(out["success"], false);
        assert_eq!(out["warnings"].as_array().map(Vec::len), Some(1));
        // Array: appended after the existing entries.
        let out = merge_warnings(m, &u, json!({"warnings": ["old"]}));
        assert_eq!(out["warnings"][0], "old");
        assert_eq!(out["warnings"].as_array().unwrap().len(), 2);
        // Other type / non-object: untouched.
        let odd = json!({"warnings": "text"});
        assert_eq!(merge_warnings(m, &u, odd.clone()), odd);
        let arr = json!([1, 2]);
        assert_eq!(merge_warnings(m, &u, arr.clone()), arr);
    }
}
