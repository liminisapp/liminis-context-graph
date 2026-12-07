//! Result schemas for the episode and document methods (issue #937, ADR-0937). See
//! `contract/mod.rs`.
//!
//! Covers ingest (`knowledge_process_document`, `knowledge_preview_chunks`,
//! `knowledge_add_episode`), episode reads (`knowledge_get_episodes`,
//! `knowledge_get_entities_by_source`), and the delete / supersede / retire / re-key family
//! (handlers.rs `handle_*`, `document/ingest.rs`).

use super::process_chunk::DedupPaths;
use super::{schema_of, Nullable, OffsetTimestamp, SourceDescription, ZonelessTimestamp};
use schemars::JsonSchema;
use serde_json::Value;

// ── shared ────────────────────────────────────────────────────────────────────────────────────

/// The origin vocabulary (ADR-0752): where a document's content came from.
#[derive(JsonSchema)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum Origin {
    /// First-hand content.
    Primary,
    /// Content from an outside source.
    External,
    /// Content derived from other documents (a summary, a report).
    Derived,
    /// A recorded answer to a question.
    Answer,
}

// ── knowledge_process_document ────────────────────────────────────────────────────────────────

/// How a chunk of the submitted document compares with the document's previous revision.
#[derive(JsonSchema)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum ChunkClassification {
    /// The chunk is new: it is extracted.
    Added,
    /// The chunk's text changed: it is re-extracted and its old episodes are superseded.
    Changed,
    /// The chunk's text is byte-identical to the previous revision: nothing is extracted and its
    /// episodes carry forward.
    Unchanged,
}

/// One chunk of the submitted document.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct DocumentChunk {
    /// Zero-based position of the chunk in the document.
    pub index: u64,
    /// The chunk's episode name: stable across revisions while the chunk is unchanged or changed
    /// (`<doc_id>::<12 hex>`).
    pub name: String,
    /// Headings from the document root down to this chunk's section; empty for the preamble.
    pub heading_path: Vec<String>,
    /// Byte offset of the chunk's start in the submitted content (UTF-8 bytes).
    pub byte_start: u64,
    /// Byte offset one past the chunk's end in the submitted content (UTF-8 bytes).
    pub byte_end: u64,
    /// Lowercase-hex SHA-256 of the chunk's text.
    pub content_hash: String,
    /// How the chunk compares with the previous revision.
    pub classification: ChunkClassification,
    /// Number of extraction units the chunk was split into (an oversized chunk is split).
    pub units: u64,
    /// UUIDs of the episodes now holding this chunk's content (one per unit; the carried-forward
    /// episodes for an unchanged chunk).
    pub episode_uuids: Vec<String>,
    /// UUIDs of the episodes this chunk replaced (empty for an added or unchanged chunk).
    pub previous_episode_uuids: Vec<String>,
}

/// A chunk of the previous revision that is absent from the submitted document.
#[derive(JsonSchema)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum RemovedClassification {
    /// Always `removed`.
    Removed,
}

/// A chunk of the previous revision that the submitted document no longer contains; its episodes
/// are retired.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct RemovedChunk {
    /// The removed chunk's episode name.
    pub name: String,
    /// Headings from the document root down to the removed chunk's section.
    pub heading_path: Vec<String>,
    /// Always `removed`.
    pub classification: RemovedClassification,
    /// UUIDs of the episodes retired with the chunk.
    pub episode_uuids: Vec<String>,
}

/// Outcome of a document ingest.
#[derive(JsonSchema)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum DocumentStatus {
    /// A new revision was committed (possibly with zero extraction, when only metadata changed).
    Committed,
    /// The submission was byte-identical to the latest revision with the same metadata: nothing
    /// was extracted, committed or changed.
    Unchanged,
}

// ── knowledge_process_batch ───────────────────────────────────────────────────────────────────

/// `item.kind`.
#[derive(JsonSchema)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum BatchItemKind {
    Document,
    Chunk,
}

/// How one batch item ended.
#[derive(JsonSchema)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum BatchItemStatus {
    /// Committed; `result` is the item's own method result.
    Ok,
    /// Failed (validation, extraction or commit); `error` says why. Nothing of the item was
    /// committed beyond what its own method would leave behind.
    Error,
    /// Not committed because an earlier item for the same document or `chunk_id` failed
    /// (`blocked_by_item`).
    Blocked,
    /// Never started: the batch was cancelled or hit its `deadline_ms` first.
    NotRun,
}

