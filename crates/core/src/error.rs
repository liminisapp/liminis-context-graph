#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("database error: {0}")]
    Lbug(#[from] lbug::Error),

    #[error("invalid path")]
    InvalidPath,

    #[error("query failed: {0}")]
    QueryFailed(String),

    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("IPC error: {0}")]
    Ipc(String),

    #[error("task join error: {0}")]
    Join(String),

    /// A classification response (`classify_entities` / `classify_relations`) was cut off by the
    /// output-token limit even after the one larger-limit retry (issue #936, ADR-0936).
    /// `max_tokens` is the last limit tried. Distinct from `Error::Ipc` so `LlmRouter` can tell a
    /// batch-level property from a provider outage and skip the permanent fallback latch.
    #[error("classification response truncated at max_tokens={max_tokens}")]
    ClassifyTruncated { max_tokens: u32 },

    #[error("WAL I/O error: {0}")]
    WalIo(#[from] std::io::Error),

    #[error("WAL JSON error: {0}")]
    WalJson(String),

    #[error("DB unavailable, recovery required: {0}")]
    DbUnavailable(String),

    #[error("operation cancelled")]
    Cancelled,

    /// The request's `deadline_ms` passed before its commit started (issue #914, ADR-0914). Nothing
    /// was written for a chunk request. `phase` is the last phase reached; `document` is true for
    /// `knowledge_process_document`, where the units it extracted stay in the graph, pending, for
    /// a resubmission of the same document to adopt (issue #998). `units` is, for a document
    /// request, `(units_done, units_remaining)` — `None` before the ingest planned its units.
    #[error("{}", deadline_message(.phase, *.document))]
    DeadlineExceeded {
        phase: &'static str,
        document: bool,
        units: Option<(usize, usize)>,
    },

    /// Strict mode (`_strict: true`, issue #937, ADR-0937): the request carried top-level params
    /// the method does not read. Rejected before any side effect, as JSON-RPC `-32602`.
    #[error("{}", invalid_params_message(.method, .params))]
    InvalidParams { method: String, params: Vec<String> },

    /// `_strict` was present but not a JSON boolean (issue #937). Rejected as `-32602` rather than
    /// silently treated as "not strict", so the opt-in safety switch cannot quietly downgrade.
    #[error("invalid `_strict`: expected a JSON boolean (true/false), got {got}")]
    InvalidStrict { got: String },

    /// A read's reply would exceed `LCG_RESPONSE_MAX_BYTES` and the read cannot be cut at an item
    /// boundary (issue #1034, ADR-1034), or one item alone exceeds it. Nothing oversized is ever
    /// written. Reported as `-32007` with `reason: "response_too_large"`.
    #[error(
        "response too large: the reply to {method} would be {actual_bytes} bytes, over the \
         {limit_bytes}-byte limit set by {setting}{hint}"
    )]
    ResponseTooLarge {
        method: String,
        limit_bytes: usize,
        actual_bytes: usize,
        setting: &'static str,
        hint: String,
    },

    /// A paging `cursor` is malformed, was minted by another method, or was minted for a different
    /// set of membership- or order-affecting params (issue #1034). Reported as `-32602` with
    /// `reason: "invalid_cursor"`.
    #[error("invalid cursor: {0}")]
    InvalidCursor(String),

    /// A param of a paged read has an invalid value (issue #1034): a non-positive `num_results`, a
    /// bad filter value or timestamp. Reported as `-32602` with `reason: "invalid_params"`.
    #[error("invalid param: {0}")]
    InvalidArgument(String),

    /// A detached ingest job is already running (issue #1039, ADR-1039): at most one runs per
    /// service. Reported as `-32000` with `reason: "ingest_job_running"` and the running `job_id`.
    #[error("a detached ingest job is already running: {job_id}")]
    IngestJobRunning { job_id: String },

    /// A well-formed `job_id` issued by an earlier service process (issue #1039): the job was lost
    /// to a restart. The host resubmits the same batch. Reported as `-32000` with
    /// `reason: "job_not_found"` and the current service's start time.
    #[error(
        "job_not_found: {job_id} was issued before this service started at {service_started_at}; \
         resubmit the batch"
    )]
    JobNotFound {
        job_id: String,
        service_started_at: String,
    },

    /// An error produced once and shared by several requests (issue #914): a joined
    /// `knowledge_process_chunk` receives the failure of the request it joined. Forwards `Display`;
    /// the IPC layer looks through it so structured codes are preserved.
    #[error("{0}")]
    Shared(std::sync::Arc<Error>),

    #[error("configuration error: {0}")]
    Config(String),

    /// Windows only (issue #1080, ADR-1080): the database's resolved absolute path contains a
    /// non-ASCII character, which lbug cannot handle there (LadybugDB/ladybug#1553). Raised
    /// before lbug opens or creates anything. It is not a damaged database, so the text must
    /// match none of [`is_recoverable_open_error`]'s substrings. Remove with
    /// [`crate::db_path_guard`].
    #[error(
        "unsupported database path {path}: it contains non-ASCII characters, which lbug cannot \
         handle on Windows (checkpoints fail and the database may not reopen). Use a workspace or \
         database path with only ASCII characters. See \
         https://github.com/LadybugDB/ladybug/issues/1553"
    )]
    UnsupportedDatabasePath { path: String },

    /// An lbug log names another version's extension binary and could not be rewritten so that
    /// lbug skips it (issue #1087, ADR-1087), so the database was not opened: replaying it would
    /// load that binary. It is not a damaged database, so the text must match none of
    /// [`is_recoverable_open_error`]'s substrings.
    #[error("cannot make the lbug database log safe to open: {0}")]
    LogPreparation(String),

    /// Replay found no cassette record matching the request's semantic-content hash (FR-003).
    /// Distinct from `Error::Ipc` so callers/tests can match on it directly rather than
    /// string-sniffing an error message. See `crate::cassette` for the record/replay design.
    #[error("cassette miss: {0}")]
    CassetteMiss(String),

    /// A cassette file is malformed: unreadable, invalid JSON, a non-object record, a
    /// record missing `key`, or a record whose `key` is not a string. Distinct from
    /// `Error::CassetteDuplicateKey` so callers can tell "this file is corrupt" from "this
    /// file has a workflow problem" by type, not by sniffing the message (#279 FR-003).
    #[error("cassette corrupt: {0}")]
    CassetteCorrupt(String),

    /// A cassette file contains two records with the same key (#279 FR-002). Replay used to
    /// serve duplicates FIFO, silently scoring a chunk against a stale verdict; loading now
    /// rejects this outright instead.
    #[error("cassette duplicate key: {0}")]
    CassetteDuplicateKey(String),

    /// A WAL checkpoint `name` fails the filesystem-safe charset/length check (issue #365,
    /// `checkpoint::validate_name`). Distinct from `Error::Ipc` so `knowledge_wal_mark_create`
    /// can surface a specific, actionable message rather than a generic one.
    #[error("invalid checkpoint name {0:?}: must be 1-200 chars of [A-Za-z0-9_-]")]
    CheckpointInvalidName(String),

    /// `knowledge_wal_mark_create` was called with a `name` that already identifies an active
    /// (non-deleted) checkpoint (issue #365, FR-006). The existing record is left unmodified.
    #[error("checkpoint {0:?} already exists")]
    CheckpointDuplicateName(String),

    /// `knowledge_wal_mark_delete` was called with a `name` that does not currently identify an
    /// active checkpoint — never created, or already deleted (issue #365, FR-008).
    #[error("checkpoint {0:?} not found")]
    CheckpointNotFound(String),

    /// A `group_id` is empty, or its filesystem-directory-name mapping (`wal_group`, issue #378
    /// FR-005) would be empty or exceed `checkpoint::validate_name`'s 200-char bound. Distinct
    /// from `Error::Ipc` so callers can surface a specific, actionable message.
    #[error(
        "invalid group_id {0:?}: must be non-empty and map to a directory name of 1-200 chars"
    )]
    InvalidGroupId(String),

    /// `knowledge_rebuild_from_wal` was asked to replay a group that already has a recorded
    /// `WalPosition` (`applied_seq.is_some()`) whose current on-disk generation is unknown —
    /// `.wal-generation.json` is missing or unreadable (issue #414, FR-002). Distinct from
    /// `Error::Ipc` so callers/tests can match on it directly rather than string-sniffing,
    /// matching SC-003's "zero silent skips" requirement. Refusal, not a warning: replay does
    /// not proceed, and no configuration flag, environment variable, or request parameter
    /// bypasses this check (Out of Scope).
    #[error("WAL stream generation unknown: {0}")]
    WalGenerationUnknown(String),

    /// A caller-supplied entity `kind` is empty/whitespace-only, contains the key separator
    /// U+001F (issue #615, FR-012), or is a reserved structural label (`Merged`).
    #[error(
        "invalid kind {0:?}: must be non-empty, must not contain U+001F, and must not be the \
         reserved label \"Merged\""
    )]
    InvalidKind(String),

    /// A name-only resolution matched more than one kind (issue #615, D2/FR-006). Never resolved
    /// by picking a candidate; `candidates` lists every match's kind and uuid.
    #[error("ambiguous entity {name:?} in group {group_id:?}: {}", format_candidates(.candidates))]
    AmbiguousEntity {
        name: String,
        group_id: String,
        candidates: Vec<crate::types::KindCandidate>,
    },

    /// A group's ontology changes the identity-bearing type set in a way that would
    /// reinterpret existing entities (issue #616, D1). Refused rather than guessed at; the
    /// remedy is restoring the recorded set or re-ingesting the group from source.
    #[error("{message}")]
    IdentitySetChangeRefused {
        group_id: String,
        label: String,
        count: usize,
        message: String,
    },

    /// `knowledge_move_document` refused the batch (ADR-0903): nothing was changed and nothing was
    /// logged. `refusals` is one `{index, code, message}` object per refused move — the same
    /// information as the message, as structured `error.data` for raw-socket clients.
    #[error("{message}")]
    MoveRefused {
        message: String,
        refusals: Vec<serde_json::Value>,
    },

    /// A client write was refused by the daemon-wide `--writable-groups` allow-list (issue #742,
    /// ADR-0742). `reason` is one of `group_not_writable`, `raw_cypher_disabled`,
    /// `all_groups_required`, `unclassified_method`; `group_ids` names the offending group(s).
    /// Raised before any handler work, so a refused call writes nothing.
    #[error("{message}")]
    WriteRefused {
        reason: &'static str,
        group_ids: Vec<String>,
        message: String,
    },
}

