//! Result schemas for the streaming maintenance methods (issue #937, ADR-0937). See
//! `contract/mod.rs`.
//!
//! * `knowledge_reprocess_entity_types` (handlers.rs `handle_reprocess_entity_types`)
//! * `knowledge_reprocess_relation_types` (`reprocess_relations.rs`)
//! * `knowledge_canonicalize_relations` (`canonicalize.rs`)
//! * `knowledge_backfill_relation_types` (`backfill.rs`)
//! * `knowledge_backfill_summary_embeddings` (`backfill_summary_embeddings.rs`)
//! * `knowledge_reembed_missing` (`reembed_missing.rs`)
//!
//! Only the terminal `result` is described here; the `{"type":"progress",...}` frames these
//! methods stream live in `progress.rs`. No result here carries a timestamp or an episode
//! `source_description`: every field is a count, an id, or a type name.

use super::{schema_of, Nullable};
use schemars::JsonSchema;
use serde_json::Value;
use std::collections::BTreeMap;

/// `{"type": "boolean", "enum": [true]}`: marks the success arm of a result union.
fn only_true(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type": "boolean", "enum": [true]})
}

/// `{"type": "boolean", "enum": [false]}`: marks the failure arm of a result union.
fn only_false(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type": "boolean", "enum": [false]})
}

// ── knowledge_reprocess_entity_types ──────────────────────────────────────────────────────

/// One planned entity reclassification (dry run only).
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct EntityReclassification {
    /// UUID of the entity that would be retyped.
    pub entity_id: String,
    /// The entity's name.
    pub entity_name: String,
    /// The entity's current leaf type label, or `null` when it has no ontology type yet.
    pub old_type: Nullable<String>,
    /// The type the classifier assigned.
    pub new_type: String,
}

/// An entity whose fresh classification disagrees with its identity-bearing `kind` (#616).
/// Report-only: `kind` is immutable, so merging or splitting is left to a person.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct KindDisagreement {
    /// UUID of the entity.
    pub entity_id: String,
    /// The entity's name.
    pub entity_name: String,
    /// The entity's current (immutable) kind.
    pub kind: String,
    /// The type the classifier assigned, which differs from `kind`.
    pub classified_type: String,
}

/// Result of `knowledge_reprocess_entity_types`: a failure (`success: false`), a dry-run plan, or
/// the applied-run counts.
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
pub enum ReprocessEntityTypesResult {
    /// The run could not proceed: unknown `scope`, a scope that needs an ontology but none (or no
    /// extractable entity type) is configured, or the classifier call failed. Nothing was written.
    Failed {
        /// Always `false`.
        #[schemars(schema_with = "only_false")]
        success: bool,
        /// Human-readable reason.
        error: String,
        /// The group the run targeted; present only when the classifier call failed mid-run
        /// (not for parameter or ontology errors).
        #[serde(skip_serializing_if = "Option::is_none")]
        group_id: Option<String>,
        /// Entities (or edges) in scope whose classification batch failed. Present only when every
        /// batch failed (#936); the failures that stop earlier carry neither count.
        #[serde(skip_serializing_if = "Option::is_none")]
        failed_count: Option<u64>,
        /// Classification batches that failed (#936). Present only when every batch failed.
        #[serde(skip_serializing_if = "Option::is_none")]
        failed_batches: Option<u64>,
    },
    /// `dry_run: true`: what would change. No graph or WAL writes were made.
    DryRun {
        /// Number of entities that would be retyped (`plan.len()`).
        would_reclassify_count: u64,
        /// The planned retypings; empty when no entity is in scope or nothing would change.
        plan: Vec<EntityReclassification>,
        /// Entities whose classification disagrees with their kind. Omitted when no entity was in
        /// scope (an empty scope short-circuits before classification).
        #[serde(skip_serializing_if = "Option::is_none")]
        kind_disagreements: Option<Vec<KindDisagreement>>,
        /// Items in scope left unchanged because their classification batch failed (#936); `0` when
        /// nothing failed. A non-zero value means a **partial** run.
        failed_count: u64,
        /// Classification batches that failed (#936); `0` when nothing failed.
        failed_batches: u64,
    },
    /// The labels were written.
    Applied {
        /// Always `true`.
        #[schemars(schema_with = "only_true")]
        success: bool,
        /// Entities whose type label was changed.
        reclassified_count: u64,
        /// Entities in scope left as they were (already correctly typed, no classifier verdict, or
        /// an `extract: false` verdict).
        unchanged_count: u64,
        /// Typed entities whose missing ancestor labels were re-stamped. Omitted when no entity was
        /// in scope.
        #[serde(skip_serializing_if = "Option::is_none")]
        restamped_count: Option<u64>,
        /// Entities whose classification disagrees with their kind (report-only). Omitted when no
        /// entity was in scope.
        #[serde(skip_serializing_if = "Option::is_none")]
        kind_disagreements: Option<Vec<KindDisagreement>>,
        /// The group that was processed.
        group_id: String,
        /// Items in scope left unchanged because their classification batch failed (#936); `0` when
        /// nothing failed. A non-zero value means a **partial** run.
        failed_count: u64,
        /// Classification batches that failed (#936); `0` when nothing failed.
        failed_batches: u64,
    },
}

