//! Schema-only types for string fields whose *format* the contract documents (issue #937,
//! FR-015/FR-016). Use them as field types in the mirror structs instead of `String`; they render
//! as `{"type": "string", "description": ..., "pattern": ...}` inline, so a consumer reading the
//! schema alone can tell the format. Nothing here is serialized or on the dispatch path.
//!
//! Timestamps are *documented, not changed*: lbug `TIMESTAMP` columns come back zone-less
//! (`YYYY-MM-DD HH:MM:SS`, UTC), while values lcg formats itself (WAL events, `reference_time`
//! defaults) are RFC 3339 with an offset. Which one a field uses is a fact about that field:
//! pick the type from the *real* output of the handler. A field that can be either stays a plain
//! `String` with a doc comment saying so.

use schemars::{json_schema, JsonSchema};

/// A `TIMESTAMP` as the database renders it: UTC, `YYYY-MM-DD HH:MM:SS`, with a `.ffffff`
/// fraction only when non-zero, and **no timezone offset**.
pub(crate) struct ZonelessTimestamp;

impl JsonSchema for ZonelessTimestamp {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ZonelessTimestamp".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        json_schema!({
            "type": "string",
            "description": "UTC timestamp `YYYY-MM-DD HH:MM:SS` (a `.ffffff` fraction only when \
                            non-zero). Zone-less: there is no `Z` or offset; the value is UTC.",
            "pattern": "^\\d{4}-\\d{2}-\\d{2}[ T]\\d{2}:\\d{2}:\\d{2}(\\.\\d{1,9})?$"
        })
    }
}

/// An RFC 3339 timestamp **with** a zone offset (`Z` or `+00:00`), as lcg formats it itself.
pub(crate) struct OffsetTimestamp;

impl JsonSchema for OffsetTimestamp {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        "OffsetTimestamp".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        json_schema!({
            "type": "string",
            "description": "RFC 3339 timestamp with a zone offset, e.g. \
                            `2026-01-01T00:00:00.000000+00:00` or `...Z`.",
            "pattern": "^\\d{4}-\\d{2}-\\d{2}T\\d{2}:\\d{2}:\\d{2}(\\.\\d+)?(Z|[+-]\\d{2}:\\d{2})$"
        })
    }
}

/// An episode's `source_description` (and the entries of `source_descriptions`).
pub(crate) struct SourceDescription;

impl JsonSchema for SourceDescription {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SourceDescription".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        json_schema!({
            "type": "string",
            "description": "Provenance label of an episode. For chunks written by \
                            `knowledge_process_chunk` and document ingest it is \
                            `<source_file>:<chunk_id>` (source_file + \":\" + chunk_id, ADR-0853). \
                            For `knowledge_add_episode` it is whatever the caller supplied, \
                            free-form, and may be empty."
        })
    }
}