fn invalid_params_message(method: &str, params: &[String]) -> String {
    let names = params
        .iter()
        .map(|p| format!("'{p}'"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("unknown param(s) for {method}: {names} (strict mode)")
}

fn deadline_message(phase: &str, document: bool) -> String {
    if document {
        format!(
            "deadline exceeded before the document revision committed (phase: {phase}); the call \
             did not complete and nothing was superseded or retired: the units it already \
             extracted are kept as pending, and resubmitting the same document adopts them \
             instead of extracting them again (error.data.units_done / units_remaining report \
             the progress)"
        )
    } else {
        format!("deadline exceeded before commit (phase: {phase}); nothing was written")
    }
}

impl Error {
    /// Looks through [`Error::Shared`] to the underlying error.
    pub fn peeled(&self) -> &Error {
        let mut e = self;
        while let Error::Shared(inner) = e {
            e = inner;
        }
        e
    }
}

fn format_candidates(c: &[crate::types::KindCandidate]) -> String {
    c.iter()
        .map(|k| format!("{} ({})", k.kind, k.uuid))
        .collect::<Vec<_>>()
        .join(", ")
}

impl From<tokio::task::JoinError> for Error {
    fn from(e: tokio::task::JoinError) -> Self {
        Error::Join(e.to_string())
    }
}

/// User-facing message returned when a missing-index query fails auto-heal (either because a
/// rebuild attempt itself failed, or because `indices_built` was already `true` so no rebuild
/// was attempted). Shared by the search handlers' and the ingest dedup path's auto-heal logic.
pub const MISSING_INDEX_USER_MSG: &str =
    "Knowledge graph indices not yet built. Call knowledge_build_indices to resolve.";

/// True if `err` is lbug's "no index with this name" binder exception, raised when a search
/// query targets an FTS/HNSW index that hasn't been (re)built yet. Used by the search handlers'
/// auto-heal path (ADR-0025) to distinguish "indices missing" from any other query failure.
pub fn is_missing_index_error(err: &Error) -> bool {
    let s = err.to_string();
    s.contains("Binder exception:") && s.contains("doesn't have an index with name")
}

/// True if `err` is lbug's "index already exists" binder exception, raised by
/// `CREATE_VECTOR_INDEX`/`CREATE_FTS_INDEX` when the target index was already built (e.g. by a
/// prior `init_schema` or a previous `build_indices_and_constraints` call). This is the
/// idempotent, expected case index-build callers must swallow — anything else (a missing table,
/// a malformed column, resource exhaustion, ...) is a genuine failure and must propagate.
pub fn is_already_exists_error(err: &Error) -> bool {
    let s = err.to_string();
    s.contains("Binder exception:") && s.contains("already exists in table")
}

/// True if `err` is lbug's "already exists in catalog" binder exception for the specific named
/// catalog entry `name` (issue #221). Unlike [`is_already_exists_error`] ("already exists in
/// *table*" — the HNSW/FTS index-conflict wording), `CREATE ART INDEX`'s conflict message is
/// `"<name> already exists in catalog"` — textually indistinguishable in general from a
/// duplicate *node table* creation (e.g. `"Entity already exists in catalog"`, deliberately
/// excluded by `is_already_exists_error`; see `node_table_already_exists_is_not_an_index_
/// already_exists`). Broadening `is_already_exists_error` to match "in catalog" generally would
/// silently swallow that genuine table-conflict failure too, so this instead only classifies as
/// already-exists when the identifier named in the message matches `name` exactly — safe
/// because `CREATE ART INDEX`'s explicit, non-default index name (FR-002) can never collide with
/// a node/rel table name.
pub fn is_named_catalog_entry_already_exists_error(err: &Error, name: &str) -> bool {
    let s = err.to_string();
    s.contains("Binder exception:") && s.contains(&format!("{name} already exists in catalog"))
}

/// True if a `Db::open` failure is lbug refusing a frozen log (`<db>.wal.checkpoint`) that ends in
/// a committed checkpoint but has no shadow file (issue #1088): the state lbug 0.21.2 leaves when
/// killed between removing `<db>.shadow` and retiring the frozen log. lbug 0.24.1 reaches this
/// wording only after it has validated the log and found its final checkpoint record, so the data
/// file is complete. The "graph shadow file" and "partition shadow file" wordings are different
/// states and do not match.
///
/// The message alone is not enough to act on: recovery also checks which files are on disk.
pub fn is_missing_shadow_checkpoint_error(msg: &str) -> bool {
    msg.contains("Cannot recover committed checkpoint: shadow file ") && msg.contains(" is missing")
}

/// True if a `Db::open` failure is another process holding the database.
pub fn is_database_lock_error(msg: &str) -> bool {
    msg.contains("Could not set lock on file")
}

/// True if a `Db::open` failure with this message is one the service can recover from, so it
/// runs self-recovery or enters degraded mode instead of exiting (ADR-0009, Decision 2).
///
/// Damaged lbug WALs surface as one of three wordings: an invalid record type ("Corrupted wal
/// file. …"), a checksum mismatch ("Checksum verification failed, the WAL file is corrupted."),
/// or, since lbug 0.23 (issue #930), a record body the replayer rejects ("Corrupted WAL record:
/// …"). lbug 0.24's "Cannot replay WAL …" wording belongs to
/// `throw_on_wal_replay_failure = false`, which lcg never sets (ADR-0930).
pub fn is_recoverable_open_error(msg: &str) -> bool {
    msg.contains("Corrupted wal file")
        || msg.contains("the WAL file is corrupted")
        || msg.contains("Corrupted WAL record")
        || is_missing_shadow_checkpoint_error(msg)
        || msg.contains("Permission denied")
        || msg.contains("No such file or directory")
}

/// True if `err` is lbug's FTS-index-maintenance failure
/// `FTS index '<idx>' is inconsistent: term '<t>' is missing during delete. Drop and recreate the
/// FTS index.` (issue #649). Raised when a write deletes or updates a row whose indexed term is
/// absent from an index that was *built by an older lbug* — lbug 0.20 → 0.21 changed how
/// non-ASCII terms are stored without bumping the storage version. Used by `Conn`'s statement-
/// level backstop (ADR-0649) to rebuild all 3 FTS indexes and retry the statement once.
///
/// lbug 0.23 and later (lcg pins 0.24.1, issue #930) detect the same stale-index condition
/// earlier and report it as
/// `Detected a stale string primary-key hash index entry (issue #1092): this index was built by
/// v0.20.x or earlier ... for an FTS index run CALL DROP_FTS_INDEX followed by CALL
/// CREATE_FTS_INDEX`, so that wording is matched too. For a *non-FTS* table with a non-ASCII
/// STRING primary key the engine's remedy is to recreate the table; the backstop's rebuild does
/// not help there, but it retries once and then returns the engine's error unchanged.
pub fn is_fts_inconsistent_error(err: &Error) -> bool {
    let s = err.to_string();
    (s.contains("FTS index '") && s.contains("is inconsistent"))
        || s.contains("stale string primary-key hash index entry")
}

/// True if `err` is lbug's "table does not exist" binder exception, raised when a query
/// references a node/rel label that isn't present in the schema (e.g. `Entity` renamed or
/// dropped out from under an otherwise-open database). Used by `handle_knowledge_status`
/// (issue #325) to distinguish "graph open but a core table is broken" — which must degrade to
/// a status response — from any other query failure, which must still propagate (FR-006).
/// Textually disjoint from [`is_missing_index_error`] ("doesn't have an index with name") and
/// [`is_already_exists_error`] ("already exists in table").
///
/// Anchored on `Table <single-identifier> does not exist` rather than three independent
/// substrings, so it does not also match lbug's distinct `Table function <name> does not exist`
/// binder exception (raised for an unknown table function/pragma) — a different failure that
/// must still propagate rather than degrade.
pub fn is_missing_table_error(err: &Error) -> bool {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"Table \S+ does not exist").unwrap());
    let s = err.to_string();
    s.contains("Binder exception:") && re.is_match(&s)
}

