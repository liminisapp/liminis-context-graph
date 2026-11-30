//! Result schemas for the mutations methods (issue #937, ADR-0937). See `contract/mod.rs`.
//!
//! Covers `knowledge_reload_ontology`, `knowledge_validate_corrections`,
//! `knowledge_apply_corrections`, `knowledge_merge_entities`, `knowledge_add_cross_group_edge`,
//! `knowledge_rebind_pointers`, `knowledge_assert_entity` and `knowledge_assert_relationship`.
//! Every result is a JSON object.

use super::{schema_of, Nullable};
use schemars::JsonSchema;
use serde_json::Value;

// ── knowledge_reload_ontology ────────────────────────────────────────────────

/// The group's ontology drift status after the reload.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ReloadDrift {
    /// The group whose ontology was reloaded (the same value as the result's `group_id`).
    pub group_id: String,
    /// `true` when the ontology the group's existing data was ingested under differs from the
    /// ontology the group now resolves to.
    pub drifted: bool,
    /// Human-readable description of the drift; `null` when `drifted` is `false`.
    pub drift_summary: Nullable<String>,
}

/// Why a reload that succeeded would nevertheless reinterpret existing entities (identity-set
/// guard, ADR-0616). The reload itself is reported as successful; `add_episode` for the group
/// then fails with error code -32003 until the identity-bearing set is restored.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct IdentityRefusal {
    /// Human-readable explanation of the refusal.
    pub message: String,
    /// The first (alphabetically) entity type whose `identity` flag would change.
    pub label: String,
    /// How many existing entities in the group carry that label.
    pub count: u64,
    /// `true` when the `identity` flag is being added to the type, `false` when it is being
    /// removed.
    pub adding: bool,
}

/// Result of `knowledge_reload_ontology`: one group's cached ontology was discarded and
/// re-resolved from its `.lcg/ontology/<group>.yaml`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ReloadOntologyResult {
    /// The group that was reloaded.
    pub group_id: String,
    /// Content hash of the ontology the group had cached before the reload; `null` when the group
    /// had not been resolved yet in this process. The literal `none` is the hash of "no ontology".
    pub previous_hash: Nullable<String>,
    /// Content hash of the ontology the group resolves to now (`none` when it has no ontology).
    pub new_hash: String,
    /// `true` when `new_hash` differs from `previous_hash` (a never-resolved group counts as
    /// changed only if it now resolves to an ontology).
    pub changed: bool,
    /// Drift status of the group after the reload.
    pub drift: ReloadDrift,
    /// Set (non-null) when the reload would reinterpret existing entities; `null` otherwise.
    pub identity_refusal: Nullable<IdentityRefusal>,
}

// ── corrections ──────────────────────────────────────────────────────────────

/// Result of `knowledge_validate_corrections`: the workspace corrections file
/// (`<workspace>/.liminis/knowledge-corrections.yaml`) checked against the graph. The file is
/// always read from that fixed path; the method takes no parameters (a `corrections_file` param
/// is not read and is reported in `warnings`). A `same_as` correction's `aliases` must be a list of
/// entity-name **strings**; a list of objects fails to parse, which is reported here as
/// `valid: false` with a `YAML parse error` entry in `issues`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ValidateCorrectionsResult {
    /// `true` when `issues` is empty. `true` as well when there is no corrections file.
    pub valid: bool,
    /// One-line summary: `No corrections file found`, `All corrections are valid`,
    /// `<n> issue(s) found`, or `Failed to read corrections file` (unreadable or unparseable
    /// YAML, including `aliases` entries that are not strings).
    pub message: String,
    /// Number of corrections in the file (applied and unapplied); 0 when the file is missing or
    /// unreadable.
    pub total_corrections: u64,
    /// How many of those have no `applied_at` yet.
    pub unapplied_corrections: u64,
    /// One human-readable entry per problem found (missing `canonical`/`aliases`/`edge_uuid`,
    /// unknown correction `type`, `canonical_uuid`/`edge_uuid` not in the graph, alias cycles, or
    /// the file's read/parse error). Empty when valid.
    pub issues: Vec<String>,
    /// Validation warnings from the corrections check itself (currently always empty). Notices
    /// about unknown request params are appended here too, as for every method.
    pub warnings: Vec<String>,
}

