//! Published JSON Schemas for every method's `params` (issue #937, ADR-0937).
//!
//! The params schemas are the MCP registry's hand-authored `input_schema`s (the closest thing to a
//! declared params list: written from each handler's actual parameter reads) wrapped with
//! `$schema`/`title`/`description`, plus the reserved transport keys. They are committed under
//! `contract/params/<method>.params.schema.json` and shipped as release assets next to the result
//! schemas. This module is test-only: nothing here is on a request path.
//!
//! Three guards keep them honest:
//!
//! * source → files: `committed_params_schemas_match_generated` fails when a committed file differs
//!   from what the registry generates (`LCG_UPDATE_CONTRACT=1` regenerates);
//! * registry ↔ core table: every registry tool's properties equal `lcg_core::methods`' `params`
//!   for that method (core uses that list for unknown-param detection, and cannot see the
//!   registry), so the two cannot drift apart;
//! * table ↔ handlers: `lcg-core`'s `tests/it/method_table.rs` scans each handler body's literal
//!   param reads against the table.
//!
//! The schemas are *open* (no `additionalProperties: false`): the run-time contract for a stray key
//! is a `warnings` entry, or a `-32602` under `_strict`, not a schema failure.

use std::collections::BTreeSet;
use std::path::PathBuf;

use lcg_core::contract::{self, Kind};
use lcg_core::methods::{self, RESERVED_KEYS};
use serde_json::{json, Value};

use crate::mcp::tools::{self, ToolSpec};

const PARAMS_DESCRIPTION: &str = "Request `params` object. Top-level keys that are not listed \
here are not read by the method: by default the call proceeds and the result carries a \
`warnings` entry naming each one; with `_strict: true` the call is rejected with JSON-RPC error \
-32602 (data.reason `unknown_params`) before any side effect. The schema is open so that a client \
sending extra keys still validates.";

fn progress_token_property() -> Value {
    json!({
        "description": "Opt in to streamed progress: any non-null value makes the service write \
                        `{\"type\":\"progress\",...}` lines before the final result (see \
                        `<method>.progress.schema.json`). Reserved transport key; never reported \
                        as an unknown param.",
        "type": ["string", "number", "boolean"]
    })
}

fn registry_spec(method: &str) -> Option<ToolSpec> {
    tools::registry().into_iter().find(|t| t.name == method)
}

/// The params schema for `method`: the registry's `input_schema` (or an empty object for methods
/// with no MCP tool) plus the reserved keys.
pub fn params_schema(method: &str) -> Value {
    let spec = methods::find(method).unwrap_or_else(|| panic!("{method} is not dispatched"));
    let mut input = match registry_spec(method) {
        Some(t) => (t.input_schema)(),
        None => json!({"type": "object", "properties": {}}),
    };
    let obj = input.as_object_mut().expect("input_schema is an object");
    obj.insert(
        "$schema".into(),
        json!("http://json-schema.org/draft-07/schema#"),
    );
    obj.insert("title".into(), json!(format!("{method} params")));
    obj.insert(
        "description".into(),
        json!(format!("Params of {method}. {PARAMS_DESCRIPTION}")),
    );
    let props = obj
        .entry("properties")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .expect("properties is an object");
    if spec.streams {
        props.insert("_progress_token".into(), progress_token_property());
    }
    props.insert("_strict".into(), tools::strict_property());
    contract::sort_keys(input)
}

/// Every method's params schema, in dispatch-table order.
pub fn generate() -> Vec<(&'static str, Value)> {
    methods::METHODS
        .iter()
        .map(|m| (m.name, params_schema(m.name)))
        .collect()
}

fn contract_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contract")
}

