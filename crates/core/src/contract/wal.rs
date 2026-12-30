//! Result schemas for the WAL, rebuild, recovery and lifecycle methods (issue #937, ADR-0937).
//! See `contract/mod.rs`.
//!
//! Methods: `knowledge_build_indices`, `knowledge_dump_wal`, `knowledge_prepare_checkpoint`,
//! `knowledge_strip_wal_embeddings`, `knowledge_wal_mark_create|list|delete`,
//! `knowledge_rebuild_from_wal`, `knowledge_rebuild_status`, `knowledge_recover`,
//! `knowledge_recover_full` and `knowledge_close`. Handlers: `handle_*` in `handlers.rs`.
//!
//! Notes on the wire format, from reading every code path:
//!
//! * `knowledge_rebuild_from_wal` has three result shapes: a *synchronous* result (streaming
//!   replay, or a non-streaming dry run), a *reset preview* (dry run that detected a WAL
//!   generation reset) and a *job started* acknowledgement (non-streaming real rebuild). The
//!   final counters of a background job are only readable from `knowledge_rebuild_status`
//!   (`result`), and that object has no `success` member and always carries `dry_run`.
//! * The synchronous result names its replay counter `mutations_replayed`. The
//!   `mutations_replayed_so_far` spelling exists only on **progress frames** (see the progress
//!   schema); the result never carries it.
//! * `knowledge_recover` reports a failed strategy as an ordinary result with `success: false` and
//!   an `error` string, not as a JSON-RPC error.

use schemars::JsonSchema;
use serde_json::Value;

use super::{schema_of, Nullable, OffsetTimestamp};

pub(super) fn schemas() -> Vec<(&'static str, Value)> {
    vec![
        (
            "knowledge_build_indices",
            schema_of::<BuildIndicesResult>(
                "knowledge_build_indices",
                "Result of knowledge_build_indices: the FTS, vector and constraint indexes were \
                 (re)built. A failed build is a JSON-RPC error, not a result.",
            ),
        ),
        (
            "knowledge_dump_wal",
            schema_of::<DumpWalResult>(
                "knowledge_dump_wal",
                "Result of knowledge_dump_wal: the graph was dumped to a fresh compacted WAL. A \
                 failed dump (non-empty target_dir, write error) is a JSON-RPC error.",
            ),
        ),
        (
            "knowledge_prepare_checkpoint",
            schema_of::<PrepareCheckpointResult>(
                "knowledge_prepare_checkpoint",
                "Result of knowledge_prepare_checkpoint: live WAL files were flushed/rotated so \
                 the WAL directory can be copied.",
            ),
        ),
        (
            "knowledge_strip_wal_embeddings",
            schema_of::<StripWalEmbeddingsResult>(
                "knowledge_strip_wal_embeddings",
                "Result of knowledge_strip_wal_embeddings (a real run or a dry run).",
            ),
        ),
        (
            "knowledge_wal_mark_create",
            schema_of::<WalMarkCreateResult>(
                "knowledge_wal_mark_create",
                "Result of knowledge_wal_mark_create: a named WAL position was recorded.",
            ),
        ),
        (
            "knowledge_wal_mark_list",
            schema_of::<WalMarkListResult>(
                "knowledge_wal_mark_list",
                "Result of knowledge_wal_mark_list: the active checkpoints of one group.",
            ),
        ),
        (
            "knowledge_wal_mark_delete",
            schema_of::<WalMarkDeleteResult>(
                "knowledge_wal_mark_delete",
                "Result of knowledge_wal_mark_delete: the checkpoint was tombstoned.",
            ),
        ),
        (
            "knowledge_rebuild_from_wal",
            schema_of::<RebuildFromWalResult>(
                "knowledge_rebuild_from_wal",
                "Result of knowledge_rebuild_from_wal: a synchronous replay result (streaming \
                 call, or a non-streaming dry run), a WAL-generation-reset preview (dry run \
                 only), or a background-job acknowledgement carrying `job_id` (non-streaming \
                 real rebuild; poll knowledge_rebuild_status).",
            ),
        ),
        (
            "knowledge_rebuild_status",
            schema_of::<RebuildStatusResult>(
                "knowledge_rebuild_status",
                "Result of knowledge_rebuild_status: the state of a background rebuild job, or \
                 `status: \"not_found\"` for an unknown job_id.",
            ),
        ),
        (
            "knowledge_recover",
            schema_of::<RecoverResult>(
                "knowledge_recover",
                "Result of knowledge_recover: the outcome of one recovery strategy. A strategy \
                 that fails is reported here with `success: false` and `error`; an unknown or \
                 missing strategy is a JSON-RPC error.",
            ),
        ),
        (
            "knowledge_recover_full",
            schema_of::<RecoverFullResult>(
                "knowledge_recover_full",
                "Result of knowledge_recover_full: a no-op (the database is already open), a \
                 completed recovery, or a failed recovery (`success: false`).",
            ),
        ),
        (
            "knowledge_close",
            schema_of::<CloseResult>(
                "knowledge_close",
                "Result of knowledge_close: acknowledgement that the client may close.",
            ),
        ),
    ]
}