/// What `knowledge_apply_corrections` did (or, for `dry_run:`, would do) for one correction.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub enum ApplyAction {
    /// A `same_as` correction was applied: the aliases were merged into the canonical entity.
    #[serde(rename = "same_as")]
    SameAs,
    /// A `retract` correction was applied: the edge was invalidated.
    #[serde(rename = "retract")]
    Retract,
    /// Dry run: a `same_as` correction would be applied; nothing was changed.
    #[serde(rename = "dry_run:same_as")]
    DryRunSameAs,
    /// Dry run: a `retract` correction would be applied; nothing was changed.
    #[serde(rename = "dry_run:retract")]
    DryRunRetract,
}

/// One correction that was applied or (dry run) would be applied.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ApplyDetail {
    /// The correction's `id` from the corrections file.
    pub id: String,
    /// What was done.
    pub action: ApplyAction,
}

/// Result of `knowledge_apply_corrections`: the workspace corrections file
/// (`<workspace>/.liminis/knowledge-corrections.yaml`; no other file is read) applied to the
/// graph. `aliases` of a `same_as` correction are entity-name strings; objects make the file
/// unparseable and the call fails with `success: false` and a `Failed to read corrections file`
/// entry in `errors`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ApplyCorrectionsResult {
    /// `true` when `errors` is empty (also when there is no file or it has no corrections).
    pub success: bool,
    /// Number of corrections applied. Always 0 on a dry run.
    pub applied: u64,
    /// Number of corrections skipped because they already carry `applied_at`.
    pub skipped: u64,
    /// One entry per correction that failed (`Correction '<id>': ...`), or the file's read/parse
    /// failure (`Failed to read corrections file: ...`).
    pub errors: Vec<String>,
    /// One entry per correction that was applied, or on a dry run would be applied.
    pub details: Vec<ApplyDetail>,
    /// Present only when there was nothing to do: `No corrections file found` or
    /// `Corrections file is empty`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

// ── knowledge_merge_entities ─────────────────────────────────────────────────

/// What a dry-run merge would do with one alias.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct MergeAliasPlan {
    /// The alias entity's UUID.
    pub uuid: String,
    /// The alias entity's name.
    pub name: String,
    /// Active edges that would be moved onto the canonical entity.
    pub active_edges: u64,
    /// Edges that would be invalidated instead of moved because the canonical already has an
    /// equivalent edge (or the move would create a self-loop).
    pub duplicate_edges: u64,
    /// Edges owned by a different group, left untouched.
    pub foreign_edges_skipped: u64,
}

/// The dry-run plan of a merge.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct MergePlanResult {
    /// One entry per not-yet-merged alias that would be merged.
    pub aliases: Vec<MergeAliasPlan>,
    /// Total edges that would be moved onto the canonical entity.
    pub total_edges_rewritten: u64,
    /// Total edges that would be collapsed into existing equivalents.
    pub total_edges_collapsed: u64,
    /// Total edges in other groups that would be left untouched.
    pub total_foreign_edges_skipped: u64,
}

