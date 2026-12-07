//! Result schemas for the graph methods (issue #937, ADR-0937). See `contract/mod.rs`.
//!
//! Covers the graph reads: entity/edge dumps by group or uuid, entity resolution, the paged
//! listings, neighbourhood and walk reads, the correction reads, raw Cypher, the effective
//! ontology and the static capabilities report.

use super::{schema_of, Nullable, OffsetTimestamp, SourceDescription, ZonelessTimestamp};
use schemars::JsonSchema;
use serde_json::Value;

// ── shared entity / edge shapes ──────────────────────────────────────────────────────────────

/// One entity (`Entity` node) as the graph reads serialize it. Embeddings are never included.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct GraphEntity {
    /// Entity UUID.
    pub uuid: String,
    /// Entity name as stored (case preserved).
    pub name: String,
    /// Group the entity belongs to.
    pub group_id: String,
    /// Type labels, always starting with the `Entity` root label.
    pub labels: Vec<String>,
    /// The single identity-bearing kind (issue #615); always one of `labels`, never empty.
    pub kind: String,
    /// Database `TIMESTAMP` the entity was created at (caller-supplied event time).
    pub created_at: ZonelessTimestamp,
    /// Service-clock time the entity was first written (issue #673), same zone-less format as
    /// `created_at`; the empty string for a row written before the column existed.
    pub ingested_at: String,
    /// Entity summary text.
    pub summary: String,
    /// JSON object serialized as a string.
    pub attributes: String,
    /// UUIDs of the episodes that mention the entity, newest first: at most `mentions_limit`
    /// (default 20, maximum 500); see `mention_count` for the total. Populated only by reads that
    /// enrich it (`knowledge_get_entity_neighbors`, `knowledge_list_entities`,
    /// `knowledge_get_entities_by_source`); empty for `knowledge_get_nodes_by_group` and
    /// `knowledge_resolve_entity`. With `fields` (or `node_fields`), only the named keys are
    /// present.
    pub episode_uuids: Vec<String>,
    /// `source_description` of each mentioning episode, index-aligned with `episode_uuids` when
    /// both are populated; empty otherwise.
    pub source_descriptions: Vec<SourceDescription>,
    /// Alternative names the entity answers to (issue #959): recorded by
    /// merging entities or a `same_as` correction (the merged-away names) or supplied through
    /// `knowledge_assert_entity`. A short-name merge records none.
    /// Empty when none, including for every entity written before aliases existed.
    pub aliases: Vec<String>,
    /// Total number of mentioning episodes (issue #1033), however many `episode_uuids` lists.
    /// Absent on reads that never populate mentions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mention_count: Option<u64>,
    /// Present (`true`) only when `episode_uuids` was cut to `mentions_limit`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mentions_truncated: Option<bool>,
}

/// One entity of a `knowledge_list_entities` page. With the `fields` parameter only the
/// requested keys are present, so every key is optional here; without `fields` (the default)
/// every key is present and has the meaning documented on `GraphEntity`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ListedEntity {
    /// Entity UUID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    /// Entity name as stored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Group the entity belongs to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    /// Type labels, always starting with the `Entity` root label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub labels: Option<Vec<String>>,
    /// The single identity-bearing kind; always one of `labels`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Database `TIMESTAMP` the entity was created at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<ZonelessTimestamp>,
    /// Service-clock write time, zone-less like `created_at`; empty for a legacy row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ingested_at: Option<String>,
    /// Entity summary text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// JSON object serialized as a string.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attributes: Option<String>,
    /// UUIDs of the episodes that mention the entity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode_uuids: Option<Vec<String>>,
    /// `source_description` of each mentioning episode, index-aligned with `episode_uuids`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_descriptions: Option<Vec<SourceDescription>>,
    /// Alternative names the entity answers to (issue #959); empty when none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aliases: Option<Vec<String>>,
    /// Total number of mentioning episodes (issue #1033), however many `episode_uuids` lists.
    /// Absent on reads that never populate mentions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mention_count: Option<u64>,
    /// Present (`true`) only when `episode_uuids` was cut to `mentions_limit`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mentions_truncated: Option<bool>,
}

/// Stored supersession state of a fact (present only when it has been superseded).
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct GraphSupersession {
    /// Why belief ended: `corrected` (revision or removal: the fact was never true),
    /// `document_superseded` (true until the replacing document took effect) or
    /// `document_removed` (the document was retired with no replacement: true until
    /// `superseded_at`).
    pub cause: String,
    /// When the producing episode's supersession was recorded (RFC 3339, UTC, microseconds).
    pub superseded_at: OffsetTimestamp,
    /// The superseding document; present only for `document_superseded`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_by_document: Option<String>,
    /// When the fact stopped being true in the world (RFC 3339): the document's effective date,
    /// or `superseded_at` for `document_removed`. Absent for a plain correction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_force_until: Option<OffsetTimestamp>,
    /// When the document supersession was recorded (RFC 3339); present only with a document
    /// supersession record.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<OffsetTimestamp>,
}