// ── knowledge_build_indices ─────────────────────────────────────────────────────────────────

/// `knowledge_build_indices` result.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct BuildIndicesResult {
    /// Always `ok`.
    pub status: String,
    /// Always `true`: the build succeeded (a failure is a JSON-RPC error).
    pub indices_built: bool,
}

// ── knowledge_dump_wal ──────────────────────────────────────────────────────────────────────

/// `knowledge_dump_wal` result.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct DumpWalResult {
    /// Always `true` (a failure is a JSON-RPC error and the partial output is removed).
    pub success: bool,
    /// Number of nodes written to the dump (entities, episodes and relationship nodes).
    pub nodes_dumped: u64,
    /// Number of edges written to the dump.
    pub edges_dumped: u64,
    /// Number of `.jsonl` WAL files in `target_dir` after the dump.
    pub files_written: u64,
    /// Directory the dump was written to: the request's `target_dir`, or by default
    /// `<parent of the database directory's parent>/wal-compacted` (an absolute or
    /// workspace-relative filesystem path, as the service sees it).
    pub target_dir: String,
}

// ── knowledge_prepare_checkpoint ────────────────────────────────────────────────────────────

/// `knowledge_prepare_checkpoint` result.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct PrepareCheckpointResult {
    /// Always `true`.
    pub success: bool,
    /// Number of WAL files that were rotated (closed so they can be copied safely), summed over
    /// every group with a live writer in this process.
    pub files_flushed: u64,
    /// Total number of WAL `.jsonl` files across all groups (live writers plus on-disk-only
    /// groups).
    pub files_total: u64,
}

// ── knowledge_strip_wal_embeddings ──────────────────────────────────────────────────────────

/// A file the strip could not process.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct StripFileError {
    /// Path of the WAL file or directory.
    pub path: String,
    /// What went wrong (I/O error, malformed vector value).
    pub error: String,
}

/// `knowledge_strip_wal_embeddings` result. Works without an open database (degraded mode).
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct StripWalEmbeddingsResult {
    /// Always `true`; per-file problems are listed in `errors` instead.
    pub success: bool,
    /// Echo of the request's `dry_run`: when `true`, nothing was written.
    pub dry_run: bool,
    /// WAL files scanned.
    pub files_processed: u64,
    /// Files that contained embedding vectors and were (or, in a dry run, would be) rewritten.
    pub files_rewritten: u64,
    /// Files with nothing to strip.
    pub files_unchanged: u64,
    /// Total size of the scanned files in bytes before stripping.
    pub bytes_before: u64,
    /// Total size in bytes after stripping (what it would be, for a dry run).
    pub bytes_after: u64,
    /// WAL records whose embedding parameters were removed.
    pub records_rewritten: u64,
    /// Lines that were not valid JSON and were left untouched.
    pub unparseable_lines: u64,
    /// Per-file errors; empty when everything succeeded.
    pub errors: Vec<StripFileError>,
}

// ── knowledge_wal_mark_* ────────────────────────────────────────────────────────────────────

/// `knowledge_wal_mark_create` result.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct WalMarkCreateResult {
    /// Always `true`.
    pub success: bool,
    /// The checkpoint name as requested (letters, digits, `_` and `-`).
    pub name: String,
    /// The group the checkpoint belongs to (`liminis` when the request omitted it).
    pub group_id: String,
    /// WAL line number the checkpoint was taken at (the group's `applied_seq`, inclusive), or
    /// `null` when nothing had been applied (a fresh, empty group).
    pub seq: Nullable<u64>,
    /// The WAL stream generation the checkpoint was taken against, or `null` when the stream has
    /// none recorded yet.
    pub generation: Nullable<String>,
}

