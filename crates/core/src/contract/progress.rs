//! Progress-frame schemas for the streaming methods (issue #937, ADR-0937). See `contract/mod.rs`.
//!
//! A streaming method (`methods::METHODS[..].streams`) called with a `_progress_token` writes
//! `{"type":"progress", ...}` lines before its final JSON-RPC result. Every frame has
//! `type: "progress"`; the handlers add a `phase` (most methods) or, for
//! `knowledge_rebuild_from_wal`, a `message` and counters. The transport adds a `heartbeat` frame
//! while the request runs, but only for the two *cooperative* methods
//! (`connection::COOPERATIVE_CANCEL_METHODS`: `knowledge_process_chunk`,
//! `knowledge_process_document`); the other seven stream through `handle_streaming_request`, which
//! forwards handler frames only. So the heartbeat variant is in those two schemas only.
//!
//! Each method's schema is an `anyOf` over its frame shapes (schemars renders an untagged enum as
//! `anyOf`). The shapes of one method are mutually exclusive: told apart by the constant `phase`,
//! and where one phase has two shapes (a `total_mutations` announcement, then `processed`/`total`
//! counters), by their required keys. Frames are open: extra keys are tolerated.
//!
//! The counters are **not** named alike across methods. The rebuild frame reports
//! `mutations_replayed_so_far`; `health_check`'s busy `progress` object (a different thing: a
//! polled snapshot, not a stream) reports `mutations_replayed`.

use schemars::JsonSchema;
use serde_json::Value;

use super::{progress_schema_of, Nullable};

pub(super) fn schemas() -> Vec<(&'static str, Value)> {
    vec![
        (
            "knowledge_process_chunk",
            progress_schema_of::<ProcessChunkProgress>(
                "knowledge_process_chunk",
                "Progress frames streamed by knowledge_process_chunk: one start-of-phase marker \
                 per ingest phase (`embed`, `extract`, `commit`), plus the transport heartbeat.",
            ),
        ),
        (
            "knowledge_process_document",
            progress_schema_of::<ProcessDocumentProgress>(
                "knowledge_process_document",
                "Progress frames streamed by knowledge_process_document: `chunked`, one \
                 `extracting` per extracted unit, `committing`, plus the transport heartbeat.",
            ),
        ),
        (
            "knowledge_process_batch",
            progress_schema_of::<ProcessBatchProgress>(
                "knowledge_process_batch",
                "Progress frames streamed by knowledge_process_batch: one `item` frame per item, \
                 in list order, once it and every earlier item have an outcome, plus the transport \
                 heartbeat.",
            ),
        ),
        (
            "knowledge_rebuild_from_wal",
            progress_schema_of::<RebuildProgress>(
                "knowledge_rebuild_from_wal",
                "Progress frames streamed by knowledge_rebuild_from_wal: replay snapshots (no \
                 `phase`), one final `cancelled` frame when service shutdown interrupts the \
                 replay (no heartbeat). Counter names end in `_so_far`.",
            ),
        ),
        (
            "knowledge_reprocess_entity_types",
            progress_schema_of::<ReprocessEntityTypesProgress>(
                "knowledge_reprocess_entity_types",
                "Progress frames streamed by knowledge_reprocess_entity_types: `classifying`, \
                 `writing`, `restamping`.",
            ),
        ),
        (
            "knowledge_canonicalize_relations",
            progress_schema_of::<CanonicalizeProgress>(
                "knowledge_canonicalize_relations",
                "Progress frames streamed by knowledge_canonicalize_relations: `lexical`, \
                 `embedding_fallback`, `writing`.",
            ),
        ),
        (
            "knowledge_backfill_relation_types",
            progress_schema_of::<BackfillRelationTypesProgress>(
                "knowledge_backfill_relation_types",
                "Progress frames streamed by knowledge_backfill_relation_types: `writing`.",
            ),
        ),
        (
            "knowledge_reembed_missing",
            progress_schema_of::<ReembedMissingProgress>(
                "knowledge_reembed_missing",
                "Progress frames streamed by knowledge_reembed_missing: `embedding`, `writing`.",
            ),
        ),
        (
            "knowledge_backfill_summary_embeddings",
            progress_schema_of::<BackfillSummaryEmbeddingsProgress>(
                "knowledge_backfill_summary_embeddings",
                "Progress frames streamed by knowledge_backfill_summary_embeddings: `writing`.",
            ),
        ),
        (
            "knowledge_reprocess_relation_types",
            progress_schema_of::<ReprocessRelationTypesProgress>(
                "knowledge_reprocess_relation_types",
                "Progress frames streamed by knowledge_reprocess_relation_types: `classifying`, \
                 `writing`.",
            ),
        ),
    ]
}

