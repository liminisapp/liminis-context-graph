//! Published JSON Schemas for every method's result, params and progress frames (issue #852,
//! ADR-0852; extended to the whole dispatch table by #937, ADR-0937).
//!
//! The handlers assemble their responses with `serde_json::json!`; nothing here is on the
//! dispatch path, so this module cannot change a wire format. The types in the submodules are
//! **schema-only mirrors** of those results: they derive [`schemars::JsonSchema`] and are never
//! serialized. [`generate`] turns them into draft-07 schema documents, committed under
//! `contract/*.schema.json` and shipped as release assets.
//!
//! Drift is caught in both directions:
//!
//! * code → schema: `tests/it/contract_schemas.rs` validates *real* handler responses against the
//!   committed files, so a renamed/removed/retyped field fails there;
//! * source → files: the `committed_schemas_match_generated` test below fails when a committed
//!   file differs from what [`generate`] produces. Regenerate with
//!   `LCG_UPDATE_CONTRACT=1 cargo test -p lcg-core --lib contract::`.
//!
//! Policy: additional properties are tolerated (no `additionalProperties: false`), fields that
//! are always emitted are `required`, fields that are sometimes omitted are optional, and fields
//! that are always emitted as `null` are required **and** nullable. The schemas describe what lcg
//! emits, so breaking is judged from the reader's side: removing or renaming a field, widening a
//! type, making a required field optional, or adding a union alternative is a breaking change;
//! adding an optional field, narrowing a type, or making an optional field always present is not.

mod episodes;
mod find;
mod formats;
mod graph;
mod health;
mod lint;
mod maintenance;
mod mutations;
mod passages;
mod process_chunk;
mod progress;
mod status;
mod wal;

pub(crate) use formats::{OffsetTimestamp, SourceDescription, ZonelessTimestamp};

use schemars::generate::SchemaSettings;
use schemars::JsonSchema;
use serde_json::{Map, Value};

/// A field that is always emitted and may be `null` (`required` and nullable). `Option<T>` alone
/// would make the field optional, which is not what the handlers do.
pub(crate) struct Nullable<T>(std::marker::PhantomData<T>);

impl<T: JsonSchema> JsonSchema for Nullable<T> {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        format!("Nullable_{}", T::schema_name()).into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let inner = serde_json::to_value(generator.subschema_for::<T>()).expect("schema");
        // `{"type": "string"}` becomes `{"type": ["string", "null"]}`, which every consumer tool
        // understands; anything else (a `$ref`) becomes `anyOf: [inner, null]`.
        if let Some(obj) = inner.as_object() {
            if let Some(Value::String(ty)) = obj.get("type") {
                let mut out = obj.clone();
                out.insert("type".into(), serde_json::json!([ty, "null"]));
                return schemars::Schema::try_from(Value::Object(out)).expect("schema");
            }
        }
        schemars::json_schema!({"anyOf": [inner, {"type": "null"}]})
    }
}

/// The JSON Schema draft every published schema uses.
pub const DRAFT: &str = "draft-07";

/// The three kinds of published schema (issue #937, ADR-0937).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The method's `result`: `contract/<method>.schema.json` (the seven published by #852 keep
    /// their names).
    Result,
    /// The method's `params` object: `contract/params/<method>.params.schema.json`.
    Params,
    /// The `{"type":"progress",...}` frames a streaming method emits:
    /// `contract/progress/<method>.progress.schema.json`.
    Progress,
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::Result, Kind::Params, Kind::Progress];

    /// The `kind` field of the release manifest.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Result => "result",
            Kind::Params => "params",
            Kind::Progress => "progress",
        }
    }

    /// Sub-directory of `contract/` (empty for results).
    pub fn dir(self) -> &'static str {
        match self {
            Kind::Result => "",
            Kind::Params => "params",
            Kind::Progress => "progress",
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Kind::Result => ".schema.json",
            Kind::Params => ".params.schema.json",
            Kind::Progress => ".progress.schema.json",
        }
    }

    /// Does `method` have a schema of this kind? Results and params for every dispatched method;
    /// progress only for the methods that stream.
    pub fn applies_to(self, method: &str) -> bool {
        match self {
            Kind::Result | Kind::Params => crate::methods::find(method).is_some(),
            Kind::Progress => crate::methods::find(method).is_some_and(|m| m.streams),
        }
    }
}