/// A per-item error.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct BatchItemError {
    /// The JSON-RPC code the item's own method would have used: `-32006` deadline, `-32003`
    /// identity-set change refused, `-32002` ambiguous entity, `-32001` DB unavailable, `-32000`
    /// everything else (including cancellation).
    pub code: i64,
    pub message: String,
    /// The structured `error.data` the item's own method would have returned, when it has one
    /// (for example `reason: "deadline_exceeded"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// One entry of the batch result, at the index of its request item.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct BatchItemResult {
    /// Position in the request's `items`.
    pub index: u64,
    /// `document` or `chunk` (as submitted; anything else is an `error` item).
    pub kind: String,
    pub status: BatchItemStatus,
    /// The item's result, exactly as `knowledge_process_chunk` / `knowledge_process_document`
    /// returns it (an object); present when `status` is `ok`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// Present when `status` is `error` or `blocked`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<BatchItemError>,
    /// The earliest failed item that blocked this one; present when `status` is `blocked`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_by_item: Option<u64>,
}

/// Item counts by outcome.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct BatchCounts {
    pub total: u64,
    pub ok: u64,
    pub error: u64,
    pub blocked: u64,
    pub not_run: u64,
}

/// The result of a connected `knowledge_process_batch`. A failing item is reported in `items`, not
/// as a JSON-RPC error; only a malformed request (no `items`, too many, a bad `deadline_ms`) is.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct BatchRan {
    /// `true` when every item is `ok`.
    pub success: bool,
    /// The extraction concurrency the batch ran with.
    pub extraction_concurrency: u64,
    /// One entry per request item, in request order.
    pub items: Vec<BatchItemResult>,
    pub counts: BatchCounts,
    pub duration_seconds: f64,
    /// Present (`true`) when the batch's `deadline_ms` passed; unfinished items are `error`
    /// (started) or `not_run`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadline_exceeded: Option<bool>,
}

/// The reply to `knowledge_process_batch` with `detach: true` (issue #1039, ADR-1039): the batch
/// was validated and is running in the background. Poll `knowledge_job_status` with `job_id`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct DetachedBatchStarted {
    /// Identifier to pass to `knowledge_job_status` and `knowledge_job_cancel`.
    pub job_id: String,
    /// Number of items in the batch.
    pub total: u64,
}

/// Result of `knowledge_process_batch`: the full batch result, or, with `detach: true`, the job
/// that was started. The two are told apart by `job_id` (only the detached reply has it).
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
pub enum ProcessBatchResult {
    /// A connected call: the batch ran to its end.
    Ran(BatchRan),
    /// A detached call: the job was registered.
    Started(DetachedBatchStarted),
}

/// State of a detached ingest job.
#[derive(JsonSchema)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum IngestJobState {
    /// Still running.
    Running,
    /// The run finished (items may still have failed: see `counts`, or hit the deadline).
    Completed,
    /// `knowledge_job_cancel` or service shutdown stopped it before every item finished.
    Cancelled,
    /// The job task itself failed (a panic or abort); `error` says so. Entries completed so far
    /// stay readable.
    Failed,
}

/// Result of `knowledge_job_status`: the state of a detached ingest job and a page of its
/// list-ordered entries (each in the shape `knowledge_process_batch` reports it).
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct JobStatusResult {
    pub job_id: String,
    pub state: IngestJobState,
    /// Number of items in the batch.
    pub total: u64,
    /// Tallies over the entries released so far (all of them, not just this page).
    pub counts: BatchCounts,
    pub extraction_concurrency: u64,
    /// When the job started (RFC 3339, UTC).
    pub started_at: String,
    /// Seconds since the job started, or its duration once finished.
    pub elapsed_seconds: f64,
    /// This page's entries, in list order. An entry is released once items `0..=index` all have
    /// an outcome, appended once and never changed.
    pub items: Vec<BatchItemResult>,
    /// Pass as `cursor` for the next page. Present while more entries are released than this page
    /// holds, or while the job still runs (so a poller keeps its place); absent once a finished
    /// job's last entry has been returned.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Finished jobs only: `true` when every item is `ok`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub success: Option<bool>,
    /// Finished jobs only: the run's wall-clock duration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<f64>,
    /// Present (`true`) when the batch's `deadline_ms` passed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadline_exceeded: Option<bool>,
    /// `failed` jobs: what happened.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Present (`true`) once `knowledge_job_cancel` asked the job to stop.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancel_requested: Option<bool>,
}

/// Result of `knowledge_job_cancel`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct JobCancelResult {
    pub job_id: String,
    /// `running` when the cancellation was just requested (the job finishes its in-flight commit
    /// and reports the rest `not_run`); otherwise the job's final state.
    pub state: IngestJobState,
    /// `true` while the job is running and cancellation is requested; `false` for a job that had
    /// already finished.
    pub cancel_requested: bool,
}