/// Result of `knowledge_merge_entities`: aliases folded into a canonical entity. Failures are
/// reported in-band (`success: false` with `errors`), not as JSON-RPC errors.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct MergeEntitiesResult {
    /// `true` when `errors` holds only soft problems (an alias name or uuid that matched nothing);
    /// `false` on a hard failure (no canonical or aliases supplied, canonical not found, ambiguous
    /// name, foreign group, mixed kinds, write failure).
    pub success: bool,
    /// UUID of the resolved canonical entity. The empty string when the canonical could not be
    /// resolved.
    pub canonical_uuid: String,
    /// Aliases merged (on a dry run, aliases that would be merged).
    pub merged_count: u64,
    /// Aliases skipped because they were already merged.
    pub skipped: u64,
    /// Edges moved onto the canonical entity (on a dry run, that would be).
    pub edges_rewritten: u64,
    /// Edges invalidated instead of moved because the canonical already had an equivalent.
    pub edges_deduplicated: u64,
    /// Edges owned by a different group, left untouched (a merge never writes another group's
    /// data).
    pub foreign_edges_skipped: u64,
    /// Human-readable problems; may be non-empty on a successful merge (unmatched aliases).
    pub errors: Vec<String>,
    /// Present only on a dry run that got as far as planning.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<MergePlanResult>,
}

// ── knowledge_add_cross_group_edge / knowledge_rebind_pointers ───────────────

/// Resolution state of a cross-group pointer.
#[derive(JsonSchema)]
#[serde(rename_all = "lowercase")]
#[allow(dead_code)]
pub enum BindingState {
    /// Resolves to exactly one entity.
    Bound,
    /// No current match in the source group.
    Unbound,
    /// More than one candidate currently matches.
    Ambiguous,
}

/// A semantic pointer to an entity in another group: the assertion (`source_group_id`,
/// `endpoint_name`, optional `endpoint_kind`) plus the cached outcome of the last resolution.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct CrossGroupPointer {
    /// The group the endpoint entity lives in.
    pub source_group_id: String,
    /// Normalized (lower-cased) name of the endpoint entity in that group; this is not
    /// necessarily the spelling the request used.
    pub endpoint_name: String,
    /// Kind assertion; absent when the pointer resolves across all kinds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint_kind: Option<String>,
    /// UUID last resolved to; present only when `binding_state` is `bound`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_uuid: Option<String>,
    /// The source group's applied WAL sequence number at the last resolution (used by
    /// `knowledge_rebind_pointers` for its staleness gate); absent if unrecorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bound_at_seq: Option<u64>,
    /// Resolution state.
    pub binding_state: BindingState,
}

/// The foreign-endpoint pointers of a new cross-group edge.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct CrossGroupPointers {
    /// Pointer for the source endpoint; `null` when the source endpoint was given as a `{uuid}`
    /// in the edge's own group.
    pub src: Nullable<CrossGroupPointer>,
    /// Pointer for the target endpoint; `null` when the target endpoint was given as a `{uuid}`
    /// in the edge's own group.
    pub dst: Nullable<CrossGroupPointer>,
}

/// Result of `knowledge_add_cross_group_edge`: the edge that was created.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct AddCrossGroupEdgeResult {
    /// UUID of the new edge.
    pub uuid: String,
    /// The edge's name (relation label), from the request's `name`.
    pub name: String,
    /// The group that owns the edge (the request's `group_id`).
    pub group_id: String,
    /// UUID of the edge's source entity as currently resolved; the empty string when a foreign
    /// source endpoint is `unbound` or `ambiguous` (the edge is still created).
    pub source_node_uuid: String,
    /// UUID of the edge's target entity as currently resolved; the empty string when a foreign
    /// target endpoint is `unbound` or `ambiguous` (the edge is still created).
    pub target_node_uuid: String,
    /// The edge's fact text, as supplied.
    pub fact: String,
    /// Pointers for whichever endpoints are foreign.
    pub cross_group_pointers: CrossGroupPointers,
}