// ── knowledge_reprocess_relation_types ────────────────────────────────────────────────────

/// One planned relation reclassification (dry run only).
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct RelationReclassification {
    /// UUID of the edge (`RelatesToNode_`) that would be retyped.
    pub edge_id: String,
    /// The edge's fact text the classifier judged.
    pub fact: String,
    /// The edge's current `relation_type`, or `null` when it has none.
    pub old_type: Nullable<String>,
    /// The type the classifier assigned; the literal `UNCLASSIFIED` when it abstained.
    pub new_type: String,
}

/// Result of `knowledge_reprocess_relation_types`: a failure (`success: false`), a dry-run plan,
/// or the applied-run counts.
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
pub enum ReprocessRelationTypesResult {
    /// The run could not proceed: unknown `scope`, no resolved ontology, an ontology with no (or no
    /// extractable) relation type, or the classifier call failed. Nothing was written.
    Failed {
        /// Always `false`.
        #[schemars(schema_with = "only_false")]
        success: bool,
        /// Human-readable reason.
        error: String,
        /// The group the run targeted; present only when the classifier call failed mid-run.
        #[serde(skip_serializing_if = "Option::is_none")]
        group_id: Option<String>,
        /// Entities (or edges) in scope whose classification batch failed. Present only when every
        /// batch failed (#936); the failures that stop earlier carry neither count.
        #[serde(skip_serializing_if = "Option::is_none")]
        failed_count: Option<u64>,
        /// Classification batches that failed (#936). Present only when every batch failed.
        #[serde(skip_serializing_if = "Option::is_none")]
        failed_batches: Option<u64>,
    },
    /// `dry_run: true`: what would change. No graph or WAL writes were made.
    DryRun {
        /// Number of edges that would be retyped (`plan.len()`).
        would_reclassify_count: u64,
        /// The planned retypings; empty when no edge is in scope or nothing would change.
        plan: Vec<RelationReclassification>,
        /// Planned edges per new type (`{}` when the plan is empty).
        breakdown: BTreeMap<String, u64>,
        /// Items in scope left unchanged because their classification batch failed (#936); `0` when
        /// nothing failed. A non-zero value means a **partial** run.
        failed_count: u64,
        /// Classification batches that failed (#936); `0` when nothing failed.
        failed_batches: u64,
    },
    /// The relation types were written.
    Applied {
        /// Always `true`.
        #[schemars(schema_with = "only_true")]
        success: bool,
        /// Edges whose `relation_type` was written.
        reclassified_count: u64,
        /// Edges in scope left as they were (verdict equal to the current type, or an
        /// `extract: false` verdict).
        unchanged_count: u64,
        /// The group that was processed.
        group_id: String,
        /// Written edges per new type (`{}` when nothing was in scope).
        breakdown: BTreeMap<String, u64>,
        /// Items in scope left unchanged because their classification batch failed (#936); `0` when
        /// nothing failed. A non-zero value means a **partial** run.
        failed_count: u64,
        /// Classification batches that failed (#936); `0` when nothing failed.
        failed_batches: u64,
    },
}