/// Every method a schema is published for: the dispatch table (`methods::METHODS`), in order.
pub fn methods() -> Vec<&'static str> {
    crate::methods::METHODS.iter().map(|m| m.name).collect()
}

/// The file name a method's *result* schema is published under.
pub fn file_name(method: &str) -> String {
    file_name_of(Kind::Result, method)
}

/// The file name a method's schema of `kind` is published under (no directory).
pub fn file_name_of(kind: Kind, method: &str) -> String {
    format!("{method}{}", kind.suffix())
}

/// Path of the schema relative to `contract/` (`params/<m>.params.schema.json`, ...).
pub fn rel_path(kind: Kind, method: &str) -> String {
    match kind.dir() {
        "" => file_name_of(kind, method),
        d => format!("{d}/{}", file_name_of(kind, method)),
    }
}

/// A schema-only mirror's `warnings` member (present when the request carried unknown params, or
/// when the method itself reports warnings). Added to every result schema by [`schema_of`].
const WARNINGS_DESCRIPTION: &str = "Human-readable notices. Present only when there is something \
to report: the request carried top-level params the method does not read (each is named, and was \
ignored; `_strict: true` rejects them instead), or the method itself reports warnings.";

fn warnings_property() -> Value {
    serde_json::json!({
        "type": "array",
        "items": {"type": "string"},
        "description": WARNINGS_DESCRIPTION,
    })
}

/// Adds the optional `warnings` property to every object-shaped result variant: the root, or each
/// `oneOf`/`anyOf`/`allOf` alternative (following local `$ref`s into `definitions`). A property the mirror
/// already declares is kept as the mirror wrote it.
fn add_warnings(root: &mut Value) {
    fn collect(root: &Value, node: &Value, ptr: String, out: &mut Vec<String>, depth: u8) {
        if let Some(name) = node
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|r| r.strip_prefix("#/definitions/"))
        {
            let p = format!("/definitions/{name}");
            if depth < 4 {
                if let Some(target) = root.pointer(&p) {
                    collect(root, target, p, out, depth + 1);
                }
            }
            return;
        }
        if node.get("properties").is_some() && !out.contains(&ptr) {
            out.push(ptr.clone());
        }
        // `allOf` appears when schemars wraps a `$ref` to attach a variant's doc comment.
        for key in ["oneOf", "anyOf", "allOf"] {
            if let Some(Value::Array(alts)) = node.get(key) {
                for (i, alt) in alts.iter().enumerate() {
                    collect(root, alt, format!("{ptr}/{key}/{i}"), out, depth + 1);
                }
            }
        }
    }
    let mut targets = Vec::new();
    collect(root, root, String::new(), &mut targets, 0);
    for t in targets {
        if let Some(Value::Object(o)) = root.pointer_mut(&t) {
            if let Some(Value::Object(props)) = o.get_mut("properties") {
                props
                    .entry("warnings".to_string())
                    .or_insert_with(warnings_property);
            }
        }
    }
}

fn build<T: JsonSchema>(title: String, description: &str) -> Value {
    let settings = SchemaSettings::draft07();
    let schema = settings.into_generator().into_root_schema_for::<T>();
    let mut v = serde_json::to_value(&schema).expect("schema serializes");
    if let Some(obj) = v.as_object_mut() {
        obj.insert("title".into(), Value::String(title));
        obj.insert("description".into(), Value::String(description.into()));
    }
    strip_numeric_formats(&mut v);
    strip_null_from_omitted(&mut v);
    v
}

/// The result schema for `method`, generated from the mirror type `T`.
fn schema_of<T: JsonSchema>(method: &str, description: &str) -> Value {
    let mut v = build::<T>(format!("{method} result"), description);
    add_warnings(&mut v);
    sort_keys(v)
}

/// The progress-frame schema for `method`, generated from the mirror type `T` (a `oneOf` over the
/// frame shapes the method emits).
fn progress_schema_of<T: JsonSchema>(method: &str, description: &str) -> Value {
    sort_keys(build::<T>(format!("{method} progress frame"), description))
}