/// The `belief` annotation attached to each edge when `believed_only` or `as_of` was passed.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct GraphBelief {
    /// `believed`, `superseded`, `legacy`, `support_deleted` or `not_yet_ingested`.
    pub state: String,
    /// Whether the fact counts as believed at the evaluated instant (`believed` and `legacy`
    /// do).
    pub believed: bool,
    /// The episodes that produced the fact (may be empty for an assertion or a legacy row).
    pub producing_episode_uuids: Vec<String>,
    /// `assertion` or `cross_group` for a fact with no producing episode; omitted otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warrant: Option<String>,
    /// `text` or `reference_time`: where an extracted fact's `valid_at` came from; omitted when
    /// not applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_at_source: Option<String>,
    /// Whether the fact was true in the world at the evaluated instant (issue #707),
    /// independent of `believed`; `null` when it was corrected and so never true.
    pub in_force: Nullable<bool>,
    /// Present only when every surviving producing episode has been superseded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supersession: Option<GraphSupersession>,
}

/// One `RELATES_TO` fact as the graph reads serialize it. It carries no `expired_at`. The
/// embedding is never included.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct GraphEdge {
    /// Edge UUID.
    pub uuid: String,
    /// The edge's stored name (`RelatesToNode_.name`): `<source name> → <target name>` for an
    /// extracted edge, not the reclassifiable `relation_type`.
    pub name: String,
    /// UUID of the source entity.
    pub source_node_uuid: String,
    /// UUID of the target entity.
    pub target_node_uuid: String,
    /// Group the edge belongs to.
    pub group_id: String,
    /// The fact text.
    pub fact: String,
    /// Database `TIMESTAMP` the edge was created at (caller-supplied event time).
    pub created_at: ZonelessTimestamp,
    /// Service-clock time the edge was first written (issue #673), zone-less like `created_at`;
    /// the empty string for a row written before the column existed.
    pub ingested_at: String,
    /// When the fact became true in the world, or `null` when unknown. Database `TIMESTAMP`.
    pub valid_at: Nullable<ZonelessTimestamp>,
    /// When the fact stopped being true, or `null` while it still holds. Database `TIMESTAMP`.
    pub invalid_at: Nullable<ZonelessTimestamp>,
    /// JSON object serialized as a string.
    pub attributes: String,
    /// The canonical relation type, or `null` for an unclassified edge.
    pub relation_type: Nullable<String>,
    /// Episodes mentioning either endpoint entity (deduplicated): endpoint mentions, NOT
    /// provenance. Use `episodes` (with `episode_source_descriptions`) or
    /// `belief.producing_episode_uuids` for provenance. **Opt-in** (issue #1033): present only
    /// with `include: ["endpoint_mentions"]`, and then populated only by
    /// `knowledge_list_relationships` and `knowledge_get_entity_neighbors` (empty otherwise).
    /// Uncapped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode_uuids: Option<Vec<String>>,
    /// `source_description` of each episode in `episode_uuids`; present only with the include.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_descriptions: Option<Vec<SourceDescription>>,
    /// The producing episode(s): provenance. Omitted when empty, and not read by every method;
    /// `knowledge_list_relationships` and `knowledge_get_entity_neighbors` return it, with
    /// `episode_source_descriptions` index-aligned beside it. Unlike `episode_uuids`, these are
    /// the episodes that produced this edge, not the ones that mention its endpoints.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episodes: Option<Vec<String>>,
    /// `source_description` of each episode in `episodes`, index-aligned with it (an episode that
    /// no longer exists, or has no description, gives `""`). Omitted whenever `episodes` is.
    /// Returned by `knowledge_list_relationships` and `knowledge_get_entity_neighbors`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode_source_descriptions: Option<Vec<String>>,
    /// `assertion` or `cross_group` for a fact with no producing episode; omitted otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warrant: Option<String>,
    /// `text` or `reference_time`; omitted when not applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_at_source: Option<String>,
    /// Belief annotation; present only when `believed_only` or `as_of` was passed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub belief: Option<GraphBelief>,
}

// ── dumps and listings ───────────────────────────────────────────────────────────────────────

/// Result of `knowledge_get_nodes_by_group`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct NodesByGroupResult {
    /// Every entity in the requested groups (all groups when `group_ids` is omitted); the
    /// mention-derived `episode_uuids` and `source_descriptions` are always empty here.
    pub nodes: Vec<GraphEntity>,
    /// Number of entries in `nodes`.
    pub count: u64,
    /// Cursor for the next page (issue #1034); `null` on the last page.
    #[serde(default)]
    #[schemars(schema_with = "cursor_or_null")]
    pub next_cursor: Option<String>,
    /// Present (`true`) only when the reply was cut at a node boundary by the response-size
    /// ceiling (`LCG_RESPONSE_MAX_BYTES`); `next_cursor` then continues from the cut.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

/// Result of `knowledge_get_edges_by_uuids`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct EdgesResult {
    /// The matching facts. With `believed_only` (or an `as_of`) the unbelieved ones are dropped.
    pub edges: Vec<GraphEdge>,
    /// Number of entries in `edges`.
    pub count: u64,
}