#[cfg(test)]
mod is_recoverable_open_error_tests {
    use super::*;

    /// WAL-damage messages as lbug 0.24.1 words them (issue #930). The `Corrupted WAL record`
    /// ones are copied from the throw sites (`table_insertion_record_replay.cpp`,
    /// `value_vector.cpp`); ADR-0930's damage cases on 0.24.1 did not produce them.
    #[test]
    fn matches_lbug_wal_damage_texts() {
        for msg in [
            "Runtime exception: Corrupted wal file. Read out invalid WAL record type.",
            "Storage exception: Checksum verification failed, the WAL file is corrupted.",
            "Corrupted WAL record: table insertion has no vectors; discarding torn tail.",
            "Corrupted WAL record: rel insertion has no vectors; discarding torn tail.",
            "Corrupted WAL record: vector num_values 4096 exceeds capacity 2048.",
        ] {
            assert!(is_recoverable_open_error(msg), "{msg}");
        }
    }

    /// Issue #1088: the wording of lbug 0.24.1's `replayCommittedCheckpoint`. The fixture tests in
    /// `tests/it/frozen_log_recovery.rs` check the same matcher against the real engine.
    #[test]
    fn matches_a_committed_checkpoint_without_its_shadow_file() {
        let msg = "Runtime exception: Cannot recover committed checkpoint: shadow file \
                   /w/.lcg/db/liminis.db.shadow is missing.";
        assert!(is_missing_shadow_checkpoint_error(msg));
        assert!(is_recoverable_open_error(msg));
    }