/// Result of `knowledge_process_document`: the report of one document ingest.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ProcessDocumentResult {
    /// Always `true`; failures are JSON-RPC errors.
    pub success: bool,
    /// `committed` (a revision was written) or `unchanged` (no-op resubmission).
    pub status: DocumentStatus,
    /// The document's `doc_id`, as submitted.
    pub doc_id: String,
    /// The group the document was ingested into (the default group when the request named none).
    pub group_id: String,
    /// The revision this call committed, or (when `status` is `unchanged`) the latest existing
    /// revision.
    pub revision_id: String,
    /// The revision that preceded `revision_id`; `null` for the document's first revision.
    pub previous_revision_id: Nullable<String>,
    /// When the revision committed (service clock, UTC). Present only when `status` is
    /// `committed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub committed_at: Option<OffsetTimestamp>,
    /// Version of the chunking grammar that produced `chunks`.
    pub chunker_version: u64,
    /// Number of extractor calls made (one per unit of every added or changed chunk); `0` when
    /// nothing needed extracting.
    pub extraction_calls: u64,
    /// Units this call took over from an earlier abandoned attempt's pending episodes instead of
    /// extracting them (issue #998). Always `0` on `unchanged`.
    pub units_adopted: u64,
    /// Pending episodes of earlier abandoned attempts that this call's commit reclaimed (issue
    /// #998): deleted with the edges and entities only they supported. Always `0` on `unchanged`.
    pub units_reclaimed: u64,
    /// Every chunk of the submitted document, in document order.
    pub chunks: Vec<DocumentChunk>,
    /// Chunks of the previous revision that the submitted document no longer contains.
    pub removed: Vec<RemovedChunk>,
    /// Episodes superseded because their chunk changed.
    pub superseded_episode_uuids: Vec<String>,
    /// Episodes retired because their chunk was removed.
    pub retired_episode_uuids: Vec<String>,
    /// Stale live episodes of the document (left by an earlier incomplete ingest) that this
    /// revision superseded.
    pub stale_superseded_episode_uuids: Vec<String>,
    /// Episodes written by chunk-mode ingest that this document-mode revision superseded.
    pub mode_transition_superseded_episode_uuids: Vec<String>,
    /// Entities extracted across all calls of this ingest (before deduplication).
    pub nodes_extracted: u64,
    /// Relationships extracted across all calls of this ingest.
    pub edges_extracted: u64,
    /// Summed across the units this call extracted; same name and meaning as on
    /// `knowledge_process_chunk`. `0` when nothing was extracted.
    pub edges_dropped_unresolvable: u64,
    pub edges_dropped_self_loop: u64,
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
    /// Entity-resolution outcomes by path, each key summed across the units this call
    /// extracted; same keys as on `knowledge_process_chunk`. Every key is `0` when nothing was
    /// extracted.
    pub dedup_paths: DedupPaths,
    /// Wall-clock duration of the call, in seconds.
    pub duration_seconds: f64,
    /// `true` only when the request's `deadline_ms` elapsed after the commit step began, so the
    /// write completed anyway. Omitted otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadline_exceeded: Option<bool>,
}

// ── knowledge_preview_chunks ──────────────────────────────────────────────────────────────────

/// One extraction unit of a previewed chunk.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct PreviewUnit {
    /// Byte offset of the unit's start in the submitted content (UTF-8 bytes).
    pub byte_start: u64,
    /// Byte offset one past the unit's end in the submitted content (UTF-8 bytes).
    pub byte_end: u64,
}

/// One chunk `knowledge_process_document` would produce.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct PreviewChunk {
    /// Zero-based position of the chunk in the document.
    pub index: u64,
    /// Headings from the document root down to the chunk's section; empty for the preamble.
    pub heading_path: Vec<String>,
    /// Byte offset of the chunk's start (UTF-8 bytes).
    pub byte_start: u64,
    /// Byte offset one past the chunk's end (UTF-8 bytes).
    pub byte_end: u64,
    /// Lowercase-hex SHA-256 of the chunk's text.
    pub content_hash: String,
    /// Length of the chunk's text in characters (not bytes).
    pub char_count: u64,
    /// The extraction units the chunk would be split into.
    pub units: Vec<PreviewUnit>,
}

/// One heading of the document.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct HeadingEntry {
    /// Heading level, 1 (`#`) to 6.
    pub level: u64,
    /// The heading's text.
    pub text: String,
    /// Byte offset of the heading in the content (UTF-8 bytes).
    pub byte_start: u64,
}

/// Result of `knowledge_preview_chunks`: the chunking alone; touches neither the graph nor the
/// WAL.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct PreviewChunksResult {
    /// Version of the chunking grammar.
    pub chunker_version: u64,
    /// Length of the content in bytes (UTF-8).
    pub byte_len: u64,
    /// Number of chunks (`chunks.len()`).
    pub chunk_count: u64,
    /// The chunks, in document order.
    pub chunks: Vec<PreviewChunk>,
    /// Every heading of the document, in document order.
    pub document_map: Vec<HeadingEntry>,
}