/// One active checkpoint, as listed by `knowledge_wal_mark_list`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct WalCheckpoint {
    /// Checkpoint name.
    pub name: String,
    /// WAL line number the checkpoint was taken at (inclusive), or `null` for "nothing applied".
    pub seq: Nullable<u64>,
    /// Whether a bounded replay to this checkpoint is still possible: the WAL still starts at
    /// seq 0, still reaches `seq`, and the stream generation has not been reset since. A cheap
    /// bounds check, not a full gap scan.
    pub reachable: bool,
    /// Lowest seq present in the WAL on disk, or `null` when the WAL is empty.
    pub wal_min_seq: Nullable<u64>,
    /// Highest seq present in the WAL on disk, or `null` when the WAL is empty.
    pub wal_max_seq: Nullable<u64>,
    /// The WAL stream generation recorded when the checkpoint was created, or `null`.
    pub generation: Nullable<String>,
}

/// `knowledge_wal_mark_list` result. Works without an open database (degraded mode).
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct WalMarkListResult {
    /// The group listed (`liminis` when the request omitted it).
    pub group_id: String,
    /// Active (non-deleted) checkpoints, sorted by name; empty when none exist.
    pub checkpoints: Vec<WalCheckpoint>,
}

/// `knowledge_wal_mark_delete` result. Works without an open database (degraded mode).
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct WalMarkDeleteResult {
    /// Always `true`.
    pub success: bool,
    /// The checkpoint that was deleted.
    pub name: String,
    /// The group it belonged to.
    pub group_id: String,
}

// ── knowledge_rebuild_from_wal ──────────────────────────────────────────────────────────────

/// One distinct replay failure category.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct FailedSample {
    /// First 200 characters of the Cypher statement that failed.
    pub cypher: String,
    /// The database error message.
    pub error: String,
    /// Number of WAL rows that failed with this (statement template, error) pair, including rows
    /// beyond the sample cap.
    pub count: u64,
}

/// Outcome counters of a cross-group pointer rebind that follows a replay.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct CrossGroupRebind {
    /// Pointers actually re-resolved (not skipped by the staleness gate).
    pub checked: u64,
    /// Pointers that now bind to exactly one target.
    pub bound: u64,
    /// Pointers whose target does not exist (yet).
    pub unbound: u64,
    /// Pointers whose target is ambiguous.
    pub ambiguous: u64,
    /// Pointers invalidated because they would point at their own node.
    pub invalidated_self_loop: u64,
    /// Pointers invalidated because they duplicate another pointer.
    pub invalidated_duplicate: u64,
    /// Pointers skipped because they were already bound at or past the source group's applied
    /// position.
    pub staleness_skipped: u64,
}

/// The replay counters shared by the synchronous result and a finished job's `result`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ReplayCounters {
    /// The group that was replayed.
    pub group_id: String,
    /// First WAL seq replayed (0 for a full rebuild; forced to 0 when a reset was detected).
    pub from_seq: u64,
    /// Last WAL seq replayed, or `null` for "to the end of the WAL".
    pub to_seq: Nullable<u64>,
    /// WAL lines replayed successfully (statements executed). This is the replay counter; the
    /// `mutations_replayed_so_far` spelling exists only on progress frames. In a dry run it is
    /// the number of lines that would be replayed.
    pub mutations_replayed: u64,
    /// Of those, lines whose Cypher began with `MATCH` (updates to existing rows).
    pub match_prefixed_replayed: u64,
    /// WAL `.jsonl` files read.
    pub wal_files_processed: u64,
    /// Always `0`: the replayer itself builds no indexes (see `indices_built`).
    pub indexes_created: u64,
    /// Lines whose Cypher shape the replayer did not recognise as a mutation.
    pub unrecognised_lines: u64,
    /// Lines that were attempted but failed at execution.
    pub failed_lines: u64,
    /// Lines that were not valid JSON or could not be read (data corruption).
    pub unparseable_lines: u64,
    /// Lines skipped because they use legacy-schema constructs absent from the current schema.
    /// Not part of `lines_skipped`.
    pub legacy_skipped_lines: u64,
    /// `unrecognised_lines + failed_lines + unparseable_lines`.
    pub lines_skipped: u64,
    /// Deduplicated failure details for `failed_lines` (capped number of distinct categories).
    pub failed_samples: Vec<FailedSample>,
    /// Number of distinct failure categories that did not fit in `failed_samples`.
    pub failed_sample_categories_dropped: u64,
    /// Present (a human-readable sentence) when the failure ratio exceeded the fidelity threshold
    /// (default 10%, `LCG_REPLAY_FIDELITY_THRESHOLD`), meaning the rebuilt graph may be
    /// incomplete; `null` otherwise.
    pub fidelity_warning: Nullable<String>,
    /// Rows that belonged to a transaction that was rolled back.
    pub rolled_back_lines: u64,
    /// Highest WAL seq of the last transaction that committed, or `null` when nothing committed
    /// (empty range, or a dry run).
    pub last_committed_seq: Nullable<u64>,
    /// Transactions that committed.
    pub transactions_committed: u64,
    /// Transactions that were rolled back.
    pub transactions_rolled_back: u64,
    /// `true` when this call detected that the group's WAL stream generation differs from the one
    /// its recorded position belongs to, and therefore purged the group and replayed from seq 0
    /// regardless of `from_seq`/`to_seq` in the request.
    pub reset_detected: bool,
    /// The generation the group's recorded position belonged to before this call, or `null` when
    /// none was recorded.
    pub previous_generation: Nullable<String>,
    /// The WAL stream's current on-disk generation, or `null` when the stream has none.
    pub generation: Nullable<String>,
    /// Cross-group pointer rebind outcome after the replay; `null` for a dry run, or when the
    /// rebind failed (non-fatal, logged).
    pub cross_group_rebind: Nullable<CrossGroupRebind>,
}