    #[test]
    fn other_checkpoint_failures_are_not_the_missing_shadow_state() {
        for msg in [
            "Cannot recover committed checkpoint: graph shadow file /w/g.shadow is missing.",
            "Cannot recover committed checkpoint: partition shadow file /w/p.shadow is missing.",
            "Cannot recover committed checkpoint: database file /w/t.db is missing.",
            "Cannot recover committed checkpoint: shadow file /w/t.db.shadow does not match the \
             Database ID of /w/t.db.",
            "Cannot recover checkpoint WAL /w/t.db.wal.checkpoint: shadow file /w/t.db.shadow is \
             missing with no valid pinned-checkpoint marker.",
        ] {
            assert!(!is_missing_shadow_checkpoint_error(msg), "{msg}");
            assert!(!is_recoverable_open_error(msg), "{msg}");
        }
    }

    #[test]
    fn does_not_match_unrelated_open_failures() {
        for msg in [
            "Buffer manager exception: Unable to allocate memory!",
            "IO exception: Could not set lock on file",
        ] {
            assert!(!is_recoverable_open_error(msg), "{msg}");
        }
    }
}

#[cfg(test)]
mod is_fts_inconsistent_error_tests {
    use super::*;

    /// Text as reported in issue #646 (lbug 0.21.0). The fixture test in
    /// `tests/it/fts_lbug020_migration.rs` asserts the same classifier against the real engine.
    #[test]
    fn matches_reported_text() {
        let err = Error::QueryFailed(
            "Query execution failed: Runtime exception: FTS index 'episode_content' is \
             inconsistent: term '\u{2014}' is missing during delete. Drop and recreate the FTS \
             index."
                .to_string(),
        );
        assert!(is_fts_inconsistent_error(&err));
    }