// ── knowledge_add_episode ─────────────────────────────────────────────────────────────────────

/// Result of `knowledge_add_episode`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct AddEpisodeResult {
    /// UUID of the episode that was written.
    pub episode_uuid: String,
}

// ── knowledge_delete_episode ──────────────────────────────────────────────────────────────────

/// Result of `knowledge_delete_episode`. Reported even when no episode had that uuid (the delete
/// is idempotent).
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct DeleteEpisodeResult {
    /// Always `deleted`.
    pub status: String,
}

// ── knowledge_get_episodes ────────────────────────────────────────────────────────────────────

/// One episode, as `knowledge_get_episodes` returns it when no `fields` projection was asked
/// for. Timestamps are database `TIMESTAMP` values: UTC, whole seconds, no offset.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct Episode {
    /// The episode's UUID.
    pub uuid: String,
    /// The episode's name: the `chunk_id` for chunk ingest, the minted chunk name for document
    /// ingest, whatever the caller gave `knowledge_add_episode`.
    pub name: String,
    /// The group the episode belongs to.
    pub group_id: String,
    /// The episode's event time (the `reference_time` it was ingested with).
    pub created_at: ZonelessTimestamp,
    /// When the service first wrote the episode (service clock).
    pub ingested_at: ZonelessTimestamp,
    /// The source type: `text`, `json` or `message`.
    pub source: String,
    /// Provenance label (see its own description).
    pub source_description: SourceDescription,
    /// The episode's text.
    pub content: String,
    /// The episode's valid-at time (the `reference_time` it was ingested with).
    pub valid_at: ZonelessTimestamp,
    /// UUIDs of the entities this episode mentions (despite the name, not edge UUIDs).
    pub entity_edges: Vec<String>,
    /// Caller-supplied structured metadata: a JSON object serialized as a string (`"{}"` when
    /// none).
    pub attributes: String,
    /// When the graph stopped believing the episode. Omitted while it is live.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_at: Option<ZonelessTimestamp>,
    /// What superseded it: an episode uuid (`superseded_by_kind` `episode`) or a `doc_id`
    /// (`document`). Omitted while live or when nothing replaced it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    /// Kind of `superseded_by`: `episode` or `document`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_by_kind: Option<String>,
    /// Why belief ended: `revision`, `chunk_removed`, `document_superseded` or
    /// `document_removed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supersession_reason: Option<String>,
    /// The logical document this episode came from. Omitted when none was supplied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_id: Option<String>,
    /// `primary`, `external`, `derived` or `answer`. Omitted on rows that predate origins (read
    /// as `primary`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// Document mode only: the revision the episode was written under.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision_id: Option<String>,
    /// Document mode only: when that revision committed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision_committed_at: Option<ZonelessTimestamp>,
    /// Document mode only: byte offset of the episode's text in its revision.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byte_start: Option<i64>,
    /// Document mode only: byte offset one past the episode's text in its revision.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byte_end: Option<i64>,
    /// Document mode only: headings down to the episode's section (empty for the preamble).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heading_path: Option<Vec<String>>,
    /// Document mode only: SHA-256 of the logical chunk's text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunk_hash: Option<String>,
    /// The source file the episode came from. Omitted on legacy rows and on episodes written by
    /// `knowledge_add_episode`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_file: Option<String>,
    /// The chunk id (equal to `name`) of a chunk-ingest episode. Omitted on legacy rows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunk_id: Option<String>,
}

/// One episode in a paged read: with `fields`, only the requested keys that exist on the episode
/// are present; without it, every key of [`Episode`]. Every key therefore is optional here and has
/// the type and meaning it has in [`Episode`].
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ProjectedEpisode {
    /// See `Episode.uuid`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    /// See `Episode.name`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// See `Episode.group_id`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    /// See `Episode.created_at`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<ZonelessTimestamp>,
    /// See `Episode.ingested_at`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ingested_at: Option<ZonelessTimestamp>,
    /// See `Episode.source`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// See `Episode.source_description`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_description: Option<SourceDescription>,
    /// See `Episode.content`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// See `Episode.valid_at`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_at: Option<ZonelessTimestamp>,
    /// See `Episode.entity_edges`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entity_edges: Option<Vec<String>>,
    /// See `Episode.attributes`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attributes: Option<String>,
    /// See `Episode.superseded_at`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_at: Option<ZonelessTimestamp>,
    /// See `Episode.superseded_by`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    /// See `Episode.superseded_by_kind`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_by_kind: Option<String>,
    /// See `Episode.supersession_reason`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supersession_reason: Option<String>,
    /// See `Episode.doc_id`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_id: Option<String>,
    /// See `Episode.origin`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// See `Episode.revision_id`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision_id: Option<String>,
    /// See `Episode.revision_committed_at`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision_committed_at: Option<ZonelessTimestamp>,
    /// See `Episode.byte_start`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byte_start: Option<i64>,
    /// See `Episode.byte_end`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byte_end: Option<i64>,
    /// See `Episode.heading_path`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heading_path: Option<Vec<String>>,
    /// See `Episode.chunk_hash`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunk_hash: Option<String>,
    /// See `Episode.source_file`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_file: Option<String>,
    /// See `Episode.chunk_id`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunk_id: Option<String>,
}