// ── constants ────────────────────────────────────────────────────────────────────────────────

/// `{"type": "string", "const": <v>}` for each named function.
macro_rules! const_str {
    ($($f:ident => $v:literal),* $(,)?) => {$(
        fn $f(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
            schemars::json_schema!({ "type": "string", "const": $v })
        }
    )*};
}

const_str! {
    type_progress => "progress",
    phase_heartbeat => "heartbeat",
    phase_classifying => "classifying",
    phase_writing => "writing",
    phase_restamping => "restamping",
    phase_lexical => "lexical",
    phase_embedding_fallback => "embedding_fallback",
    phase_embedding => "embedding",
    phase_chunked => "chunked",
    phase_extracting => "extracting",
    phase_committing => "committing",
    phase_item => "item",
}

/// `phase` of a `knowledge_process_chunk` frame.
fn phase_ingest(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "type": "string", "enum": ["embed", "extract", "commit"] })
}

/// `cancelled: true`, the marker of the shutdown frame.
fn cancelled_true(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "type": "boolean", "const": true })
}

/// `cancelled: false`: never sent, declared on the ordinary rebuild frame so it and the shutdown
/// frame are mutually exclusive.
fn cancelled_false(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "type": "boolean", "const": false })
}

// ── the heartbeat (cooperative methods only) ───────────────────────────────────────────────────

/// Keep-alive written by the **transport** (`lcg-service` `connection.rs`), not by the handler,
/// every 10 seconds while a streaming request is in flight, so an idle client socket does not
/// time out during a slow phase. Exactly `{"type":"progress","phase":"heartbeat"}`; it carries
/// no counters and is never sent in-process (`handlers::dispatch` does not emit it). Only the
/// cooperative methods, `knowledge_process_chunk`, `knowledge_process_document` and
/// `knowledge_process_batch`, get one.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct HeartbeatFrame {
    /// Always `progress`.
    #[serde(rename = "type")]
    #[schemars(schema_with = "type_progress")]
    pub kind: String,
    /// Always `heartbeat`.
    #[schemars(schema_with = "phase_heartbeat")]
    pub phase: String,
}

// ── frame shapes shared in form by several methods ───────────────────────────────────────────