/// Result of `knowledge_get_edges_by_group` and `knowledge_list_relationships`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct PagedEdgesResult {
    /// The matching facts of this page. With `believed_only` (or an `as_of`) the unbelieved ones
    /// are dropped, so a page may hold fewer than `num_results`.
    pub edges: Vec<GraphEdge>,
    /// Number of entries in `edges`.
    pub count: u64,
    /// Cursor for the next page (issue #1034); `null` on the last page.
    #[serde(default)]
    #[schemars(schema_with = "cursor_or_null")]
    pub next_cursor: Option<String>,
    /// Present (`true`) only when the reply was cut at an edge boundary by the response-size
    /// ceiling (`LCG_RESPONSE_MAX_BYTES`); `next_cursor` then continues from the cut.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

/// `next_cursor` is optional and nullable: omitted unless the request passed `cursor`,
/// `fields` or `name_prefix`, then the cursor of the next page or `null` on the last page.
/// Spelled as a `oneOf` so the omit-only null stripping in `contract::schema_of` keeps `null`.
pub(super) fn cursor_or_null(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "oneOf": [{"type": "string"}, {"type": "null"}],
        "description": "Opaque cursor for the next page, or `null` on the last page. Present \
                        only when the request passed `cursor` (for `knowledge_get_episodes` and \
                        `knowledge_list_entities` also `fields` or `name_prefix`), or when the \
                        reply was cut by the response-size ceiling (`truncated: true`, issue \
                        #1034), which always carries one."
    })
}

/// Result of `knowledge_list_entities`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ListEntitiesResult {
    /// One page of entities, ordered by uuid.
    pub nodes: Vec<ListedEntity>,
    /// Number of entries in `nodes`.
    pub count: u64,
    /// Cursor for the next page.
    #[serde(default)]
    #[schemars(schema_with = "cursor_or_null")]
    pub next_cursor: Option<String>,
    /// Present (`true`) only when the reply was cut at an entity boundary by the response-size
    /// ceiling (`LCG_RESPONSE_MAX_BYTES`, issue #1034); `next_cursor` then continues from the cut.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

/// Result of `knowledge_get_entity_neighbors`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct EntityNeighborsResult {
    /// The `entity_uuid` the request asked about, echoed back.
    pub center_uuid: String,
    /// The neighbouring entities (with `episode_uuids` and `source_descriptions` populated).
    pub nodes: Vec<GraphEntity>,
    /// The facts incident to the entity; filtered by `believed_only` when passed.
    pub edges: Vec<GraphEdge>,
    /// Same as `node_count` (kept for older clients).
    pub count: u64,
    /// Number of entries in `nodes`.
    pub node_count: u64,
    /// Number of entries in `edges`.
    pub edge_count: u64,
    /// Cursor for the next page of edges (issue #1034); `null` on the last page. Present only
    /// when the request passed `cursor`, or the reply was cut by the response-size
    /// ceiling.
    #[serde(default)]
    #[schemars(schema_with = "cursor_or_null")]
    pub next_cursor: Option<String>,
    /// Present (`true`) only when the reply was cut at an edge boundary by the response-size
    /// ceiling (`LCG_RESPONSE_MAX_BYTES`); `next_cursor` then continues from the cut.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

// ── knowledge_entity_context ─────────────────────────────────────────────────────────────────

/// One excerpt of `knowledge_entity_context`: a live episode that mentions the entity.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ContextExcerpt {
    /// The mentioning episode.
    pub episode_uuid: String,
    /// The episode's source file, or `null` for an episode with none recorded.
    pub source_file: Nullable<String>,
    /// The episode's `source_description`.
    pub source_description: SourceDescription,
    /// The episode's `created_at`.
    pub created_at: ZonelessTimestamp,
    /// The episode's `valid_at`.
    pub valid_at: ZonelessTimestamp,
    /// At most `excerpt_chars` characters: the passage around the entity's name (or an alias)
    /// when `anchor` is `mention`, else the episode's leading text. The whole text when the
    /// episode is no longer than `excerpt_chars`.
    pub text: String,
    /// `mention`: `text` is positioned on the first occurrence of the entity's name or an alias.
    /// `start`: no occurrence was found, `text` is the leading text. Attribution never depends
    /// on it: the stored mention decides which episodes are listed.
    pub anchor: String,
}

/// One fact of `knowledge_entity_context`: an edge incident to the entity, with its own
/// provenance and belief, `support` and `corroboration`, and no endpoint mentions.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ContextFact {
    /// Edge UUID.
    pub uuid: String,
    /// The edge's stored name (`RelatesToNode_.name`).
    pub name: String,
    /// UUID of the source entity.
    pub source_node_uuid: String,
    /// UUID of the target entity.
    pub target_node_uuid: String,
    /// Group the edge belongs to.
    pub group_id: String,
    /// The fact text.
    pub fact: String,
    /// Database `TIMESTAMP` the edge was created at (caller-supplied event time).
    pub created_at: ZonelessTimestamp,
    /// Service-clock time the edge was first written (issue #673), zone-less like `created_at`;
    /// the empty string for a row written before the column existed.
    pub ingested_at: String,
    /// When the fact became true in the world, or `null` when unknown.
    pub valid_at: Nullable<ZonelessTimestamp>,
    /// When the fact stopped being true, or `null` while it still holds.
    pub invalid_at: Nullable<ZonelessTimestamp>,
    /// JSON object serialized as a string.
    pub attributes: String,
    /// The canonical relation type, or `null` for an unclassified edge.
    pub relation_type: Nullable<String>,
    /// The producing episode(s): the fact's own provenance. Omitted when the edge has none.
    /// Endpoint mentions (`episode_uuids`, `source_descriptions`) are never part of a fact here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episodes: Option<Vec<String>>,
    /// `source_description` of each episode in `episodes`, index-aligned with it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode_source_descriptions: Option<Vec<String>>,
    /// `assertion` or `cross_group` for a fact with no producing episode; omitted otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warrant: Option<String>,
    /// `text` or `reference_time`; omitted when not applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_at_source: Option<String>,
    /// Belief annotation; always present on this read.
    pub belief: GraphBelief,
    /// Distinct supporting documents per origin, as `knowledge_find_relationships` reports them.
    pub support: super::find::Support,
    /// Distinct corroborating documents (primary plus external).
    pub corroboration: u64,
}