    /// Text as reported by lbug 0.24.1 against a database whose FTS index was built by lbug 0.20
    /// (issue #930; `tests/it/fts_lbug020_migration.rs` asserts it against the real engine).
    #[test]
    fn matches_stale_hash_index_text() {
        let err = Error::QueryFailed(
            "Query execution failed: Runtime exception: Detected a stale string primary-key hash \
             index entry (issue #1092): this index was built by v0.20.x or earlier and misplaces \
             non-ASCII keys under the current string hash. Rebuild the index: for an FTS index \
             run CALL DROP_FTS_INDEX followed by CALL CREATE_FTS_INDEX; for a table with a \
             non-ASCII STRING primary key, recreate the table."
                .to_string(),
        );
        assert!(is_fts_inconsistent_error(&err));
    }

    #[test]
    fn does_not_match_other_errors() {
        for msg in [
            "Query execution failed: Binder exception: Table Entity doesn't have an index with name x.",
            "Query execution failed: Binder exception: Index a already exists in table Entity.",
            "Query execution failed: Runtime exception: something is inconsistent",
        ] {
            assert!(!is_fts_inconsistent_error(&Error::QueryFailed(msg.to_string())));
        }
    }
}

#[cfg(test)]
mod is_missing_table_error_tests {
    use super::*;