/// Defines a `{type, phase, total_mutations}` frame: the announcement, sent once, that the write
/// phase is starting and how many mutations it will make.
macro_rules! total_mutations_frame {
    ($(#[$m:meta])* $name:ident, $phase:literal, $value:literal) => {
        $(#[$m])*
        #[derive(JsonSchema)]
        #[allow(dead_code)]
        pub struct $name {
            /// Always `progress`.
            #[serde(rename = "type")]
            #[schemars(schema_with = "type_progress")]
            pub kind: String,
            #[doc = concat!("Always `", $value, "`.")]
            #[schemars(schema_with = $phase)]
            pub phase: String,
            /// How many mutations the phase will apply.
            pub total_mutations: u64,
        }
    };
}

/// Defines a `{type, phase, processed, total}` frame: a counter snapshot within a phase.
macro_rules! counted_frame {
    ($(#[$m:meta])* $name:ident, $phase:literal, $value:literal) => {
        $(#[$m])*
        #[derive(JsonSchema)]
        #[allow(dead_code)]
        pub struct $name {
            /// Always `progress`.
            #[serde(rename = "type")]
            #[schemars(schema_with = "type_progress")]
            pub kind: String,
            #[doc = concat!("Always `", $value, "`.")]
            #[schemars(schema_with = $phase)]
            pub phase: String,
            /// Items done so far in this phase.
            pub processed: u64,
            /// Items this phase will process in all.
            pub total: u64,
        }
    };
}

// ── knowledge_process_chunk ──────────────────────────────────────────────────────────────────

/// A start-of-phase marker (issue #861). `embed` and `extract` are sent back to back when Phase A
/// starts (they run concurrently); `commit` is sent only once the write lock is held: it means
/// the commit has started and will finish whatever the client does. A re-submitted unchanged
/// chunk sends no frames.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct IngestPhaseFrame {
    /// Always `progress`.
    #[serde(rename = "type")]
    #[schemars(schema_with = "type_progress")]
    pub kind: String,
    /// `embed`, `extract` or `commit`.
    #[schemars(schema_with = "phase_ingest")]
    pub phase: String,
}

/// A `knowledge_process_chunk` frame.
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
pub enum ProcessChunkProgress {
    Phase(IngestPhaseFrame),
    Heartbeat(HeartbeatFrame),
}

// ── knowledge_process_document ───────────────────────────────────────────────────────────────

/// Sent once after the document is chunked and diffed against the stored revision.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct DocumentChunkedFrame {
    /// Always `progress`.
    #[serde(rename = "type")]
    #[schemars(schema_with = "type_progress")]
    pub kind: String,
    /// Always `chunked`.
    #[schemars(schema_with = "phase_chunked")]
    pub phase: String,
    /// Chunks in the new revision.
    pub chunk_count: u64,
    /// Units (episodes) the ingest will actually extract: those of every chunk not `unchanged`,
    /// less the ones adopted from an earlier attempt (issue #998).
    pub units_to_extract: u64,
    /// Units taken over from an earlier abandoned attempt's pending episodes: no extractor call.
    pub units_adopted: u64,
}

/// Sent after each extracted unit. A chunk is cut into one or more units; `extracted` counts
/// units across the whole document, `unit` counts within the chunk.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct DocumentExtractingFrame {
    /// Always `progress`.
    #[serde(rename = "type")]
    #[schemars(schema_with = "type_progress")]
    pub kind: String,
    /// Always `extracting`.
    #[schemars(schema_with = "phase_extracting")]
    pub phase: String,
    /// Zero-based index of the chunk the unit belongs to.
    pub chunk_index: u64,
    /// Chunks in the revision.
    pub chunk_count: u64,
    /// How the chunk compares to the stored revision (`added` or `changed`; `unchanged` chunks
    /// are not extracted).
    pub classification: String,
    /// One-based index of the unit within its chunk.
    pub unit: u64,
    /// Units in this chunk.
    pub units: u64,
    /// Units extracted so far across the document.
    pub extracted: u64,
    /// Units the ingest extracts in all (`units_to_extract` of the `chunked` frame).
    pub total: u64,
}

/// Sent once extraction is done and the revision's commit begins.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct DocumentCommittingFrame {
    /// Always `progress`.
    #[serde(rename = "type")]
    #[schemars(schema_with = "type_progress")]
    pub kind: String,
    /// Always `committing`.
    #[schemars(schema_with = "phase_committing")]
    pub phase: String,
    /// Chunks in the revision.
    pub chunk_count: u64,
}

/// A `knowledge_process_document` frame. A byte-identical resubmission sends only `chunked`.
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
pub enum ProcessDocumentProgress {
    Chunked(DocumentChunkedFrame),
    Extracting(DocumentExtractingFrame),
    Committing(DocumentCommittingFrame),
    Heartbeat(HeartbeatFrame),
}

// ── knowledge_process_batch ──────────────────────────────────────────────────────────────────

/// Sent once per batch item, strictly in list order: an item that reaches its outcome early (a
/// validation failure, a blocked item) is held back until every earlier item has been reported.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct BatchItemFrame {
    /// Always `progress`.
    #[serde(rename = "type")]
    #[schemars(schema_with = "type_progress")]
    pub kind: String,
    /// Always `item`.
    #[schemars(schema_with = "phase_item")]
    pub phase: String,
    /// Position in the request's `items`.
    pub index: u64,
    /// The item's `kind`.
    #[serde(rename = "kind")]
    pub item_kind: String,
    /// `ok`, `error`, `blocked` or `not_run`.
    pub status: super::episodes::BatchItemStatus,
    /// Items reported so far: frames go out in list order, so this is `index + 1`.
    pub done: u64,
    /// Items in the batch.
    pub total: u64,
}

/// A `knowledge_process_batch` frame.
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
pub enum ProcessBatchProgress {
    Item(BatchItemFrame),
    Heartbeat(HeartbeatFrame),
}

// ── knowledge_rebuild_from_wal ───────────────────────────────────────────────────────────────