/// One neighbour of `knowledge_entity_context`: the entity at the other end of one or more of the
/// returned facts, with capped mentions.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ContextNeighbor {
    #[serde(flatten)]
    pub entity: GraphEntity,
    /// Every relation type that links it to the focus entity among the returned facts
    /// (the fact's `relation_type`, else its `name`), sorted and de-duplicated.
    pub relation_types: Vec<String>,
}

/// `{total, returned, truncated}` of one list.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ContextCount {
    /// How many items exist. For `facts`, a lower bound when `facts_window_exceeded`.
    pub total: u64,
    /// How many the list holds.
    pub returned: u64,
    /// `true` when the list holds fewer items than exist (always `true` for `facts` when
    /// `facts_window_exceeded`).
    pub truncated: bool,
}

/// The per-list counts of `knowledge_entity_context`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ContextCounts {
    pub excerpts: ContextCount,
    pub facts: ContextCount,
    pub neighbors: ContextCount,
}

/// A continuation hint: the existing read to call, and its params.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ContextNextHint {
    /// `knowledge_get_episodes` (excerpts), `knowledge_list_relationships` (facts) or
    /// `knowledge_get_entity_neighbors` (neighbours).
    pub method: String,
    /// The params to call it with. The excerpts hint carries a `cursor` that continues after the
    /// last returned excerpt; the others restart their own paged read (de-duplicate by `uuid`).
    pub params: Value,
}

/// Hints for the lists that were cut; a key is present exactly when that list is `truncated`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ContextNext {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excerpts: Option<ContextNextHint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub facts: Option<ContextNextHint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub neighbors: Option<ContextNextHint>,
}

/// The effective limits of the call, after clamping.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ContextLimits {
    pub max_excerpts: u64,
    pub max_facts: u64,
    pub max_neighbors: u64,
    pub excerpt_chars: u64,
    pub mentions_limit: u64,
}

/// Result of `knowledge_entity_context`. `found: false` (an unresolved name, an unknown uuid, an
/// entity outside `group_ids`) carries `entity: null` and empty lists.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct EntityContextResult {
    /// Whether the entity was found.
    pub found: bool,
    /// The focus entity with capped mentions (`mention_count` counts every mentioning episode,
    /// superseded included, as on the other entity reads); `null` when not found.
    pub entity: Nullable<GraphEntity>,
    /// The newest live mentioning episodes, newest first.
    pub excerpts: Vec<ContextExcerpt>,
    /// The entity's top facts (either direction), ranked by belief, then `corroboration`
    /// descending, then `created_at` descending, then `uuid` descending.
    pub facts: Vec<ContextFact>,
    /// The distinct entities at the other end of the returned facts.
    pub neighbors: Vec<ContextNeighbor>,
    /// Total, returned and cut flag of each list.
    pub counts: ContextCounts,
    /// `true` when any list was cut.
    pub truncated: bool,
    /// Continuation hints for the cut lists.
    pub next: ContextNext,
    /// The effective limits. Omitted only when the reply had to be squeezed to its minimum form
    /// by the response-size ceiling.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limits: Option<ContextLimits>,
    /// The instant belief and liveness were evaluated at (`as_of`, default now).
    pub as_of: OffsetTimestamp,
    /// Present (`true`) only when the entity has more than 500 incident edges: facts were ranked
    /// over the newest 500, and `counts.facts.total` is a lower bound.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub facts_window_exceeded: Option<bool>,
}

// ── knowledge_resolve_entity ─────────────────────────────────────────────────────────────────

fn const_true(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "type": "boolean", "const": true })
}

fn const_false(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "type": "boolean", "const": false })
}

fn null_only(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "type": "null" })
}

/// `knowledge_resolve_entity` found an entity (a `Merged` tombstone is followed to its
/// canonical entity).
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ResolveFound {
    /// Always `true` in this shape.
    #[schemars(schema_with = "const_true")]
    pub found: bool,
    /// The resolved entity (mention-derived `episode_uuids` and `source_descriptions` are not
    /// populated).
    pub node: GraphEntity,
}

/// `knowledge_resolve_entity` found no entity of that name in the group.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ResolveNotFound {
    /// Always `false` in this shape.
    #[schemars(schema_with = "const_false")]
    pub found: bool,
    /// Always `null` in this shape.
    #[schemars(schema_with = "null_only")]
    pub node: Option<GraphEntity>,
}