    #[test]
    fn matches_genuine_missing_table() {
        let err = Error::QueryFailed(
            "Query execution failed: Binder exception: Table Entity does not exist.".to_string(),
        );
        assert!(is_missing_table_error(&err));
    }

    #[test]
    fn does_not_match_missing_table_function() {
        // A distinct lbug binder exception for an unknown table function/pragma — must not be
        // misclassified as a missing node/rel table, or a genuine failure would silently
        // degrade instead of propagating (FR-006).
        let err = Error::QueryFailed(
            "Query execution failed: Binder exception: Table function some_pragma does not \
             exist."
                .to_string(),
        );
        assert!(!is_missing_table_error(&err));
    }

    /// Pins the *verbatim* error text lbug 0.19.1 produces for each condition these
    /// classifiers match on. Every one of them keys off a Display-string substring, which
    /// ADR-0009 calls out as fragile by design: upstream is free to reword an exception in a
    /// patch release, and when it does, the failure is silent — auto-heal stops firing, an
    /// idempotent index rebuild starts propagating, or `knowledge_status` stops degrading.
    ///
    /// The strings below were captured by running each failing query against a live 0.19.1
    /// engine over the IPC socket during the 0.17.0 → 0.19.1 bump (#398), not copied from a
    /// changelog.
    ///
    /// **What this can and cannot catch.** The strings are literals, so these tests hold the
    /// *classifiers* to text the engine was observed to emit — loosen or tighten a matcher and
    /// they go red. They cannot detect the engine rewording an exception, because nothing here
    /// talks to lbug. Detecting that stays the job of the behavioral tests that exercise the
    /// real engine (`degraded_startup`, `auto_recovery`, the index auto-heal paths); the value
    /// of this module is that when one of those fails after a bump, the observed 0.19.1 text is
    /// recorded here to diff against instead of having to be re-derived. Re-probe the engine
    /// and update the classifier and these literals together on every lbug bump.
    mod lbug_0_19_1_error_text {
        use super::*;