// ── knowledge_canonicalize_relations ──────────────────────────────────────────────────────

/// Direction-check counts for one relation type (#816).
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct DirectionCounts {
    /// Edges that could be evaluated (typed endpoints, a signature declared for the type).
    pub checked: u64,
    /// Edges whose endpoints were (dry run: would be) swapped.
    pub swapped: u64,
    /// Edges that were (dry run: would be) marked `signature_mismatch`.
    pub mismatched: u64,
}

/// Result of `knowledge_canonicalize_relations`: the coverage report (identical shape for a dry
/// run and a real run).
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct CanonicalizeRelationsResult {
    /// The group that was processed.
    pub group_id: String,
    /// Edges examined in the group.
    pub total_edges: u64,
    /// Edges mapped to a canonical ontology relation type (including the embedding fallback).
    pub mapped_count: u64,
    /// Co-occurrence noise edges (reclassified `UNCLASSIFIED`, never deleted).
    pub noise_count: u64,
    /// Edges no lexical or embedding rule matched (marked `UNCLASSIFIED`).
    pub residual_count: u64,
    /// Residual edges promoted to mapped by the embedding fallback (already counted in
    /// `mapped_count`).
    pub embedding_fallback_promoted: u64,
    /// Edges whose endpoints were (dry run: would be) swapped by the direction check.
    pub swapped_count: u64,
    /// Edges that were (dry run: would be) marked `signature_mismatch`.
    pub signature_mismatch_count: u64,
    /// Direction-check counts per relation type; `{}` when the ontology declares no signature and
    /// no inverse alias.
    pub by_type: BTreeMap<String, DirectionCounts>,
    /// `mapped_count / total_edges` as a percentage rounded to a whole number (a JSON number such
    /// as `33.0`); `0` when there are no edges.
    pub mapped_pct: f64,
    /// `noise_count / total_edges` as a rounded percentage; `0` when there are no edges.
    pub noise_pct: f64,
    /// `residual_count / total_edges` as a rounded percentage; `0` when there are no edges.
    pub residual_pct: f64,
    /// Whether this was a dry run (no graph or WAL writes).
    pub dry_run: bool,
    /// Why the embedding fallback was skipped (no canonical type has a description gloss, or the
    /// embedder failed). Only on a real run, and only when it was skipped; never on a dry run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embedding_warning: Option<String>,
}

// ── knowledge_backfill_relation_types ─────────────────────────────────────────────────────

/// Result of `knowledge_backfill_relation_types`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct BackfillRelationTypesResult {
    /// The group that was processed.
    pub group_id: String,
    /// Edges examined in the group.
    pub total_edges: u64,
    /// Edges that had no `relation_type` and were (dry run: would be) given a derived one.
    pub backfilled: u64,
    /// Whether this was a dry run (no graph or WAL writes).
    pub dry_run: bool,
}

// ── knowledge_backfill_summary_embeddings ─────────────────────────────────────────────────

/// Result of `knowledge_backfill_summary_embeddings`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct BackfillSummaryEmbeddingsResult {
    /// The group that was processed.
    pub group_id: String,
    /// Entities examined in the group.
    pub total_entities: u64,
    /// Entities with a non-empty summary whose `summary_embedding` was (dry run: would be)
    /// recomputed.
    pub backfilled: u64,
    /// Whether this was a dry run (no embedding, graph or WAL writes).
    pub dry_run: bool,
}