/// Result of `knowledge_resolve_entity`: told apart by the `found` flag.
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
pub enum ResolveEntityResult {
    Found(ResolveFound),
    NotFound(ResolveNotFound),
}

// ── correction reads ─────────────────────────────────────────────────────────────────────────

/// The episode a correction read is about.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct CorrectionEpisode {
    /// Episode UUID.
    pub uuid: String,
    /// Episode name (the chunk id for chunk-written episodes).
    pub name: String,
    /// Group of the episode.
    pub group_id: String,
    /// When the episode was ingested (RFC 3339, UTC, microseconds), or `null` when unknown.
    pub ingested_at: Nullable<OffsetTimestamp>,
    /// When the episode was superseded (RFC 3339), or `null` when it has not been.
    pub superseded_at: Nullable<OffsetTimestamp>,
    /// Why it was superseded, e.g. `revision`, `chunk_removed`, `document_superseded` or
    /// `document_removed`; `null` when it has not been.
    pub reason: Nullable<String>,
}

/// The revision that replaced a superseded episode.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct CorrectionReplacement {
    /// The direct superseder (the final unit of the revision).
    pub superseded_by: String,
    /// Every unit of the revision, ordered by ingest time (earlier units of a split revision
    /// first).
    pub unit_episode_uuids: Vec<String>,
}

/// A fact the old episode supported that its replacement does not.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct RemovedFact {
    /// Edge UUID.
    pub uuid: String,
    /// Source entity UUID.
    pub source_node_uuid: String,
    /// Target entity UUID.
    pub target_node_uuid: String,
    /// The edge's stored name (`RelatesToNode_.name`): `<source> → <target>` for an extracted edge.
    pub name: String,
    /// The fact text.
    pub fact: String,
    /// The edge's producing episode UUIDs (may be empty).
    pub episodes: Vec<String>,
    /// `true` when another live producing episode outside the replacement still supports the
    /// fact, so it left the replacement but is still believed.
    pub still_believed: bool,
}

/// A fact the replacement supports that the old episode did not.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct AddedFact {
    /// Edge UUID.
    pub uuid: String,
    /// Source entity UUID.
    pub source_node_uuid: String,
    /// Target entity UUID.
    pub target_node_uuid: String,
    /// The edge's stored name (`RelatesToNode_.name`): `<source> → <target>` for an extracted edge.
    pub name: String,
    /// The fact text.
    pub fact: String,
    /// The edge's producing episode UUIDs (may be empty).
    pub episodes: Vec<String>,
}

/// Result of `knowledge_get_correction_changes`. For an episode that was never superseded
/// (`status: "not_superseded"`) `replacement` is `null` and both lists are empty; for
/// `chunk_removed` (superseded with no replacement) `replacement` is `null` and `added` is empty.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct CorrectionChangesResult {
    /// `superseded` or `not_superseded`.
    pub status: String,
    /// The episode asked about.
    pub episode: CorrectionEpisode,
    /// The replacing revision; `null` when `status` is `not_superseded` or the episode was
    /// removed without a replacement.
    pub replacement: Nullable<CorrectionReplacement>,
    /// Facts only the old episode supports, ordered by uuid.
    pub removed: Vec<RemovedFact>,
    /// Number of entries in `removed`.
    pub removed_count: u64,
    /// Facts only the replacement supports, ordered by uuid.
    pub added: Vec<AddedFact>,
    /// Number of entries in `added`.
    pub added_count: u64,
    /// Human-readable caveat about how facts are matched.
    pub note: String,
}

/// The belief interval of the edge (the period during which the graph believed the fact).
/// Discriminated by `state`.
#[derive(JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
#[allow(dead_code)]
pub enum AffectedInterval {
    /// A producing episode is still live: the interval has no end and affected work is not
    /// defined.
    Open {
        /// Always `still_believed`.
        cause: String,
        /// Human-readable explanation.
        detail: String,
    },
    /// No interval was recorded.
    NoRecord {
        /// `legacy` (pre-#705 row), `support_deleted` (every producing episode was hard-deleted)
        /// or `pending` (every surviving producer is an uncommitted document revision).
        cause: String,
        /// Human-readable explanation.
        detail: String,
    },
    /// A warranted (directly asserted) fact: believed until a retraction primitive exists.
    NotDefined {
        /// Always `warranted`.
        cause: String,
        /// Human-readable explanation.
        detail: String,
    },
    /// The belief ended: `[start, end)`.
    Closed {
        /// When belief began: the edge's ingest time (RFC 3339, UTC, microseconds).
        start: OffsetTimestamp,
        /// When belief ended: the correction that closed it (RFC 3339, UTC, microseconds).
        end: OffsetTimestamp,
        /// `true` when the end was derived from the edge's surviving (not hard-deleted) support.
        derived_from_surviving_support: bool,
    },
}

/// An episode ingested inside the belief interval that mentions one of the edge's endpoints.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct AffectedCandidate {
    /// Episode UUID.
    pub uuid: String,
    /// Episode name.
    pub name: String,
    /// When the episode was ingested (RFC 3339, UTC, microseconds).
    pub ingested_at: OffsetTimestamp,
    /// The episode's `source_description`.
    pub source_description: SourceDescription,
    /// Which of the edge's endpoint entities (uuids) the episode mentions.
    pub matched_entity_uuids: Vec<String>,
    /// The episode's stored source file; omitted on a legacy episode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_file: Option<String>,
    /// The episode's chunk id; omitted on a legacy episode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunk_id: Option<String>,
}

