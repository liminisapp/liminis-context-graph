//! `knowledge_process_chunk` result.

use super::Nullable;
use schemars::JsonSchema;

/// An extracted edge dropped because an endpoint never resolved to an entity.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct DroppedEdge {
    pub source_name: String,
    pub target_name: String,
    pub relation_type: Nullable<String>,
    pub fact: String,
    /// `source`, `target` or `both`.
    pub unresolved_endpoint: String,
}

/// Entity-resolution outcomes by path for this chunk.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct DedupPaths {
    pub exact_name: u64,
    pub embedding_merge: u64,
    pub vetoed: u64,
    pub adapter_rejected: u64,
    pub llm_confirmed: u64,
    pub llm_rejected: u64,
    pub llm_unavailable: u64,
    pub salvage_vetoed: u64,
    /// First-name mentions merged into a same-episode full-name entity (#958).
    pub short_name: u64,
    /// First-name mentions left alone because the target was ambiguous (#958).
    pub short_name_ambiguous: u64,
    /// First-name mentions merged into the same document's one full-name entity (#973).
    pub short_name_document: u64,
    /// Names resolved through exactly one entity's alias, or through a merged-away name's
    /// survivor (#959).
    pub alias: u64,
    /// Names matching the alias of more than one entity; nothing merged (#959).
    pub alias_ambiguous: u64,
    /// New entities bound at commit to the one committed entity a concurrent ingest created
    /// (#1005). Overlays the path that classed the entity new.
    pub commit_rebind: u64,
    /// New entities whose commit-time re-check found several committed holders; inserted as
    /// before (#1005).
    pub commit_rebind_ambiguous: u64,
}

/// Advisory attached when `chunk_text` exceeds the recommended size.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ChunkWarning {
    /// `chunk_text_oversized`.
    #[serde(rename = "type")]
    pub kind: String,
    pub chunk_text_chars: u64,
    pub recommended_max_chars: u64,
    pub message: String,
}

/// `"unchanged"`, the only value `status` takes (#858).
fn unchanged_status(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "type": "string", "const": "unchanged" })
}

/// A resubmitted chunk identical to its live episode (#858, `unchanged_noop`): nothing is written,
/// so the ingest counters, `superseded_episode_uuids` and the oversize `warning` are absent.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct UnchangedChunkResult {
    pub success: bool,
    #[schemars(schema_with = "unchanged_status")]
    pub status: String,
    pub chunk_id: String,
    pub source_file: String,
    /// The existing live episode.
    pub episode_uuid: String,
    pub duration_seconds: f64,
    /// `true`, present only when this request joined an identical in-flight request instead of
    /// running its own (#914, `chunk_join_inflight`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub joined: Option<bool>,
    /// Present only when `group_id` was omitted and the default group was used (#856).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warnings: Option<Vec<String>>,
}

/// A chunk that was ingested. It carries no `status` key.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct IngestedChunkResult {
    pub success: bool,
    pub chunk_id: String,
    pub superseded_episode_uuids: Vec<String>,
    pub source_file: String,
    pub episode_uuid: String,
    pub nodes_extracted: u64,
    pub edges_extracted: u64,
    pub edges_dropped_unresolvable: u64,
    pub edges_dropped_self_loop: u64,
    pub dropped_edges: Vec<DroppedEdge>,
    pub edges_reclassified_unclassified: u64,
    pub edges_swapped: u64,
    pub edges_signature_mismatch: u64,
    pub edges_literal_object: u64,
    pub edges_literal_repointed: u64,
    pub edges_literal_misattached: u64,
    pub edges_group_collapsed: u64,
    pub edges_group_flagged: u64,
    pub edges_suspected_misattachment: u64,
    pub entities_reclassified_unclassified: u64,
    pub entities_dropped_malformed: u64,
    pub entities_dropped_source_id: u64,
    pub edges_dropped_malformed: u64,
    /// Edges stored on the earliest-ingested of several same-kind holders of an endpoint name,
    /// chosen by commit order (earliest `ingested_at`, then `uuid`) (#1005).
    pub edges_endpoint_duplicate_tie: u64,
    pub dedup_paths: DedupPaths,
    pub duration_seconds: f64,
    /// `true`, present only when this request joined an identical in-flight request instead of
    /// running its own (#914, `chunk_join_inflight`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub joined: Option<bool>,
    /// `true`, present only when the request's `deadline_ms` had passed by the time its write
    /// completed: the commit had started, so the write is whole (#914, `process_deadline`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadline_exceeded: Option<bool>,
    /// Present only when same-named episodes written by another path were left alone (#292).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub left_alone_episode_uuids: Option<Vec<String>>,
    /// Present only when `chunk_text` is oversized.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<ChunkWarning>,
    /// Human-readable advisories; present only when the write fell back to the default group
    /// because `group_id` was omitted (#856).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warnings: Option<Vec<String>>,
}

/// The two `knowledge_process_chunk` shapes. They are told apart by `status: "unchanged"` and by
/// the ingest counters only the ingested shape carries, so this is an `anyOf`.
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code, clippy::large_enum_variant)]
pub enum ProcessChunkResult {
    Unchanged(UnchangedChunkResult),
    Ingested(IngestedChunkResult),
}