/// An un-paged read (none of `cursor`, `fields`, `name_prefix` given): complete episodes, newest
/// first, no cursor.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct EpisodesPage {
    /// Up to `last_n` episodes, newest first (by `created_at`, then uuid).
    pub episodes: Vec<Episode>,
    /// Number of episodes returned (`episodes.len()`).
    pub count: u64,
    /// Present only when the reply was cut by the response-size ceiling (issue #1034): the cursor
    /// that continues from the cut.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Present (`true`) only when the reply was cut at an episode boundary by the response-size
    /// ceiling (`LCG_RESPONSE_MAX_BYTES`, issue #1034).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

/// A paged read (any of `cursor`, `fields`, `name_prefix` given, even empty).
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct EpisodesPagedPage {
    /// Up to `last_n` episodes, newest first, each projected to the requested `fields` (all keys
    /// when `fields` was not given).
    pub episodes: Vec<ProjectedEpisode>,
    /// Number of episodes returned (`episodes.len()`).
    pub count: u64,
    /// Opaque cursor for the next page; `null` on the last page.
    pub next_cursor: Nullable<String>,
    /// Present (`true`) only when the reply was cut at an episode boundary by the response-size
    /// ceiling (`LCG_RESPONSE_MAX_BYTES`, issue #1034); `next_cursor` then continues from the cut.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

/// Result of `knowledge_get_episodes`: a page of episodes. Un-paged requests get complete
/// episodes and no `next_cursor`; paged requests (any paging parameter present) get `next_cursor`
/// and episodes projected to `fields`.
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
pub enum GetEpisodesResult {
    // No doc comments on the variants: schemars would wrap each `$ref` in an `allOf`, which the
    // `warnings` injection (`add_warnings`) does not follow.
    Paged(EpisodesPagedPage),
    Unpaged(EpisodesPage),
}

// ── hard deletes: delete_by_source / delete_chunk_episode ─────────────────────────────────────

/// Result of `knowledge_delete_by_source`: the episodes of one source file were hard-deleted from
/// the requested groups. Entities left with no mentioning episode are reported (and deleted only
/// with `prune_orphans`).
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct DeleteBySourceResult {
    /// Always `true`; failures are JSON-RPC errors.
    pub success: bool,
    /// The `source_file` the request named, echoed.
    pub source_file: String,
    /// Number of episodes deleted (`deleted_uuids.len()`); `0` when none matched.
    pub deleted_count: u64,
    /// UUIDs of the deleted episodes.
    pub deleted_uuids: Vec<String>,
    /// Number of entities left with no mentioning episode (`orphaned_entity_uuids.len()`).
    pub orphaned_entity_count: u64,
    /// UUIDs of the entities the delete left with no mentioning episode. They remain in the
    /// graph unless `prune_orphans` was set.
    pub orphaned_entity_uuids: Vec<String>,
    /// Entities deleted by `prune_orphans`; `0` when it was not requested.
    pub pruned_entity_count: u64,
    /// Relationships deleted because they were left with no episodes by `prune_orphans`; `0` when
    /// it was not requested.
    pub pruned_edge_count: u64,
}

/// Result of `knowledge_delete_chunk_episode`: every episode of one chunk was hard-deleted from
/// the requested groups. Orphan reporting is as for `knowledge_delete_by_source`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct DeleteChunkEpisodeResult {
    /// Always `true`; failures are JSON-RPC errors.
    pub success: bool,
    /// The `chunk_id` the request named, echoed.
    pub chunk_id: String,
    /// Number of episodes deleted (`deleted_uuids.len()`); `0` when none matched.
    pub deleted_count: u64,
    /// UUIDs of the deleted episodes.
    pub deleted_uuids: Vec<String>,
    /// Number of entities left with no mentioning episode (`orphaned_entity_uuids.len()`).
    pub orphaned_entity_count: u64,
    /// UUIDs of the entities the delete left with no mentioning episode. They remain in the
    /// graph unless `prune_orphans` was set.
    pub orphaned_entity_uuids: Vec<String>,
    /// Entities deleted by `prune_orphans`; `0` when it was not requested.
    pub pruned_entity_count: u64,
    /// Relationships deleted because they were left with no episodes by `prune_orphans`; `0` when
    /// it was not requested.
    pub pruned_edge_count: u64,
}