/// A replay snapshot, sent once per WAL file and every 1000 mutations within a file. It has no
/// `phase`. Counters are cumulative and end in `_so_far`; do not confuse them with the
/// `mutations_replayed` of the final result or of `health_check`'s busy `progress`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct RebuildReplayFrame {
    /// Always `progress`.
    #[serde(rename = "type")]
    #[schemars(schema_with = "type_progress")]
    pub kind: String,
    /// What the replayer is doing, e.g. `processing file <path>` or `replayed <n> mutations in
    /// file <path>`. For humans; do not parse.
    pub message: String,
    /// Mutations replayed so far.
    pub mutations_replayed_so_far: u64,
    /// WAL files started so far.
    pub files_processed_so_far: u64,
    /// WAL files to replay in all.
    pub files_total: u64,
    /// Lines that failed to execute so far.
    pub failed_lines_so_far: u64,
    /// Lines skipped as legacy-schema constructs so far.
    pub legacy_skipped_lines_so_far: u64,
    /// Never sent on this frame; declared `false` so it is told apart from the `cancelled` frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "cancelled_false")]
    pub cancelled: Option<bool>,
}

/// One distinct replay failure: lines that failed with the same statement shape and error.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct RebuildFailureSample {
    /// First 200 characters of the Cypher that failed.
    pub cypher: String,
    /// The database error.
    pub error: String,
    /// Rows that failed with this statement shape and error.
    pub count: u64,
}

/// The final frame of a rebuild that service shutdown interrupted mid-replay (not sent when the
/// client disconnects, nor when the replay finished before shutdown began). A superset of the
/// replay frame: it carries the totals the final result would have carried. The final JSON-RPC
/// result may still follow, as a cancelled result.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct RebuildCancelledFrame {
    /// Always `progress`.
    #[serde(rename = "type")]
    #[schemars(schema_with = "type_progress")]
    pub kind: String,
    /// Always `Rebuild cancelled (service shutdown)`.
    pub message: String,
    /// Always `true`.
    #[schemars(schema_with = "cancelled_true")]
    pub cancelled: bool,
    /// Mutations replayed before the interruption.
    pub mutations_replayed_so_far: u64,
    /// Of those, mutations whose Cypher began with `MATCH`.
    pub match_prefixed_replayed_so_far: u64,
    /// WAL files started.
    pub files_processed_so_far: u64,
    /// WAL files to replay in all.
    pub files_total: u64,
    /// Lines that failed to execute (same value as `failed_lines`).
    pub failed_lines_so_far: u64,
    /// Lines skipped as legacy-schema constructs.
    pub legacy_skipped_lines_so_far: u64,
    /// Lines whose Cypher shape the replayer did not recognise.
    pub unrecognised_lines: u64,
    /// Lines that failed to execute.
    pub failed_lines: u64,
    /// Lines that failed JSON parsing or reading.
    pub unparseable_lines: u64,
    /// `unrecognised_lines + failed_lines + unparseable_lines`.
    pub lines_skipped: u64,
    /// Deduplicated failure details for `failed_lines`.
    pub failed_samples: Vec<RebuildFailureSample>,
    /// Lines rolled back with their transaction.
    pub rolled_back_lines: u64,
    /// Sequence number of the last committed mutation, `null` when none committed.
    pub last_committed_seq: Nullable<u64>,
    /// Transactions committed.
    pub transactions_committed: u64,
    /// Transactions rolled back.
    pub transactions_rolled_back: u64,
}

/// A `knowledge_rebuild_from_wal` frame.
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
pub enum RebuildProgress {
    Replay(RebuildReplayFrame),
    Cancelled(RebuildCancelledFrame),
}

// ── knowledge_reprocess_entity_types ─────────────────────────────────────────────────────────

counted_frame! {
    /// The classification pass over entities, in LLM batches: sent once with `processed: 0`, then
    /// every 5000 entities.
    EntityClassifyingFrame, "phase_classifying", "classifying"
}

total_mutations_frame! {
    /// The label write pass is starting.
    EntityWritingStartFrame, "phase_writing", "writing"
}

counted_frame! {
    /// The label write pass, in batches: sent every 5000 mutations.
    EntityWritingFrame, "phase_writing", "writing"
}

/// The ancestor-label re-stamp pass (only when the ontology declares a hierarchy): sent once
/// without counters when the pass starts, then every 5000 entities with `processed` and `total`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct EntityRestampingFrame {
    /// Always `progress`.
    #[serde(rename = "type")]
    #[schemars(schema_with = "type_progress")]
    pub kind: String,
    /// Always `restamping`.
    #[schemars(schema_with = "phase_restamping")]
    pub phase: String,
    /// Entities done so far; absent on the opening frame.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub processed: Option<u64>,
    /// Typed entities to re-stamp; absent on the opening frame.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
}