/// schemars renders `Option<T>` as nullable (`["boolean", "null"]`), but every optional field in
/// the contract types is *omitted* by the handlers when absent (`skip_serializing_if`), never sent
/// as `null`. Fields that are present-but-null use [`Nullable`] and are `required`. So for every
/// property that is not `required`, drop the `null` alternative: an explicit `null` on an
/// omitted-only field then fails validation, and generated consumer types are `T | undefined`
/// rather than `T | null | undefined`.
fn strip_null_from_omitted(v: &mut Value) {
    match v {
        Value::Object(m) => {
            let required: Vec<String> = m
                .get("required")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|r| r.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            if let Some(Value::Object(props)) = m.get_mut("properties") {
                for (name, prop) in props.iter_mut() {
                    if !required.contains(name) {
                        drop_null_alternative(prop);
                    }
                }
            }
            m.values_mut().for_each(strip_null_from_omitted);
        }
        Value::Array(a) => a.iter_mut().for_each(strip_null_from_omitted),
        _ => {}
    }
}

/// Remove `null` from one property schema: `type: [T, "null"]` becomes `type: T`, and
/// `anyOf: [X, {type: null}]` collapses to `X` (merged into the property so its description and
/// other annotations are kept).
fn drop_null_alternative(prop: &mut Value) {
    let Some(obj) = prop.as_object_mut() else {
        return;
    };
    if let Some(Value::Array(types)) = obj.get_mut("type") {
        types.retain(|t| t != "null");
        if types.len() == 1 {
            let only = types.remove(0);
            obj.insert("type".into(), only);
        }
    }
    if let Some(Value::Array(alts)) = obj.get_mut("anyOf") {
        alts.retain(|a| a.get("type") != Some(&Value::String("null".into())));
        if alts.len() == 1 {
            let only = alts.remove(0);
            obj.remove("anyOf");
            if let Value::Object(inner) = only {
                for (k, val) in inner {
                    obj.insert(k, val);
                }
            }
        }
    }
}

/// schemars annotates integers with `format: uint64` etc., which no consumer tool needs and some
/// warn about; the `integer` type and `minimum` carry the meaning.
fn strip_numeric_formats(v: &mut Value) {
    match v {
        Value::Object(m) => {
            let numeric = matches!(
                m.get("format").and_then(Value::as_str),
                Some(
                    "uint"
                        | "uint8"
                        | "uint16"
                        | "uint32"
                        | "uint64"
                        | "int8"
                        | "int16"
                        | "int32"
                        | "int64"
                        | "float"
                        | "double"
                )
            );
            if numeric {
                m.remove("format");
            }
            m.values_mut().for_each(strip_numeric_formats);
        }
        Value::Array(a) => a.iter_mut().for_each(strip_numeric_formats),
        _ => {}
    }
}

/// `serde_json` is built with `preserve_order`; sort keys so output is deterministic.
pub fn sort_keys(v: Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut entries: Vec<(String, Value)> = m.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            let mut out = Map::new();
            for (k, val) in entries {
                out.insert(k, sort_keys(val));
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(a.into_iter().map(sort_keys).collect()),
        other => other,
    }
}

/// Every published *result* schema as `(method, schema)`, in dispatch-table order. Methods whose
/// mirror is missing are absent; `tests/it/contract_completeness.rs` turns that into a failure.
pub fn generate() -> Vec<(&'static str, Value)> {
    generate_kind(Kind::Result)
}

/// Every published *progress-frame* schema, for the methods that stream.
pub fn generate_progress() -> Vec<(&'static str, Value)> {
    generate_kind(Kind::Progress)
}