/// The synchronous `knowledge_rebuild_from_wal` result: a streaming replay (real or dry run) or a
/// non-streaming dry run.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct RebuildSyncResult {
    /// Always `true`.
    pub success: bool,
    #[serde(flatten)]
    pub counters: ReplayCounters,
    /// `true` for a dry run (nothing was written, no indexes were touched); omitted on a real
    /// streaming rebuild.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dry_run: Option<bool>,
    /// Real rebuilds only: whether the end-of-rebuild index build succeeded. A failure here is
    /// non-fatal (the first search auto-heals the indexes). Omitted for a dry run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub indices_built: Option<bool>,
    /// Real rebuilds only: whether the `Entity.lookup_key` backfill succeeded. Independent of
    /// `indices_built`. Omitted for a dry run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lookup_key_backfill_ok: Option<bool>,
}

/// Dry-run preview returned when the WAL stream generation was reset since the group's recorded
/// position. Nothing was purged or replayed; a non-dry-run call would purge and fully replay.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct RebuildResetPreview {
    /// Always `true`.
    pub success: bool,
    /// The group examined.
    pub group_id: String,
    /// Always `true` for this shape.
    pub dry_run: bool,
    /// Always `true` for this shape (distinguishes it from a normal dry-run result).
    pub reset_detected: bool,
    /// The generation the group's recorded position belongs to, or `null` when none was recorded.
    pub previous_generation: Nullable<String>,
    /// The WAL stream's current on-disk generation, or `null` when the stream has none.
    pub generation: Nullable<String>,
    /// Human-readable explanation of what a non-dry-run call would do.
    pub message: String,
}

/// Acknowledgement of a background rebuild job (non-streaming, non-dry-run). Also returned,
/// unchanged, when a rebuild job is already running: `job_id` is then the running job's id.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct RebuildJobStarted {
    /// Always `true`.
    pub success: bool,
    /// Identifier to pass to `knowledge_rebuild_status`.
    pub job_id: String,
    /// Always `running`.
    pub status: String,
}

/// The three `knowledge_rebuild_from_wal` shapes.
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
pub enum RebuildFromWalResult {
    /// Background job started (or already running).
    JobStarted(RebuildJobStarted),
    /// Dry run that detected a WAL generation reset.
    ResetPreview(RebuildResetPreview),
    /// Synchronous replay result.
    Sync(RebuildSyncResult),
}

// ── knowledge_rebuild_status ────────────────────────────────────────────────────────────────

/// State of a rebuild job.
#[derive(JsonSchema)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum JobStatus {
    /// Still replaying.
    Running,
    /// Finished; `result` holds the final counters.
    Completed,
    /// Failed; `error` holds the message.
    Failed,
}

/// The only `status` of a `not_found` result.
#[derive(JsonSchema)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum NotFoundStatus {
    /// No job with that id is registered (never started, or the service restarted: jobs are in
    /// memory only).
    NotFound,
}