// ── knowledge_mark_chunk_removed ──────────────────────────────────────────────────────────────

/// Result of `knowledge_mark_chunk_removed`: the chunk's live episodes were superseded (reason
/// `chunk_removed`); nothing was deleted. Idempotent: a repeat reports `superseded_count` `0`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct MarkChunkRemovedResult {
    /// Always `true`; failures are JSON-RPC errors.
    pub success: bool,
    /// The `chunk_id` the request named, echoed.
    pub chunk_id: String,
    /// Number of episodes superseded (`superseded_uuids.len()`).
    pub superseded_count: u64,
    /// UUIDs of the episodes superseded by this call.
    pub superseded_uuids: Vec<String>,
    /// The instant belief ended (service clock, UTC). Always present, even when
    /// `superseded_count` is `0`.
    pub superseded_at: OffsetTimestamp,
}

// ── knowledge_supersede_document ──────────────────────────────────────────────────────────────

/// Result of `knowledge_supersede_document`: records that one document replaced another. Either
/// a new record (`already_recorded` `false`) or the identical relation again (`true`, a no-op).
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct SupersedeDocumentResult {
    /// Always `true`; failures are JSON-RPC errors.
    pub success: bool,
    /// `true` when this exact relation (same superseding document and `effective_at`) was already
    /// recorded, so nothing was written and `superseded_count` is `0`.
    pub already_recorded: bool,
    /// The group of both documents.
    pub group_id: String,
    /// The document that replaces the other.
    pub superseding_doc_id: String,
    /// The document that was replaced.
    pub superseded_doc_id: String,
    /// When the replacement takes effect, normalised to UTC.
    pub effective_at: OffsetTimestamp,
    /// When the service recorded the supersession (service clock; the original instant when
    /// `already_recorded`).
    pub recorded_at: OffsetTimestamp,
    /// Number of live episodes of the superseded document whose belief ended
    /// (`superseded_uuids.len()`).
    pub superseded_count: u64,
    /// UUIDs of those episodes.
    pub superseded_uuids: Vec<String>,
}

// ── knowledge_retire_document ─────────────────────────────────────────────────────────────────

/// Result of `knowledge_retire_document`: a whole document was marked as no longer existing
/// (reason `document_removed`); nothing was deleted. A document with no retirable episode is a
/// no-op: `superseded_count` `0`, `superseded_at` `null`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct RetireDocumentResult {
    /// Always `true`; failures are JSON-RPC errors.
    pub success: bool,
    /// The group of the document.
    pub group_id: String,
    /// The retired document's `doc_id`.
    pub doc_id: String,
    /// Number of episodes whose belief now ends (`superseded_uuids.len()`).
    pub superseded_count: u64,
    /// UUIDs of those episodes.
    pub superseded_uuids: Vec<String>,
    /// The instant belief ends: the recording instant, or the request's `effective_at` when that
    /// is later. `null` when nothing was superseded.
    pub superseded_at: Nullable<OffsetTimestamp>,
    /// The request's `effective_at` normalised to UTC; `null` when the request had none.
    pub effective_at: Nullable<OffsetTimestamp>,
    /// On a no-op: the instant the document's earlier retirement is (or was) in effect or
    /// scheduled for, which explains why nothing changed. `null` otherwise.
    pub existing_retirement_at: Nullable<OffsetTimestamp>,
}

// ── knowledge_stamp_origin ────────────────────────────────────────────────────────────────────

/// One episode whose origin the stamp changes (or would change, under `dry_run`).
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct StampChange {
    /// The episode's UUID.
    pub uuid: String,
    /// The episode's `doc_id`; `null` when it has none.
    pub doc_id: Nullable<String>,
    /// The origin before the stamp.
    pub from: Origin,
    /// The origin after the stamp.
    pub to: Origin,
}

/// Result of `knowledge_stamp_origin`: the stamp applied (or planned, under `dry_run`) to the
/// existing episodes of one group.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct StampOriginResult {
    /// Always `true`; failures are JSON-RPC errors.
    pub success: bool,
    /// `true` when nothing was written.
    pub dry_run: bool,
    /// The group that was stamped.
    pub group_id: String,
    /// Number of episodes selected by the rules (including those already at their target origin).
    pub matched: u64,
    /// Number of episodes whose origin changed (or would change).
    pub changed: u64,
    /// Number of matched episodes already at their target origin (`matched - changed`).
    pub unchanged: u64,
    /// The changes, capped at 200 entries; `changed` is always exact.
    pub changes: Vec<StampChange>,
    /// `true` when `changes` was cut at the cap (`changed` > 200).
    pub truncated: bool,
}