/// Result of `knowledge_rebind_pointers`: counters for one re-resolution pass over every
/// cross-group pointer whose `source_group_id` matches the request.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct RebindPointersResult {
    /// Pointers actually re-resolved (not skipped by the staleness gate).
    pub checked: u64,
    /// Pointers that now resolve to exactly one entity.
    pub bound: u64,
    /// Pointers left with no match.
    pub unbound: u64,
    /// Pointers with more than one candidate.
    pub ambiguous: u64,
    /// Edges invalidated because rebinding made both endpoints the same entity.
    pub invalidated_self_loop: u64,
    /// Edges invalidated because rebinding made them duplicates of an existing edge.
    pub invalidated_duplicate: u64,
    /// Pointers skipped because they were `bound` at or past the source group's current applied
    /// position (they looked fresh).
    pub staleness_skipped: u64,
}

// ── knowledge_assert_entity / knowledge_assert_relationship ──────────────────

/// Result of `knowledge_assert_entity`: the entity was created or updated in place.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct AssertEntityResult {
    /// UUID of the created or updated entity (the canonical entity if the name resolved through a
    /// merge).
    pub entity_uuid: String,
    /// `true` when a new entity was created, `false` when an existing one was updated.
    pub created: bool,
    /// Why the embedder was unavailable; `null` when embedding succeeded. Non-null only on
    /// create: the entity was stored with zero-vector `name_embedding` and/or
    /// `summary_embedding`, and the text names which.
    pub embedding_warning: Nullable<String>,
}

/// Result of `knowledge_assert_relationship`: the edge was created or updated in place.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct AssertRelationshipResult {
    /// UUID of the created or updated edge.
    pub edge_uuid: String,
    /// `true` when a new edge was created, `false` when an existing one was updated.
    pub created: bool,
    /// Why the embedder was unavailable; `null` when embedding succeeded. Non-null only on
    /// create: the edge was stored with a zero-vector `fact_embedding`.
    pub embedding_warning: Nullable<String>,
}

pub(super) fn schemas() -> Vec<(&'static str, Value)> {
    vec![
        (
            "knowledge_reload_ontology",
            schema_of::<ReloadOntologyResult>(
                "knowledge_reload_ontology",
                "Result of knowledge_reload_ontology: the group's re-resolved ontology hash, \
                 drift, and any identity-set refusal.",
            ),
        ),
        (
            "knowledge_validate_corrections",
            schema_of::<ValidateCorrectionsResult>(
                "knowledge_validate_corrections",
                "Result of knowledge_validate_corrections: validity of the workspace corrections \
                 file (aliases are strings; the file path is fixed).",
            ),
        ),
        (
            "knowledge_apply_corrections",
            schema_of::<ApplyCorrectionsResult>(
                "knowledge_apply_corrections",
                "Result of knowledge_apply_corrections: corrections applied (or, with dry_run, \
                 that would be applied) from the workspace corrections file.",
            ),
        ),
        (
            "knowledge_merge_entities",
            schema_of::<MergeEntitiesResult>(
                "knowledge_merge_entities",
                "Result of knowledge_merge_entities: success flag, counters, errors and (dry run) \
                 the merge plan.",
            ),
        ),
        (
            "knowledge_add_cross_group_edge",
            schema_of::<AddCrossGroupEdgeResult>(
                "knowledge_add_cross_group_edge",
                "Result of knowledge_add_cross_group_edge: the created edge and its foreign \
                 endpoint pointers.",
            ),
        ),
        (
            "knowledge_rebind_pointers",
            schema_of::<RebindPointersResult>(
                "knowledge_rebind_pointers",
                "Result of knowledge_rebind_pointers: counters for one pointer re-resolution \
                 pass.",
            ),
        ),
        (
            "knowledge_assert_entity",
            schema_of::<AssertEntityResult>(
                "knowledge_assert_entity",
                "Result of knowledge_assert_entity: the entity's UUID and whether it was created.",
            ),
        ),
        (
            "knowledge_assert_relationship",
            schema_of::<AssertRelationshipResult>(
                "knowledge_assert_relationship",
                "Result of knowledge_assert_relationship: the edge's UUID and whether it was \
                 created.",
            ),
        ),
    ]
}