/// Result of `knowledge_get_affected_work`. `candidates` is empty unless `interval.state` is
/// `closed`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct AffectedWorkResult {
    /// The edge asked about.
    pub edge_uuid: String,
    /// The edge's group.
    pub group_id: String,
    /// The edge's belief interval.
    pub interval: AffectedInterval,
    /// Always `entity_overlap`: candidates are matched by entity overlap, not recorded
    /// dependence.
    pub basis: String,
    /// Episodes ingested inside the interval that mention an endpoint, ordered by ingest time.
    pub candidates: Vec<AffectedCandidate>,
    /// Number of entries in `candidates`.
    pub count: u64,
    /// Human-readable caveat: candidates are not proven dependents.
    pub note: String,
}

// ── knowledge_query_cypher / capabilities ────────────────────────────────────────────────────

/// Result of `knowledge_query_cypher`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct QueryCypherResult {
    /// One entry per result row, one string per returned column, rendered by the database
    /// (every value, including numbers, lists and `NULL`, is its string form). Empty for a
    /// statement that returns nothing.
    pub rows: Vec<Vec<String>>,
}

/// Result of `knowledge_capabilities`: static build information, available in degraded mode.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct CapabilitiesResult {
    /// The crate version, as `--version` reports it.
    pub server_version: String,
    /// Socket-protocol compatibility integer, bumped only on a breaking protocol change.
    pub protocol_version: u64,
    /// Stable feature strings (`lower_snake_case`, sorted, append-only).
    pub features: Vec<String>,
    /// Sorted names of every IPC method the dispatcher accepts.
    pub methods: Vec<String>,
    /// The read limits in force (issue #1034, feature `read_paging`).
    pub limits: CapabilitiesLimits,
}

/// Read limits reported by `knowledge_capabilities` (issue #1034).
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct CapabilitiesLimits {
    /// Byte ceiling on any read reply, as configured (`LCG_RESPONSE_MAX_BYTES`, default 16 MiB).
    /// A pageable read over it is cut with `truncated: true`; any other fails `response_too_large`.
    pub response_max_bytes: u64,
    /// The environment variable that sets `response_max_bytes`.
    pub response_max_bytes_setting: String,
    /// Row ceiling: always `null`, the page size (`max_page_size`) is the row bound.
    pub row_ceiling: Nullable<u64>,
    /// Largest `num_results` a paged call of the reads listed in `default_page_size` accepts; a
    /// larger value is clamped to it. `knowledge_get_episodes` and `knowledge_list_entities` size
    /// their pages with their own parameters and are not clamped.
    pub max_page_size: u64,
    /// Default `num_results` of each read that clamps to `max_page_size`, keyed by method name.
    pub default_page_size: std::collections::BTreeMap<String, u64>,
}

// ── knowledge_get_ontology ───────────────────────────────────────────────────────────────────

/// One declared entity type.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct OntologyEntityType {
    /// Type name.
    pub name: String,
    /// Description, or `null` when none was declared.
    pub description: Nullable<String>,
    /// Parent type name, or `null` for a root type.
    pub parent: Nullable<String>,
    /// Identity-bearing (#616): an entity of this type keeps a distinct `kind`.
    pub identity: bool,
    /// `false` for an assert-only type (#637), omitted from the listing unless
    /// `include_asserted` is set.
    pub extract: bool,
    /// Short-name resolution (#958): a first-name mention resolves to the one longer same-type
    /// name in the same episode. Not inherited through `parent`.
    pub short_name_resolution: bool,
}

/// One declared relation type.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct OntologyRelationType {
    /// Type name (SCREAMING_SNAKE_CASE).
    pub name: String,
    /// Description, or `null` when none was declared.
    pub description: Nullable<String>,
    /// Declared source entity types; empty means any type.
    pub source_type: Vec<String>,
    /// Declared target entity types; empty means any type.
    pub target_type: Vec<String>,
    /// Names that read this relation backwards: they resolve to this type with source and
    /// target swapped.
    pub inverse_aliases: Vec<String>,
    /// Endpoint order carries no meaning.
    pub symmetric: bool,
    /// Exact name variants that map to this type.
    pub aliases: Vec<String>,
    /// Lowercase keywords for fuzzy name matching.
    pub keywords: Vec<String>,
    /// `false` for an assert-only relation (#637), omitted from the listing unless
    /// `include_asserted` is set.
    pub extract: bool,
    /// Effective `literal_object` (#950): whether a literal-object self-loop may be stored on
    /// this relation. Defaults to `true`, `false` for a `symmetric` relation.
    pub literal_object: bool,
    /// `true` for the one relation that receives value self-loops from relations with
    /// `literal_object: false` (#950).
    pub literal_target: bool,
}