// ── knowledge_move_document ───────────────────────────────────────────────────────────────────

/// A document identity named by a move: the kinds the move named, each present only if named.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct MoveIdentity {
    /// The `doc_id`, when the move named one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_id: Option<String>,
    /// The source path, when the move named one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
}

/// One planned or applied move.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct MoveSummary {
    /// The identity the document moved from.
    pub from: MoveIdentity,
    /// The identity the document moved to.
    pub to: MoveIdentity,
    /// Number of episodes re-keyed by this move.
    pub episodes: u64,
    /// Number of those episodes whose chunk id (`name`) was rewritten (only with a
    /// `chunk_id_prefix`).
    pub chunk_ids_rewritten: u64,
}

/// Result of `knowledge_move_document`: the batch of re-keys applied (or planned, under
/// `dry_run`). All-or-nothing: a refused batch is a JSON-RPC error and changes nothing.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct MoveDocumentResult {
    /// Always `true`; failures are JSON-RPC errors.
    pub success: bool,
    /// `true` when nothing was written.
    pub dry_run: bool,
    /// The group of the documents.
    pub group_id: String,
    /// Number of moves in the batch (`moves.len()`).
    pub moved: u64,
    /// Total episodes re-keyed across all moves.
    pub episodes_rekeyed: u64,
    /// One entry per move, in request order.
    pub moves: Vec<MoveSummary>,
}

// ── knowledge_delete_by_group ─────────────────────────────────────────────────────────────────

/// Rows removed (or that would be removed, under `dry_run`) from one group.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct PurgedGroup {
    /// The group.
    pub group_id: String,
    /// Entities removed.
    pub entities: u64,
    /// Episodes removed.
    pub episodes: u64,
    /// Relationships removed.
    pub edges: u64,
}

/// Another group whose relationships point into a purged group's entities.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct UnboundImpact {
    /// The group that owns the affected relationships (outside the purge).
    pub group_id: String,
    /// Number of its cross-group relationship endpoints that became unbound.
    pub pointer_count: u64,
}

/// Result of `knowledge_delete_by_group`: the purge of every row of the named groups (or its
/// preview, under `dry_run`).
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct DeleteByGroupResult {
    /// Always `true`; failures are JSON-RPC errors.
    pub success: bool,
    /// `true` when nothing was deleted.
    pub dry_run: bool,
    /// Per-group counts, one entry per requested group.
    pub groups: Vec<PurgedGroup>,
    /// Groups outside the purge that lose cross-group relationship endpoints. Empty when none.
    pub unbound_impacts: Vec<UnboundImpact>,
    /// Always `false`: the purge does not reset any group's applied WAL position.
    pub applied_seq_reset: bool,
}

// ── knowledge_clear_all ───────────────────────────────────────────────────────────────────────

/// Result of `knowledge_clear_all`: the graph was deleted and re-created empty.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ClearAllResult {
    /// Always `true`; failures are JSON-RPC errors.
    pub success: bool,
    /// A human-readable confirmation.
    pub message: String,
}

// ── knowledge_get_entities_by_source ──────────────────────────────────────────────────────────

/// An entity mentioned by an episode of the requested source.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct SourceEntity {
    /// The entity's UUID.
    pub uuid: String,
    /// The entity's name.
    pub name: String,
    /// The group the entity belongs to.
    pub group_id: String,
    /// The entity's labels (always includes `kind`).
    pub labels: Vec<String>,
    /// The entity's single identity-bearing kind (`Entity` when none was assigned).
    pub kind: String,
    /// The entity's creation time (database `TIMESTAMP`).
    pub created_at: ZonelessTimestamp,
    /// When the service first wrote the entity (service clock).
    pub ingested_at: ZonelessTimestamp,
    /// The entity's summary text.
    pub summary: String,
    /// The entity's attributes: a JSON object serialized as a string.
    pub attributes: String,
    /// UUIDs of the episodes mentioning the entity (any episode, not only the requested
    /// source's): the newest `mentions_limit` (default 20, at most 500), newest first. See
    /// `mention_count` for the total. With `fields`, only the named keys are present.
    pub episode_uuids: Vec<String>,
    /// The `source_description` of each mentioning episode, index-aligned with `episode_uuids`.
    pub source_descriptions: Vec<SourceDescription>,
    /// Total number of mentioning episodes (issue #1033), however many `episode_uuids` lists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mention_count: Option<u64>,
    /// Present (`true`) only when `episode_uuids` was cut to `mentions_limit`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mentions_truncated: Option<bool>,
}