// ── knowledge_reembed_missing ─────────────────────────────────────────────────────────────

/// Per-kind outcome of a re-embed run.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ReembedKindCounts {
    /// Rows recorded as stored with a zero-vector embedding (#808) for this kind and group.
    pub candidates: u64,
    /// Rows whose new vector was written (and removed from the record). `0` on a dry run.
    pub reembedded: u64,
    /// Rows whose embedding failed or was invalid, or whose guarded write no longer matched; they
    /// stay recorded so a re-run retries them. `0` on a dry run.
    pub failed: u64,
    /// Recorded rows that cannot be repaired: the row no longer exists (record entry removed),
    /// its text is empty, or it belongs to another group.
    pub skipped_no_source: u64,
}

/// The four embedding kinds, each reported in `kinds`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ReembedKinds {
    /// Entity `name_embedding` rows.
    pub name: ReembedKindCounts,
    /// Relationship `fact_embedding` rows.
    pub fact: ReembedKindCounts,
    /// Entity `summary_embedding` rows.
    pub summary: ReembedKindCounts,
    /// Episode `content_embedding` rows.
    pub content: ReembedKindCounts,
}

/// A vector index that failed to rebuild after the write phase.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct IndexRebuildError {
    /// Which index: `name`, `summary`, `content` or `fact`.
    pub kind: String,
    /// The rebuild error. The next search auto-heals the index.
    pub error: String,
}

/// Result of `knowledge_reembed_missing`. All four kinds are always reported, with zeroes for the
/// kinds that were not requested.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ReembedMissingResult {
    /// The group that was processed.
    pub group_id: String,
    /// Whether this was a dry run (per-kind candidate counts only).
    pub dry_run: bool,
    /// Counts per embedding kind.
    pub kinds: ReembedKinds,
    /// `true` when the run was cancelled between embedding windows (nothing was written);
    /// omitted otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancelled: Option<bool>,
    /// Indexes that failed to rebuild after the write phase; omitted when every rebuild succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_rebuild_errors: Option<Vec<IndexRebuildError>>,
    /// The error that stopped the write phase part-way; omitted when the writes completed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub write_error: Option<String>,
}

pub(super) fn schemas() -> Vec<(&'static str, Value)> {
    vec![
        (
            "knowledge_reprocess_entity_types",
            schema_of::<ReprocessEntityTypesResult>(
                "knowledge_reprocess_entity_types",
                "Result of knowledge_reprocess_entity_types: a failure (success false), a dry-run \
                 plan, or the applied-run counts.",
            ),
        ),
        (
            "knowledge_canonicalize_relations",
            schema_of::<CanonicalizeRelationsResult>(
                "knowledge_canonicalize_relations",
                "Result of knowledge_canonicalize_relations: the coverage report, the same shape \
                 for a dry run and a real run.",
            ),
        ),
        (
            "knowledge_backfill_relation_types",
            schema_of::<BackfillRelationTypesResult>(
                "knowledge_backfill_relation_types",
                "Result of knowledge_backfill_relation_types.",
            ),
        ),
        (
            "knowledge_reembed_missing",
            schema_of::<ReembedMissingResult>(
                "knowledge_reembed_missing",
                "Result of knowledge_reembed_missing: per-kind repair counts for rows stored with \
                 a zero-vector embedding.",
            ),
        ),
        (
            "knowledge_backfill_summary_embeddings",
            schema_of::<BackfillSummaryEmbeddingsResult>(
                "knowledge_backfill_summary_embeddings",
                "Result of knowledge_backfill_summary_embeddings.",
            ),
        ),
        (
            "knowledge_reprocess_relation_types",
            schema_of::<ReprocessRelationTypesResult>(
                "knowledge_reprocess_relation_types",
                "Result of knowledge_reprocess_relation_types: a failure (success false), a \
                 dry-run plan, or the applied-run counts.",
            ),
        ),
    ]
}