/// Final counters of a completed background rebuild job (`knowledge_rebuild_status` `result`).
/// Unlike the synchronous result it has no `success`, and `dry_run` is always present (always
/// `false`: dry runs never become jobs).
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct RebuildJobResult {
    #[serde(flatten)]
    pub counters: ReplayCounters,
    /// Always `false` (a dry run is answered synchronously and is never a job).
    pub dry_run: bool,
    /// Whether the end-of-rebuild index build succeeded (non-fatal when `false`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub indices_built: Option<bool>,
    /// Whether the `Entity.lookup_key` backfill succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lookup_key_backfill_ok: Option<bool>,
}

/// A known rebuild job.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct RebuildJobStatus {
    /// The job's identifier.
    pub job_id: String,
    /// `running`, `completed` or `failed`.
    pub status: JobStatus,
    /// WAL lines replayed so far (live while `running`; final once `completed`). Counted the same
    /// way as `mutations_replayed` in the final result.
    pub mutations_replayed: u64,
    /// WAL files processed so far.
    pub wal_files_processed: u64,
    /// Total WAL files to process (0 until the replay has reported its first progress).
    pub wal_files_total: u64,
    /// When the job started (RFC 3339, UTC offset `+00:00`).
    pub start_time: OffsetTimestamp,
    /// Seconds since `start_time` (computed at each call, so it keeps growing after the job has
    /// finished).
    pub elapsed_seconds: f64,
    /// Failure message when `status` is `failed`; `null` otherwise.
    pub error: Nullable<String>,
    /// Final counters when `status` is `completed`; `null` while running or after a failure.
    pub result: Nullable<RebuildJobResult>,
}

/// `status: "not_found"`: the only member of the result.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct RebuildJobNotFound {
    /// Always `not_found`.
    pub status: NotFoundStatus,
}

/// The two `knowledge_rebuild_status` shapes.
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
pub enum RebuildStatusResult {
    /// A known job.
    Job(RebuildJobStatus),
    /// Unknown job id.
    NotFound(RebuildJobNotFound),
}

// ── knowledge_recover / knowledge_recover_full ──────────────────────────────────────────────

/// `knowledge_recover` result.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct RecoverResult {
    /// The strategy that was run, echoed from the request: `drop_lbug_wal`,
    /// `rebuild_from_workspace_wal` or `restore_from_backup`.
    pub strategy: String,
    /// `true` when the database is open again (or the process is about to restart); `false` when
    /// the strategy failed (see `error`).
    pub success: bool,
    /// `true` when the strategy could not complete in-process and the service exits shortly after
    /// replying so that its supervisor restarts it; the database is then not open yet. Always
    /// `false` on failure.
    pub restart_required: bool,
    /// Why the strategy failed. Present only when `success` is `false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// `knowledge_recover_full` outcome when no recovery failed: either a no-op because the database
/// is already open, or a completed recovery.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct RecoverFullDone {
    /// Always `true`.
    pub success: bool,
    /// `false` when the database was already open (nothing was done); `true` when a recovery ran.
    pub recovery_needed: bool,
    /// Number of episodes in the database before recovery (the current count for a no-op).
    pub episodes_before: u64,
    /// WAL lines replayed during recovery; `0` for a no-op.
    pub mutations_replayed: u64,
    /// Number of episodes after recovery (equal to `episodes_before` for a no-op).
    pub episodes_after: u64,
    /// Whether the indexes were rebuilt; `false` for a no-op.
    pub indexes_rebuilt: bool,
}

/// `knowledge_recover_full` failure: the recovery sequence failed and the service is still
/// degraded.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct RecoverFullFailed {
    /// Always `false`.
    pub success: bool,
    /// Why the recovery failed.
    pub error: String,
}

/// The `knowledge_recover_full` shapes. (Preconditions such as "recovery already in progress" or
/// an unreachable embedder are JSON-RPC errors.)
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
pub enum RecoverFullResult {
    /// No-op or completed recovery.
    Done(RecoverFullDone),
    /// Recovery failed.
    Failed(RecoverFullFailed),
}

// ── knowledge_close ─────────────────────────────────────────────────────────────────────────

/// `knowledge_close` result.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct CloseResult {
    /// Always `closed`. The method itself does nothing; the client closes the connection.
    pub status: String,
}