/// Result of `knowledge_get_entities_by_source`: the entities mentioned by the live episodes of
/// one source file.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct GetEntitiesBySourceResult {
    /// The `source` the request named, echoed.
    pub source: String,
    /// The entities, at most `num_results` (default 100); empty when no live episode matches.
    pub nodes: Vec<SourceEntity>,
    /// Number of entities returned (`nodes.len()`).
    pub count: u64,
}

pub(super) fn schemas() -> Vec<(&'static str, Value)> {
    vec![
        (
            "knowledge_process_batch",
            schema_of::<ProcessBatchResult>(
                "knowledge_process_batch",
                "Result of knowledge_process_batch: one outcome per ordered ingest item, plus \
                 counts; or, with detach: true, the job that was started.",
            ),
        ),
        (
            "knowledge_job_status",
            schema_of::<JobStatusResult>(
                "knowledge_job_status",
                "Result of knowledge_job_status: the state of a detached ingest job and a page \
                 of its list-ordered entries.",
            ),
        ),
        (
            "knowledge_job_cancel",
            schema_of::<JobCancelResult>(
                "knowledge_job_cancel",
                "Result of knowledge_job_cancel: the job's state and whether cancellation is \
                 requested.",
            ),
        ),
        (
            "knowledge_process_document",
            schema_of::<ProcessDocumentResult>(
                "knowledge_process_document",
                "Result of knowledge_process_document: the report of one whole-document ingest \
                 (committed, or an unchanged no-op).",
            ),
        ),
        (
            "knowledge_preview_chunks",
            schema_of::<PreviewChunksResult>(
                "knowledge_preview_chunks",
                "Result of knowledge_preview_chunks: how a document would be chunked.",
            ),
        ),
        (
            "knowledge_add_episode",
            schema_of::<AddEpisodeResult>(
                "knowledge_add_episode",
                "Result of knowledge_add_episode: the new episode's uuid.",
            ),
        ),
        (
            "knowledge_delete_episode",
            schema_of::<DeleteEpisodeResult>(
                "knowledge_delete_episode",
                "Result of knowledge_delete_episode.",
            ),
        ),
        (
            "knowledge_get_episodes",
            schema_of::<GetEpisodesResult>(
                "knowledge_get_episodes",
                "Result of knowledge_get_episodes: a page of episodes, paged or un-paged.",
            ),
        ),
        (
            "knowledge_delete_by_source",
            schema_of::<DeleteBySourceResult>(
                "knowledge_delete_by_source",
                "Result of knowledge_delete_by_source: episodes deleted and orphaned entities \
                 reported.",
            ),
        ),
        (
            "knowledge_delete_chunk_episode",
            schema_of::<DeleteChunkEpisodeResult>(
                "knowledge_delete_chunk_episode",
                "Result of knowledge_delete_chunk_episode: episodes deleted and orphaned \
                 entities reported.",
            ),
        ),
        (
            "knowledge_mark_chunk_removed",
            schema_of::<MarkChunkRemovedResult>(
                "knowledge_mark_chunk_removed",
                "Result of knowledge_mark_chunk_removed: the chunk's episodes superseded.",
            ),
        ),
        (
            "knowledge_supersede_document",
            schema_of::<SupersedeDocumentResult>(
                "knowledge_supersede_document",
                "Result of knowledge_supersede_document: a document supersession recorded (or \
                 already recorded).",
            ),
        ),
        (
            "knowledge_retire_document",
            schema_of::<RetireDocumentResult>(
                "knowledge_retire_document",
                "Result of knowledge_retire_document: a document's episodes superseded as \
                 removed.",
            ),
        ),
        (
            "knowledge_stamp_origin",
            schema_of::<StampOriginResult>(
                "knowledge_stamp_origin",
                "Result of knowledge_stamp_origin: origins stamped (or planned, under dry_run).",
            ),
        ),
        (
            "knowledge_move_document",
            schema_of::<MoveDocumentResult>(
                "knowledge_move_document",
                "Result of knowledge_move_document: documents re-keyed (or planned, under \
                 dry_run).",
            ),
        ),
        (
            "knowledge_delete_by_group",
            schema_of::<DeleteByGroupResult>(
                "knowledge_delete_by_group",
                "Result of knowledge_delete_by_group: per-group purge counts (or the preview, \
                 under dry_run).",
            ),
        ),
        (
            "knowledge_clear_all",
            schema_of::<ClearAllResult>(
                "knowledge_clear_all",
                "Result of knowledge_clear_all: the graph was cleared and re-initialised.",
            ),
        ),
        (
            "knowledge_get_entities_by_source",
            schema_of::<GetEntitiesBySourceResult>(
                "knowledge_get_entities_by_source",
                "Result of knowledge_get_entities_by_source: entities mentioned by one source's \
                 episodes.",
            ),
        ),
    ]
}