        #[test]
        fn missing_index_text_is_still_classified() {
            let err = Error::QueryFailed(
                "Query execution failed: Binder exception: Table Entity doesn't have an index \
                 with name no_such_index_xyz."
                    .to_string(),
            );
            assert!(is_missing_index_error(&err));
        }

        #[test]
        fn index_already_exists_text_is_still_classified() {
            let err = Error::QueryFailed(
                "Query execution failed: Binder exception: Index entity_name_embedding_idx \
                 already exists in table Entity."
                    .to_string(),
            );
            assert!(is_already_exists_error(&err));
        }

        #[test]
        fn missing_table_text_is_still_classified() {
            let err = Error::QueryFailed(
                "Query execution failed: Binder exception: Table NoSuchTable_XYZ does not exist."
                    .to_string(),
            );
            assert!(is_missing_table_error(&err));
        }

        #[test]
        fn unknown_function_is_not_a_missing_table() {
            // 0.19.1 raises this as a *Catalog* exception rather than a Binder exception, so
            // the "Binder exception:" guard alone already excludes it — but the carve-out is
            // asserted here rather than assumed, since the classifier must keep propagating
            // this failure instead of degrading on it.
            let err = Error::QueryFailed(
                "Query execution failed: Catalog exception: function no_such_table_function_xyz \
                 does not exist."
                    .to_string(),
            );
            assert!(!is_missing_table_error(&err));
        }

        #[test]
        fn node_table_already_exists_is_not_an_index_already_exists() {
            // Creating a node table that already exists reports "already exists in catalog",
            // NOT "already exists in table". The distinction matters: index-build callers
            // swallow `is_already_exists_error`, and a duplicate *table* creation is a
            // different failure that must propagate rather than be silently ignored.
            let err = Error::QueryFailed(
                "Query execution failed: Binder exception: Entity already exists in catalog."
                    .to_string(),
            );
            assert!(!is_already_exists_error(&err));
        }

        #[test]
        fn create_art_index_already_exists_uses_catalog_wording_not_table_wording() {
            // Empirically confirmed (issue #221): unlike CREATE_VECTOR_INDEX/CREATE_FTS_INDEX's
            // "already exists in table" wording, a repeat CREATE ART INDEX reports "already
            // exists in catalog" — the general `is_already_exists_error` classifier (scoped to
            // "in table" specifically) does not, and must not, match it.
            let err = Error::QueryFailed(
                "Query execution failed: Binder exception: entity_lookup_key_idx already \
                 exists in catalog."
                    .to_string(),
            );
            assert!(!is_already_exists_error(&err));
            assert!(is_named_catalog_entry_already_exists_error(
                &err,
                "entity_lookup_key_idx"
            ));
        }

        #[test]
        fn named_catalog_entry_check_does_not_match_a_different_entry() {
            // Guards the safety property is_named_catalog_entry_already_exists_error exists
            // for: a duplicate *table* creation must never be misclassified as the ART index
            // already existing, even though both use "already exists in catalog" wording.
            let err = Error::QueryFailed(
                "Query execution failed: Binder exception: Entity already exists in catalog."
                    .to_string(),
            );
            assert!(!is_named_catalog_entry_already_exists_error(
                &err,
                "entity_lookup_key_idx"
            ));
        }
    }
}