fn generate_kind(kind: Kind) -> Vec<(&'static str, Value)> {
    let mut all: Vec<(&'static str, Value)> = Vec::new();
    match kind {
        Kind::Result => {
            all.extend(seven());
            all.extend(episodes::schemas());
            all.extend(graph::schemas());
            all.extend(mutations::schemas());
            all.extend(wal::schemas());
            all.extend(maintenance::schemas());
        }
        Kind::Progress => all.extend(progress::schemas()),
        Kind::Params => {}
    }
    let mut ordered = Vec::with_capacity(all.len());
    for m in methods() {
        if let Some(i) = all.iter().position(|(n, _)| *n == m) {
            ordered.push(all.swap_remove(i));
        }
    }
    assert!(
        all.is_empty(),
        "{} schemas generated for methods not in methods::METHODS: {:?}",
        kind.name(),
        all.iter().map(|(n, _)| *n).collect::<Vec<_>>()
    );
    ordered
}

/// The seven result schemas published by #852.
fn seven() -> Vec<(&'static str, Value)> {
    vec![
        (
            "health_check",
            schema_of::<health::HealthCheckResult>(
                "health_check",
                "Result of the health_check method: healthy, degraded or busy.",
            ),
        ),
        (
            "knowledge_find_entities",
            schema_of::<find::FindEntitiesResult>(
                "knowledge_find_entities",
                "Result of knowledge_find_entities.",
            ),
        ),
        (
            "knowledge_find_relationships",
            schema_of::<find::FindRelationshipsResult>(
                "knowledge_find_relationships",
                "Result of knowledge_find_relationships.",
            ),
        ),
        (
            "knowledge_lint",
            schema_of::<lint::LintResult>(
                "knowledge_lint",
                "Result of knowledge_lint: findings discriminated by category (and reason).",
            ),
        ),
        (
            "knowledge_process_chunk",
            schema_of::<process_chunk::ProcessChunkResult>(
                "knowledge_process_chunk",
                "Result of knowledge_process_chunk.",
            ),
        ),
        (
            "knowledge_search_passages",
            schema_of::<passages::SearchPassagesResult>(
                "knowledge_search_passages",
                "Result of knowledge_search_passages.",
            ),
        ),
        (
            "knowledge_status",
            schema_of::<status::StatusResult>(
                "knowledge_status",
                "Result of knowledge_status: degraded (database not open), queryable, or \
                 open-but-not-queryable.",
            ),
        ),
    ]
}

/// The committed file content for a schema: 2-space pretty JSON with a trailing newline.
pub fn render(schema: &Value) -> String {
    let mut s = serde_json::to_string_pretty(schema).expect("schema serializes");
    s.push('\n');
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn contract_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contract")
    }

    fn all_generated() -> Vec<(Kind, &'static str, Value)> {
        let mut v: Vec<(Kind, &'static str, Value)> = Vec::new();
        for (m, s) in generate() {
            v.push((Kind::Result, m, s));
        }
        for (m, s) in generate_progress() {
            v.push((Kind::Progress, m, s));
        }
        v
    }

    #[test]
    fn schemas_are_self_contained_draft07() {
        for (kind, m, schema) in all_generated() {
            assert_eq!(
                schema["$schema"], "http://json-schema.org/draft-07/schema#",
                "{m} {kind:?}"
            );
            let text = render(&schema);
            for line in text.lines().filter(|l| l.contains("\"$ref\"")) {
                assert!(
                    line.contains("\"$ref\": \"#/definitions/"),
                    "{m} {kind:?}: non-local $ref: {line}"
                );
            }
        }
    }

    #[test]
    fn progress_schemas_exist_only_for_streaming_methods() {
        for (m, _) in generate_progress() {
            assert!(Kind::Progress.applies_to(m), "{m} does not stream");
        }
    }

    /// Every result schema describes an object (or a union of objects) and carries the optional
    /// `warnings` member.
    #[test]
    fn result_schemas_carry_warnings() {
        for (m, schema) in generate() {
            let text = render(&schema);
            assert!(text.contains("\"warnings\""), "{m}: no `warnings` property");
        }
    }

    /// FR-004: the committed files are exactly what the mirror types generate (results and
    /// progress frames; params are generated in `lcg-service`, from the MCP registry).
    /// `LCG_UPDATE_CONTRACT=1` rewrites them instead of failing.
    #[test]
    fn committed_schemas_match_generated() {
        let dir = contract_dir();
        let update = std::env::var("LCG_UPDATE_CONTRACT").is_ok_and(|v| v == "1");
        let mut stale = Vec::new();
        for (kind, method, schema) in all_generated() {
            let path = dir.join(rel_path(kind, method));
            let want = render(&schema);
            if update {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, &want).unwrap();
                continue;
            }
            match std::fs::read_to_string(&path) {
                Ok(have) if have == want => {}
                _ => stale.push(path.display().to_string()),
            }
        }
        assert!(
            stale.is_empty(),
            "contract schemas are stale or missing: {stale:?}\n\
             regenerate with: LCG_UPDATE_CONTRACT=1 cargo test -p lcg-core --lib contract::"
        );
    }
}