/// Result of `knowledge_get_ontology`: the effective ontology of a group (group file, then
/// workspace, then none). With no ontology the type lists are empty and `has_ontology` is false.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct OntologyResult {
    /// Whether an ontology is in effect for the group.
    pub has_ontology: bool,
    /// `open` or `strict`; `free-form` when there is no ontology.
    pub mode: String,
    /// Semantic content hash of the whole ontology (independent of `include_asserted`), or
    /// `none` when there is no ontology.
    pub ontology_hash: String,
    /// Number of entries in `entity_types`.
    pub entity_type_count: u64,
    /// The declared entity types (assert-only ones only with `include_asserted`).
    pub entity_types: Vec<OntologyEntityType>,
    /// Number of entries in `relation_types`.
    pub relation_type_count: u64,
    /// The declared relation types (assert-only ones only with `include_asserted`).
    pub relation_types: Vec<OntologyRelationType>,
    /// The group the ontology was resolved for (the request's `group_id`, or the default
    /// group).
    pub group_id: String,
    /// The request's `include_asserted`, echoed back.
    pub include_asserted: bool,
}

// ── knowledge_walk ───────────────────────────────────────────────────────────────────────────

/// A resolved walk start entity.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct WalkStartEntity {
    /// Entity UUID.
    pub uuid: String,
    /// Entity name.
    pub name: String,
    /// Primary entity type: the last label that is not the `Entity` root; empty when none.
    #[serde(rename = "type")]
    pub entity_type: String,
    /// Group of the entity.
    pub group_id: String,
}

/// One end of a walked edge.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct WalkEndpointOut {
    /// Entity UUID.
    pub uuid: String,
    /// Entity name; empty when the entity could not be read.
    pub name: String,
    /// Primary entity type; empty when none.
    #[serde(rename = "type")]
    pub entity_type: String,
}

/// One edge returned by a hop. The provenance keys (`episodes`, `source_files`,
/// `episodes_truncated`) appear together, and only with `include_provenance`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct WalkEdgeOut {
    /// Edge UUID.
    pub uuid: String,
    /// The edge's relation type, falling back to its name; `null` when it has neither.
    pub relation_type: Nullable<String>,
    /// The fact text.
    pub fact: String,
    /// The edge's source entity.
    pub source: WalkEndpointOut,
    /// The edge's target entity.
    pub target: WalkEndpointOut,
    /// When the fact became true (database `TIMESTAMP`), or `null`.
    pub valid_at: Nullable<ZonelessTimestamp>,
    /// When the fact stopped being true (database `TIMESTAMP`), or `null`. Non-null only in
    /// `history` mode.
    pub invalid_at: Nullable<ZonelessTimestamp>,
    /// Cosine similarity of the hop phrase to the fact, plus the direction bonus when the edge
    /// direction matched.
    pub score: f64,
    /// Whether the edge direction matched the hop's `out`/`in` direction; `null` for an `any`
    /// hop and for a self-loop.
    pub direction_matched: Nullable<bool>,
    /// The edge's endpoint types violate its relation's declared signature.
    pub signature_mismatch: bool,
    /// Live producing episodes in recorded order, at most 20. Present only with
    /// `include_provenance`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episodes: Option<Vec<String>>,
    /// Distinct sources (`source_file`, else the composed `source_description`) of all live
    /// producing episodes, not only the capped list. Present only with `include_provenance`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_files: Option<Vec<String>>,
    /// `true` when more than 20 live producing episodes exist. Present only with
    /// `include_provenance`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episodes_truncated: Option<bool>,
}

/// One executed hop.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct WalkHopOut {
    /// 1-based hop number; the completion hop is the number of planned hops plus one.
    pub hop: u64,
    /// `true` for the automatic completion hop.
    pub completion: bool,
    /// Candidate edges remaining before filtering and orientation dedup.
    pub candidate_count: u64,
    /// Number of entries in `edges`.
    pub count: u64,
    /// The edges the hop kept, best first.
    pub edges: Vec<WalkEdgeOut>,
}

/// Which hops (1-based) had a filter fall back to "all candidates".
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct WalkFallbacksOut {
    /// Hops whose `relation_types` filter matched nothing.
    pub relation_type: Vec<u64>,
    /// Hops whose hard direction filter matched nothing.
    pub direction: Vec<u64>,
    /// Hops whose `answer_type` filter matched nothing.
    pub answer_type: Vec<u64>,
}

/// The walk ran.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct WalkFound {
    /// Always `true` in this shape.
    #[schemars(schema_with = "const_true")]
    pub found: bool,
    /// The request's `start`, echoed back.
    pub start: String,
    /// The groups walked.
    pub group_ids: Vec<String>,
    /// `single`, `list` or `history`.
    pub mode: String,
    /// `soft` or `hard`.
    pub direction_mode: String,
    /// Number of entries in `start_entities`.
    pub start_entity_count: u64,
    /// Every entity `start` resolved to (an ambiguous name starts the walk from all matches).
    pub start_entities: Vec<WalkStartEntity>,
    /// The executed hops, plus the completion hop when it ran.
    pub hops: Vec<WalkHopOut>,
    /// Filters that fell back to "all candidates".
    pub fallbacks: WalkFallbacksOut,
    /// Whether the automatic completion hop ran.
    pub completion_hop_ran: bool,
    /// 1-based hop at which the walk could not move; `null` when it did not dead-end.
    pub dead_end_at: Nullable<u64>,
    /// The walked facts as a human-readable bullet list. On a page of a paged walk (issue #1034)
    /// it covers that page's edges only.
    pub facts_text: String,
    /// Cursor for the next page of edges (issue #1034); `null` on the last page. Present only
    /// when the request passed `cursor`, or the reply was cut by the response-size ceiling.
    #[serde(default)]
    #[schemars(schema_with = "cursor_or_null")]
    pub next_cursor: Option<String>,
    /// Present (`true`) only when the reply was cut at an edge boundary by the response-size
    /// ceiling (`LCG_RESPONSE_MAX_BYTES`); `next_cursor` then continues from the cut.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

