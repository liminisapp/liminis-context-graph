//! `knowledge_find_entities` and `knowledge_find_relationships` results.

use super::{Nullable, OffsetTimestamp, SourceDescription, ZonelessTimestamp};
use schemars::JsonSchema;

/// `support` annotation: distinct supporting documents per origin.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct Support {
    pub primary: u64,
    pub external: u64,
    pub derived: u64,
    pub answer: u64,
}

/// Why an entity was returned: the fused score plus each retrieval path's raw evidence.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct EntitySearchEvidence {
    pub rrf_score: f64,
    pub text_match: bool,
    pub bm25_score: Nullable<f64>,
    pub name_similarity: Nullable<f64>,
    pub summary_similarity: Nullable<f64>,
}

/// One entity in `nodes`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct EntityNode {
    pub uuid: String,
    pub name: String,
    pub group_id: String,
    pub labels: Vec<String>,
    pub kind: String,
    /// Zone-less UTC `YYYY-MM-DD HH:MM:SS` (the stored `TIMESTAMP`); for chunk-derived entities it
    /// is the chunk's `reference_time`.
    pub created_at: ZonelessTimestamp,
    /// Zone-less UTC `YYYY-MM-DD HH:MM:SS`: when the service first wrote the record.
    pub ingested_at: ZonelessTimestamp,
    pub summary: String,
    /// JSON object serialized as a string.
    pub attributes: String,
    /// Mentioning episodes. With `include_episodes` (#857) these are the live episodes, newest
    /// first, capped (50, or `mentions_limit`); `episode_uuids` and `source_descriptions` are
    /// then index-aligned. `[]` without it.
    pub episode_uuids: Vec<String>,
    /// One per entry of `episode_uuids`. `<source_file>:<chunk_id>` for chunk writes, free-form for
    /// `knowledge_add_episode`.
    pub source_descriptions: Vec<SourceDescription>,
    /// Alternative names the entity answers to (issue #959); empty when none.
    pub aliases: Vec<String>,
    /// Present only with `include_episodes` (#857): de-duplicated source files, not index-aligned.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_files: Option<Vec<String>>,
    /// Present (`true`) only when `include_episodes` was capped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episodes_truncated: Option<bool>,
    /// Present only with `include_episodes` (issue #1033): the total number of live mentioning
    /// episodes (the same set as `episode_uuids`), however many it lists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mention_count: Option<u64>,
    /// Present (`true`) only when `include_episodes` was capped; the same flag as
    /// `episodes_truncated`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mentions_truncated: Option<bool>,
    pub search: EntitySearchEvidence,
    pub support: Support,
    pub corroboration: u64,
}

#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct FindEntitiesResult {
    pub nodes: Vec<EntityNode>,
    pub count: u64,
    /// Cursor for the next page of the ranked result set (issue #1034); `null` on the last page.
    /// Present only when the request passed `cursor` or `fields`, or the reply was cut by the
    /// response-size ceiling.
    #[serde(default)]
    #[schemars(schema_with = "super::graph::cursor_or_null")]
    pub next_cursor: Option<String>,
    /// Present (`true`) only when the reply was cut at a node boundary by the response-size
    /// ceiling (`LCG_RESPONSE_MAX_BYTES`); `next_cursor` then continues from the cut.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

/// Why a fact was returned.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct EdgeSearchEvidence {
    pub rrf_score: f64,
    pub text_match: bool,
    pub bm25_score: Nullable<f64>,
    pub fact_similarity: Nullable<f64>,
}

/// Supersession state of a fact (only when it has been superseded).
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct Supersession {
    /// `corrected`, `document_superseded` or `document_removed`.
    pub cause: String,
    /// RFC 3339 with offset, microsecond precision, always `Z` (belief time, formatted by lcg).
    pub superseded_at: OffsetTimestamp,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_by_document: Option<String>,
    /// RFC 3339 with offset (`Z`, microseconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_force_until: Option<OffsetTimestamp>,
    /// RFC 3339 with offset (`Z`, microseconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<OffsetTimestamp>,
}

/// Belief annotation, present only when `believed_only` or `as_of` was passed.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct Belief {
    /// `believed`, `superseded`, `legacy`, `support_deleted` or `not_yet_ingested`.
    pub state: String,
    pub believed: bool,
    pub producing_episode_uuids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warrant: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_at_source: Option<String>,
    pub in_force: Nullable<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supersession: Option<Supersession>,
}

/// One fact in `edges`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct RelationshipEdge {
    pub uuid: String,
    pub name: String,
    pub source_node_uuid: String,
    pub target_node_uuid: String,
    pub group_id: String,
    pub fact: String,
    /// Zone-less UTC `YYYY-MM-DD HH:MM:SS`.
    pub created_at: ZonelessTimestamp,
    /// Zone-less UTC `YYYY-MM-DD HH:MM:SS`: when the service first wrote the record.
    pub ingested_at: ZonelessTimestamp,
    /// Zone-less UTC `YYYY-MM-DD HH:MM:SS`; `null` when unknown. A caller-supplied RFC 3339 value
    /// is normalised to UTC and read back in this form.
    pub valid_at: Nullable<ZonelessTimestamp>,
    /// Zone-less UTC `YYYY-MM-DD HH:MM:SS`; `null` while the fact has not ended.
    pub invalid_at: Nullable<ZonelessTimestamp>,
    pub attributes: String,
    pub relation_type: Nullable<String>,
    /// Endpoint mentions: opt-in (issue #1033), present only with
    /// `include: ["endpoint_mentions"]`, and always `[]` on this read (ADR-0012).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode_uuids: Option<Vec<String>>,
    /// `<source_file>:<chunk_id>` for chunk writes, free-form for `knowledge_add_episode`.
    /// Present only with the include.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_descriptions: Option<Vec<SourceDescription>>,
    /// Producing episode(s); omitted when empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episodes: Option<Vec<String>>,
    /// `assertion` or `cross_group`; omitted for extracted edges.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warrant: Option<String>,
    /// `text` or `reference_time`; omitted when not applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_at_source: Option<String>,
    pub search: EdgeSearchEvidence,
    pub support: Support,
    pub corroboration: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub belief: Option<Belief>,
}

#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct FindRelationshipsResult {
    pub edges: Vec<RelationshipEdge>,
    pub count: u64,
    /// Cursor for the next page of the ranked result set (issue #1034); `null` on the last page.
    /// Present only when the request passed `cursor` or `fields`, or the reply was cut by the
    /// response-size ceiling.
    #[serde(default)]
    #[schemars(schema_with = "super::graph::cursor_or_null")]
    pub next_cursor: Option<String>,
    /// Present (`true`) only when the reply was cut at an edge boundary by the response-size
    /// ceiling (`LCG_RESPONSE_MAX_BYTES`); `next_cursor` then continues from the cut.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}