fn property_names(schema: &Value) -> BTreeSet<String> {
    schema["properties"]
        .as_object()
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Registry tool names plus the dispatched methods that have no MCP tool.
    const NON_MCP: &[&str] = &["health_check"];

    #[test]
    fn registry_and_core_table_name_the_same_methods() {
        let reg: BTreeSet<&str> = tools::registry().iter().map(|t| t.name).collect();
        let table: BTreeSet<&str> = methods::METHODS.iter().map(|m| m.name).collect();
        let missing_tool: Vec<_> = table
            .difference(&reg)
            .filter(|m| !NON_MCP.contains(m))
            .collect();
        let stale_tool: Vec<_> = reg.difference(&table).collect();
        assert!(
            missing_tool.is_empty() && stale_tool.is_empty(),
            "dispatch table vs MCP registry: dispatched without a tool (add one, or list it in \
             NON_MCP): {missing_tool:?}; tool without a dispatched method: {stale_tool:?}"
        );
    }

    /// The core table's `params` is what unknown-param detection uses; the registry's properties
    /// are what the published schema advertises. They must be the same set, per method.
    #[test]
    fn registry_properties_equal_core_method_params() {
        let mut diffs = Vec::new();
        for t in tools::registry() {
            let schema = (t.input_schema)();
            let advertised = property_names(&schema);
            let spec = methods::find(t.name).unwrap_or_else(|| panic!("{} not in table", t.name));
            let known: BTreeSet<String> = spec.params.iter().map(|p| p.to_string()).collect();
            if advertised != known {
                diffs.push(format!(
                    "{}: only in registry {:?}, only in methods.rs {:?}",
                    t.name,
                    advertised.difference(&known).collect::<Vec<_>>(),
                    known.difference(&advertised).collect::<Vec<_>>()
                ));
            }
            for r in schema["required"].as_array().into_iter().flatten() {
                assert!(
                    spec.params.contains(&r.as_str().unwrap()),
                    "{}: required param {r} is not in methods.rs",
                    t.name
                );
            }
        }
        assert!(
            diffs.is_empty(),
            "registry vs core table drift:\n{}",
            diffs.join("\n")
        );
    }

    #[test]
    fn registry_properties_never_shadow_reserved_keys() {
        for t in tools::registry() {
            let props = property_names(&(t.input_schema)());
            for k in RESERVED_KEYS {
                assert!(!props.contains(*k), "{} declares reserved key {k}", t.name);
            }
        }
    }

    #[test]
    fn streaming_flags_agree_with_the_mcp_registry() {
        // The MCP server forwards progress for seven methods; core says ten stream over IPC
        // (process_chunk/process_document/process_batch stream their phases but not over MCP
        // notifications).
        for t in tools::registry() {
            if tools::is_streaming_method(t.name) {
                assert!(methods::find(t.name).unwrap().streams, "{}", t.name);
            }
        }
        let ipc_only: BTreeSet<&str> = methods::METHODS
            .iter()
            .filter(|m| m.streams && !tools::is_streaming_method(m.name))
            .map(|m| m.name)
            .collect();
        assert_eq!(
            ipc_only,
            BTreeSet::from([
                "knowledge_process_batch",
                "knowledge_process_chunk",
                "knowledge_process_document"
            ])
        );
    }

    #[test]
    fn every_method_has_a_self_contained_draft07_params_schema() {
        let all = generate();
        assert_eq!(all.len(), methods::METHODS.len());
        for (m, schema) in all {
            assert_eq!(
                schema["$schema"], "http://json-schema.org/draft-07/schema#",
                "{m}"
            );
            assert_eq!(schema["title"], format!("{m} params"));
            assert_eq!(schema["type"], "object", "{m}");
            assert!(
                schema["properties"]["_strict"].is_object(),
                "{m}: no _strict"
            );
            assert!(
                schema.get("additionalProperties").is_none(),
                "{m}: params schemas stay open"
            );
            let text = contract::render(&schema);
            for line in text.lines().filter(|l| l.contains("\"$ref\"")) {
                assert!(line.contains("\"$ref\": \"#/definitions/"), "{m}: {line}");
            }
            jsonschema::draft7::new(&schema).unwrap_or_else(|e| panic!("{m}: {e}"));
        }
    }

    /// `LCG_UPDATE_CONTRACT=1` rewrites the committed files instead of failing.
    #[test]
    fn committed_params_schemas_match_generated() {
        let dir = contract_dir();
        let update = std::env::var("LCG_UPDATE_CONTRACT").is_ok_and(|v| v == "1");
        let mut stale = Vec::new();
        for (method, schema) in generate() {
            let path = dir.join(contract::rel_path(Kind::Params, method));
            let want = contract::render(&schema);
            if update {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, &want).unwrap();
                continue;
            }
            match std::fs::read_to_string(&path) {
                // Compared newline-insensitively: a Windows checkout may hold CRLF copies (a reused
                // workspace keeps files written before `.gitattributes` marked `contract/**/*.json`
                // as `-text`), and the committed bytes are LF either way.
                Ok(have) if have.replace("\r\n", "\n") == want => {}
                _ => stale.push(path.display().to_string()),
            }
        }
        assert!(
            stale.is_empty(),
            "params schemas are stale or missing: {stale:?}\nregenerate with: \
             LCG_UPDATE_CONTRACT=1 cargo test -p lcg-service params_contract"
        );
    }

    // ── validating request payloads ──────────────────────────────────────────────────────────

    fn errors(method: &str, params: &Value) -> Vec<String> {
        let v = jsonschema::draft7::new(&params_schema(method)).expect("schema compiles");
        v.iter_errors(params)
            .map(|e| format!("{}: {e}", e.instance_path()))
            .collect()
    }

    fn assert_accepts(method: &str, params: Value) {
        let errs = errors(method, &params);
        assert!(errs.is_empty(), "{method} rejects {params}: {errs:?}");
    }

    fn assert_rejects(method: &str, params: Value, path: &str) {
        let errs = errors(method, &params);
        assert!(
            errs.iter().any(|e| e.starts_with(path)),
            "{method}: expected a failure at {path:?} for {params}, got {errs:?}"
        );
    }

    /// A minimal valid value for `prop`, built from `enum`/`type`/`required`/`minItems`.
    fn value_for(prop: &Value) -> Value {
        if let Some(e) = prop["enum"].as_array() {
            return e[0].clone();
        }
        if let Some(first) = prop["oneOf"].as_array().and_then(|a| a.first()) {
            return value_for(first);
        }
        match prop["type"].as_str() {
            Some("string") => json!("x"),
            Some("integer") | Some("number") => {
                json!(prop["minimum"].as_f64().map_or(1, |m| m.max(1.0) as i64))
            }
            Some("boolean") => json!(true),
            Some("array") => {
                let n = prop["minItems"].as_u64().unwrap_or(0) as usize;
                Value::Array(vec![value_for(&prop["items"]); n])
            }
            Some("object") => minimal(prop),
            _ => json!("x"),
        }
    }

    /// A minimal valid object built from `required` + the property schemas.
    fn minimal(schema: &Value) -> Value {
        let mut out = serde_json::Map::new();
        for r in schema["required"].as_array().into_iter().flatten() {
            let name = r.as_str().unwrap();
            out.insert(name.to_string(), value_for(&schema["properties"][name]));
        }
        Value::Object(out)
    }

    #[test]
    fn minimal_requests_validate_for_every_method() {
        for (m, schema) in generate() {
            let p = minimal(&schema);
            let errs = errors(m, &p);
            assert!(
                errs.is_empty(),
                "{m}: minimal payload {p} rejected: {errs:?}"
            );
            // And every method accepts the reserved keys.
            let mut with_reserved = p.clone();
            with_reserved["_strict"] = json!(true);
            assert!(errors(m, &with_reserved).is_empty(), "{m}");
        }
    }

    #[test]
    fn missing_required_param_is_rejected_naming_it() {
        assert_rejects("knowledge_get_entity_neighbors", json!({}), "");
        let errs = errors("knowledge_get_entity_neighbors", &json!({}));
        assert!(errs.iter().any(|e| e.contains("entity_uuid")), "{errs:?}");
    }

    /// The consumer audit's shape errors: objects where strings belong, a string where a list
    /// belongs. The schema names the offending path.
    #[test]
    fn audited_shape_errors_fail_validation_at_the_offending_path() {
        assert_accepts(
            "knowledge_merge_entities",
            json!({"canonical_name": "A", "alias_names": ["B", "C"]}),
        );
        assert_rejects(
            "knowledge_merge_entities",
            json!({"canonical_name": "A", "alias_names": [{"name": "B"}]}),
            "/alias_names/0",
        );
        assert_rejects(
            "knowledge_get_episodes",
            json!({"group_ids": "liminis"}),
            "/group_ids",
        );
        assert_rejects(
            "knowledge_get_episodes",
            json!({"last_n": "ten"}),
            "/last_n",
        );
        assert_rejects(
            "knowledge_reprocess_entity_types",
            json!({"group_id": ["a"]}),
            "/group_id",
        );
    }

    /// The audited *ignored* params are not declared, so a client reading the schema sees at once
    /// that lcg has no such param (and lcg reports them at run time: tests/it/unknown_params.rs).
    #[test]
    fn audited_ignored_params_are_not_declared() {
        for (method, bad) in [
            ("knowledge_get_episodes", "offset"),
            ("knowledge_get_entity_neighbors", "center_node_uuid"),
            ("knowledge_reprocess_entity_types", "group_ids"),
            ("knowledge_apply_corrections", "corrections_file"),
            ("knowledge_query_cypher", "params"),
        ] {
            let props = property_names(&params_schema(method));
            assert!(!props.contains(bad), "{method} unexpectedly declares {bad}");
        }
        // ... and the name the audit should have used is.
        assert!(property_names(&params_schema("knowledge_get_episodes")).contains("cursor"));
        assert!(
            property_names(&params_schema("knowledge_reprocess_entity_types")).contains("group_id")
        );
    }

    #[test]
    fn streaming_methods_declare_progress_token() {
        for m in methods::METHODS {
            let props = property_names(&params_schema(m.name));
            assert_eq!(props.contains("_progress_token"), m.streams, "{}", m.name);
        }
    }
}