/// A `knowledge_reprocess_entity_types` frame.
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
pub enum ReprocessEntityTypesProgress {
    Classifying(EntityClassifyingFrame),
    WritingStart(EntityWritingStartFrame),
    Writing(EntityWritingFrame),
    Restamping(EntityRestampingFrame),
}

// ── knowledge_canonicalize_relations ─────────────────────────────────────────────────────────

counted_frame! {
    /// The lexical classification of edges: sent every 5000 edges (never for fewer).
    CanonicalizeLexicalFrame, "phase_lexical", "lexical"
}

counted_frame! {
    /// The embedding fallback for edges the lexical pass left unresolved: sent every 5000 of them
    /// (never for fewer). `total` counts those residual edges, not all edges.
    CanonicalizeEmbeddingFallbackFrame, "phase_embedding_fallback", "embedding_fallback"
}

total_mutations_frame! {
    /// The write pass is starting (not sent for a dry run). Unlike the other write passes it
    /// sends no per-batch counters afterwards.
    CanonicalizeWritingFrame, "phase_writing", "writing"
}

/// A `knowledge_canonicalize_relations` frame.
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
pub enum CanonicalizeProgress {
    Lexical(CanonicalizeLexicalFrame),
    EmbeddingFallback(CanonicalizeEmbeddingFallbackFrame),
    Writing(CanonicalizeWritingFrame),
}

// ── knowledge_backfill_relation_types ────────────────────────────────────────────────────────

total_mutations_frame! {
    /// The write pass is starting (not sent for a dry run).
    BackfillWritingStartFrame, "phase_writing", "writing"
}

counted_frame! {
    /// The write pass, in batches: sent every 5000 edges.
    BackfillWritingFrame, "phase_writing", "writing"
}

/// A `knowledge_backfill_relation_types` frame.
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
pub enum BackfillRelationTypesProgress {
    WritingStart(BackfillWritingStartFrame),
    Writing(BackfillWritingFrame),
}

// ── knowledge_reembed_missing ────────────────────────────────────────────────────────────────

counted_frame! {
    /// The embedding pass: sent after every batch of rows embedded. `total` counts every row to
    /// re-embed, across the requested kinds.
    ReembedEmbeddingFrame, "phase_embedding", "embedding"
}

counted_frame! {
    /// The write pass: sent after every batch of vectors written. `total` is the same as in the
    /// `embedding` frames; `processed` counts only the rows that embedded successfully.
    ReembedWritingFrame, "phase_writing", "writing"
}

/// A `knowledge_reembed_missing` frame.
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
pub enum ReembedMissingProgress {
    Embedding(ReembedEmbeddingFrame),
    Writing(ReembedWritingFrame),
}

// ── knowledge_backfill_summary_embeddings ────────────────────────────────────────────────────

total_mutations_frame! {
    /// The write pass is starting (not sent for a dry run).
    SummaryWritingStartFrame, "phase_writing", "writing"
}

counted_frame! {
    /// The write pass: sent every 1000 rows, and after the last row.
    SummaryWritingFrame, "phase_writing", "writing"
}

/// A `knowledge_backfill_summary_embeddings` frame.
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
pub enum BackfillSummaryEmbeddingsProgress {
    WritingStart(SummaryWritingStartFrame),
    Writing(SummaryWritingFrame),
}

// ── knowledge_reprocess_relation_types ───────────────────────────────────────────────────────

counted_frame! {
    /// The classification pass over edges, in LLM batches: sent every 5000 edges (never for
    /// fewer, and never an opening frame).
    RelationClassifyingFrame, "phase_classifying", "classifying"
}

total_mutations_frame! {
    /// The write pass is starting (not sent for a dry run).
    RelationWritingStartFrame, "phase_writing", "writing"
}

counted_frame! {
    /// The write pass, in batches: sent every 5000 mutations.
    RelationWritingFrame, "phase_writing", "writing"
}

/// A `knowledge_reprocess_relation_types` frame.
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
pub enum ReprocessRelationTypesProgress {
    Classifying(RelationClassifyingFrame),
    WritingStart(RelationWritingStartFrame),
    Writing(RelationWritingFrame),
}