/// `start` did not resolve to any entity.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct WalkNotFound {
    /// Always `false` in this shape.
    #[schemars(schema_with = "const_false")]
    pub found: bool,
    /// The request's `start`, echoed back.
    pub start: String,
    /// Human-readable explanation naming `start` and the groups searched.
    pub message: String,
    /// Always empty in this shape.
    pub start_entities: Vec<WalkStartEntity>,
    /// Always 0 in this shape.
    pub start_entity_count: u64,
    /// Always empty in this shape.
    pub hops: Vec<WalkHopOut>,
    /// All empty in this shape.
    pub fallbacks: WalkFallbacksOut,
    /// Always `false` in this shape.
    pub completion_hop_ran: bool,
    /// Always `null` in this shape.
    #[schemars(schema_with = "null_only")]
    pub dead_end_at: Option<u64>,
    /// Always the empty string in this shape.
    pub facts_text: String,
}

/// Result of `knowledge_walk`: told apart by the `found` flag. A walk that resolved its start
/// but found nothing to follow is still `found: true`, with `dead_end_at` set.
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
pub enum WalkResult {
    Found(WalkFound),
    NotFound(WalkNotFound),
}

pub(super) fn schemas() -> Vec<(&'static str, Value)> {
    vec![
        (
            "knowledge_resolve_entity",
            schema_of::<ResolveEntityResult>(
                "knowledge_resolve_entity",
                "Result of knowledge_resolve_entity: the entity a name resolves to in a group, \
                 or `found: false` with a null node.",
            ),
        ),
        (
            "knowledge_get_nodes_by_group",
            schema_of::<NodesByGroupResult>(
                "knowledge_get_nodes_by_group",
                "Result of knowledge_get_nodes_by_group: every entity in the requested groups.",
            ),
        ),
        (
            "knowledge_get_edges_by_group",
            schema_of::<PagedEdgesResult>(
                "knowledge_get_edges_by_group",
                "Result of knowledge_get_edges_by_group: every fact in the requested groups.",
            ),
        ),
        (
            "knowledge_get_edges_by_uuids",
            schema_of::<EdgesResult>(
                "knowledge_get_edges_by_uuids",
                "Result of knowledge_get_edges_by_uuids: the facts with the given uuids.",
            ),
        ),
        (
            "knowledge_get_correction_changes",
            schema_of::<CorrectionChangesResult>(
                "knowledge_get_correction_changes",
                "Result of knowledge_get_correction_changes: the facts a superseded episode \
                 supported that its replacement does not, and the reverse.",
            ),
        ),
        (
            "knowledge_get_affected_work",
            schema_of::<AffectedWorkResult>(
                "knowledge_get_affected_work",
                "Result of knowledge_get_affected_work: for an edge no longer believed, the \
                 episodes ingested inside its belief interval that mention an endpoint.",
            ),
        ),
        (
            "knowledge_query_cypher",
            schema_of::<QueryCypherResult>(
                "knowledge_query_cypher",
                "Result of knowledge_query_cypher: the rows of a raw Cypher statement.",
            ),
        ),
        (
            "knowledge_list_entities",
            schema_of::<ListEntitiesResult>(
                "knowledge_list_entities",
                "Result of knowledge_list_entities: one page of entities.",
            ),
        ),
        (
            "knowledge_list_relationships",
            schema_of::<PagedEdgesResult>(
                "knowledge_list_relationships",
                "Result of knowledge_list_relationships: facts, with the mention-derived \
                 episode lists populated.",
            ),
        ),
        (
            "knowledge_get_entity_neighbors",
            schema_of::<EntityNeighborsResult>(
                "knowledge_get_entity_neighbors",
                "Result of knowledge_get_entity_neighbors: an entity's incident facts and its \
                 neighbouring entities.",
            ),
        ),
        (
            "knowledge_entity_context",
            schema_of::<EntityContextResult>(
                "knowledge_entity_context",
                "Result of knowledge_entity_context: an entity, its newest live excerpts, top \
                 facts and neighbours in one read, or `found: false`.",
            ),
        ),
        (
            "knowledge_walk",
            schema_of::<WalkResult>(
                "knowledge_walk",
                "Result of knowledge_walk: a caller-planned typed walk, or `found: false` when \
                 the start did not resolve.",
            ),
        ),
        (
            "knowledge_get_ontology",
            schema_of::<OntologyResult>(
                "knowledge_get_ontology",
                "Result of knowledge_get_ontology: the effective ontology of a group.",
            ),
        ),
        (
            "knowledge_capabilities",
            schema_of::<CapabilitiesResult>(
                "knowledge_capabilities",
                "Result of knowledge_capabilities: server version, protocol version, feature \
                 strings and the IPC methods the dispatcher accepts.",
            ),
        ),
    ]
}
