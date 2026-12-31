use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use crate::{
    db::Db,
    db_files,
    embedding_cache::EmbedderContext,
    error::{is_database_lock_error, is_missing_shadow_checkpoint_error, Error},
    replay::{ReplayOptions, WalReplayer},
    schema,
    telemetry::{now_ms, TelemetryEvent, TelemetrySink},
};

// ── Public types ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub enum CursorReason {
    /// Resumed just past the position the database records for the group (issue #1088).
    AppliedPosition,
    /// The recorded position belongs to another WAL generation: nothing is replayed.
    GenerationMismatch,
    UuidMatch,
    NoEpisodes,
    UuidNotFound,
}

impl CursorReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            CursorReason::AppliedPosition => "applied_position",
            CursorReason::GenerationMismatch => "generation_mismatch",
            CursorReason::UuidMatch => "uuid_match",
            CursorReason::NoEpisodes => "no_episodes",
            CursorReason::UuidNotFound => "uuid_not_found",
        }
    }
}

pub struct RecoveryReport {
    pub episodes_before: u64,
    pub mutations_replayed: u64,
    pub episodes_after: u64,
    pub indexes_rebuilt: bool,
    pub from_seq: u64,
    pub cursor_reason: CursorReason,
    pub drop_elapsed_ms: u64,
}

// ── Episode-cursor derivation ─────────────────────────────────────────────────

/// Derives the WAL resume point from the last episode in `conn`.
///
/// Returns `(from_seq, reason)` where `from_seq` is the inclusive WAL sequence
/// number to start replay at. Conservative: never skips mutations.
///
/// - If no episodes exist → `(0, NoEpisodes)`
/// - If the last episode uuid is not found in any WAL file → `(0, UuidNotFound)`
/// - Otherwise → `(min_seq_across_all_matches, UuidMatch)`
///
/// Scans ALL files to find the global minimum seq (episode uuid may appear in
/// multiple files, e.g. as `params["ep"]` on MENTIONS edges).
///
/// `wal_dir` is `group_id`'s own resolved WAL directory (not the WAL root) — the caller
/// resolves it via `wal_group::group_wal_dir` before calling. Scoped by `group_id` (issue #378
/// FR-010) so a backfill for one group can never pick up another group's most recent episode.
pub fn derive_episode_cursor(
    conn: &crate::db::Conn<'_>,
    group_id: &str,
    wal_dir: &Path,
) -> Result<(u64, CursorReason), Error> {
    let target_uuid = match conn.get_latest_episode_uuid(group_id)? {
        Some(u) => u,
        None => return Ok((0, CursorReason::NoEpisodes)),
    };

    let mut min_seq: Option<u64> = None;

    let wal_files = collect_wal_files(wal_dir);
    for wal_file in &wal_files {
        match scan_file_for_uuid(wal_file, &target_uuid) {
            Ok(Some(seq)) => {
                min_seq = Some(min_seq.map_or(seq, |m: u64| m.min(seq)));
            }
            Ok(None) => {}
            Err(_) => {
                eprintln!(
                    "liminis-context-graph: WAL recovery: skipping unreadable file {:?}",
                    wal_file
                );
            }
        }
    }

    match min_seq {
        Some(seq) => Ok((seq, CursorReason::UuidMatch)),
        None => Ok((0, CursorReason::UuidNotFound)),
    }
}

/// Where the catch-up replay of a reopened database starts: just past the position the database
/// records for `group_id` (`WalPosition`, #353), else the ADR-0026 episode cursor.
///
/// Replay is not idempotent for relationship rows: a rel table has no key to reject a second
/// `CREATE`, so a line the database already holds must not be applied again. The position is
/// stored in the database itself, so it rolls back with the data, and it is written after the
/// commit it describes, so it never leads it. It is not used when it is `0` (which also means
/// "nothing applied").
///
/// It can trail the data, and the lines in between are then applied again: after a kill between a
/// commit and its position update, and for a position that [`backfill_applied_seq_if_absent`]
/// derived and no write has replaced since. That one is the first line of the last episode, so the
/// rest of that episode repeats.
///
/// A position recorded against another WAL generation returns
/// [`CursorReason::GenerationMismatch`], and the caller must not replay: the stream on disk was
/// reset, or its generation can no longer be read (ADR-0414), so neither the position nor the
/// episode cursor says which of its lines the database holds. As for any `WalPosition` row
/// ([`crate::wal_generation::position_reset_detected`]), a generation that appeared or vanished
/// counts as a change.
fn derive_resume_cursor(
    conn: &crate::db::Conn<'_>,
    group_id: &str,
    wal_dir: &Path,
) -> Result<(u64, CursorReason), Error> {
    let position = conn.get_wal_position(group_id)?;
    if let Some(applied) = position.applied_seq.filter(|&seq| seq > 0) {
        let reason = if position.generation == crate::wal_generation::read_generation(wal_dir) {
            CursorReason::AppliedPosition
        } else {
            CursorReason::GenerationMismatch
        };
        return Ok((applied.saturating_add(1), reason));
    }
    derive_episode_cursor(conn, group_id, wal_dir)
}

fn collect_wal_files(wal_dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = wal_dir
        .read_dir()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
        .collect();
    files.sort();
    files
}

/// Scans `path` line by line for the first match of `target_uuid` in
/// `params["uuid"]` or `params["ep"]`. Returns that line's `seq`, or `None`.
///
/// WAL files are append-only with a globally monotonic seq counter, so within a
/// single file seq is strictly increasing. The first match is therefore the minimum
/// seq for the file — no need to scan further.
fn scan_file_for_uuid(path: &Path, target_uuid: &str) -> Result<Option<u64>, Error> {
    let file = std::fs::File::open(path)?;
    let reader = BufReader::new(file);

    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => continue,
        };
        // Cheap text-search before parsing JSON
        if !line.contains(target_uuid) {
            continue;
        }
        // Parse only lines that contain the uuid as a substring
        if let Ok(wal_line) = serde_json::from_str::<crate::wal::WalLine>(&line) {
            let params = &wal_line.params;
            let matches = params.get("uuid").and_then(|v| v.as_str()) == Some(target_uuid)
                || params.get("ep").and_then(|v| v.as_str()) == Some(target_uuid);
            if matches {
                return Ok(Some(wal_line.seq));
            }
        }
    }

    Ok(None)
}

// ── Applied-WAL-seq backfill (issue #353) ──────────────────────────────────────

/// Backfills the persisted applied-WAL-seq position for a pre-existing DB that has content but
/// no recorded position (FR-007/FR-008) — the state every deployment that pre-dates this
/// feature hits exactly once, on first open after upgrade. No-op if a position is already
/// recorded (the common case on every subsequent boot).
///
/// - Fresh/empty DB (no `Episodic` nodes) → writes `0` directly, skipping the WAL scan
///   entirely. This is what distinguishes "genuinely fresh" from "populated but unknown" —
///   the spec's core ambiguity (see the issue's "gap #351 does not cover" discussion).
/// - Populated DB whose last episode's uuid is found in the WAL (`CursorReason::UuidMatch`) →
///   writes that line's `seq`. Reuses ADR-0026's episode-cursor mechanism, which that ADR
///   documents as explicitly retroactive (works on databases that predate any cursor
///   mechanism) — exactly the upgrade case. The derived value is conservative (an episode
///   boundary, so `<=` the true applied position), the same safe direction FR-003 requires.
/// - Populated DB whose last episode's uuid is not found in the WAL
///   (`CursorReason::UuidNotFound`) → leaves the row absent (`null`), per FR-008/SC-007; the
///   documented action for that state is a full rebuild, the same fallback ADR-0026 already
///   defines for its own recovery path. `CursorReason::NoEpisodes` is unreachable here since
///   the episode-count guard above already ran.
///
/// `wal_dir` is `group_id`'s own resolved WAL directory (not the WAL root). Scoped by
/// `group_id` throughout (issue #378 FR-010): both the emptiness check and the episode-cursor
/// derivation only ever look at `group_id`'s own content, so a backfill for group A can never
/// be derived from — or degrade because of — group B's episodes.
///
/// Every position this backfills carries whatever generation is currently on disk for `wal_dir`
/// (issue #387) — `None` for a pre-#387 stream. This is FR-009's "adopt on first encounter"
/// behavior: it falls out of the ordinary write path with no separate branch, since a backfill
/// only ever runs when no position (and so no generation) has been recorded yet.
pub fn backfill_applied_seq_if_absent(
    conn: &crate::db::Conn<'_>,
    group_id: &str,
    wal_dir: &Path,
) -> Result<(), Error> {
    if conn.get_wal_position(group_id)?.applied_seq.is_some() {
        return Ok(());
    }
    let generation = crate::wal_generation::read_generation(wal_dir);
    let gids = [group_id];
    if conn.count_episodics_by_group_ids(&gids)? == 0 {
        // Episodic count alone doesn't prove the group is empty: `remove_episode` and
        // `remove_episodes_by_source`/`_by_chunk_id` only `DETACH DELETE` the `Episodic`
        // node, never the `Entity`/edge data it created (db.rs), so a group that had all its
        // episodes deleted can still hold real, unrecorded content with zero episodes left
        // to anchor a position derivation on. Only collapse to the "genuinely fresh" `0`
        // case when there is truly nothing else either — otherwise leave the row absent
        // (`null`, the documented "unknown, full rebuild" signal) rather than falsely
        // reporting "known, nothing applied" for a populated-but-episode-less group.
        if group_has_no_content(conn, group_id)? {
            return conn.set_wal_position(group_id, 0, generation.as_deref(), None);
        }
        return Ok(());
    }
    let (seq, reason) = derive_episode_cursor(conn, group_id, wal_dir)?;
    if reason == CursorReason::UuidMatch {
        conn.set_wal_position(group_id, seq, generation.as_deref(), None)?;
    }
    // UuidNotFound (and the unreachable NoEpisodes): leave the row absent — null is the
    // correct, documented "backfill failed, full rebuild required" report (FR-008).
    Ok(())
}

/// True if `group_id` holds zero `Episodic` nodes, zero `Entity` nodes, and zero relationship
/// edges — the same three-count emptiness check `backfill_applied_seq_if_absent` uses to tell
/// "genuinely fresh" from "populated but episode-less" (issue #353), scoped per group by issue
/// #378. Reused by the WAL checkpoint feature (issue #365, FR-005) to disambiguate
/// `applied_seq == 0`, which is otherwise ambiguous between "nothing applied" and "WAL line 0
/// applied". `&&`-short-circuits so the common non-empty case costs a single query.
pub(crate) fn group_has_no_content(
    conn: &crate::db::Conn<'_>,
    group_id: &str,
) -> Result<bool, Error> {
    let gids = [group_id];
    Ok(conn.count_episodics_by_group_ids(&gids)? == 0
        && conn.count_entities_by_group_ids(&gids)? == 0
        && conn.count_relates_to_by_group_ids(&gids)? == 0)
}

// ── Reopening at the last checkpoint ─────────────────────────────────────────

/// Why [`reopen_at_checkpoint`] did not produce a database.
pub enum ReopenError {
    /// Stop here: another process holds the database, a file could not be moved, or a log could
    /// not be made safe to replay (issue #1087). The caller must not go on to rebuild.
    Abort(Error),
    /// The database still does not open. A rebuild may follow; the logs this call moved aside
    /// are still aside, and go back if nothing replaces the database (FR-006).
    Failed(Error, Box<MovedLogs>),
}

impl ReopenError {
    /// The cause, naming any log left aside: for a caller that goes no further.
    pub fn into_error(self) -> Error {
        match self {
            ReopenError::Abort(e) => e,
            ReopenError::Failed(e, moved) if moved.is_empty() => e,
            ReopenError::Failed(e, moved) => Error::Ipc(format!(
                "{e}; the lbug logs moved aside are at {}",
                moved.current_paths()
            )),
        }
    }
}

/// The logs a [`reopen_at_checkpoint`] moved aside.
#[derive(Debug, Default)]
pub struct MovedLogs {
    /// `(original path, path now)`, in the order moved.
    files: Vec<(PathBuf, PathBuf)>,
    /// The database file as it was when the first log moved.
    database: Option<(u64, SystemTime)>,
}

impl MovedLogs {
    fn push(&mut self, db_path: &str, original: PathBuf, current: PathBuf) {
        if self.files.is_empty() {
            self.database = length_and_modified(db_path);
        }
        self.files.push((original, current));
    }

    fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    fn current_paths(&self) -> String {
        let paths: Vec<String> = self
            .files
            .iter()
            .map(|(_, current)| current.display().to_string())
            .collect();
        paths.join(", ")
    }

    /// Moves the logs back beside the database, and returns one clause saying what happened, for
    /// the error that reports the failure. A log stays where it is when replaying it could be
    /// wrong or harmful: another process has the database, the database file has changed since
    /// the move (lbug may have checkpointed over the state the log belongs to), or something has
    /// since written the log's own path. No `Db` for `db_path` may be open.
    fn put_back(&self, db_path: &str) -> String {
        let blocked = if db_files::held_by_another_process(db_path) {
            Some("another process has the database open")
        } else if self.database.is_none() || length_and_modified(db_path) != self.database {
            Some("the database file has changed since they were moved")
        } else {
            None
        };
        let mut left = Vec::new();
        for (original, current) in self.files.iter().rev() {
            let free = matches!(
                std::fs::symlink_metadata(original),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound
            );
            if blocked.is_some() || !free {
                left.push(current.display().to_string());
                continue;
            }
            match std::fs::rename(current, original) {
                Ok(()) => eprintln!(
                    "liminis-context-graph: recovery: moved {} back to {}",
                    current.display(),
                    original.display()
                ),
                Err(e) => {
                    eprintln!(
                        "liminis-context-graph: recovery: could not move {} back to {}: {e}",
                        current.display(),
                        original.display()
                    );
                    left.push(current.display().to_string());
                }
            }
        }
        if left.is_empty() {
            return "the lbug logs moved aside before it were put back".to_string();
        }
        let why = blocked.map(|why| format!(" ({why})")).unwrap_or_default();
        let outcome = format!(
            "these lbug logs, moved aside before it, were not put back{why}: {}",
            left.join(", ")
        );
        eprintln!("liminis-context-graph: recovery: {outcome}");
        outcome
    }
}

/// Enough to tell whether a file has been written since.
fn length_and_modified(path: &str) -> Option<(u64, SystemTime)> {
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.len(), metadata.modified().ok()?))
}

/// Opens the database and initialises its schema.
fn open_and_init(db_path: &str, embedding_dim: usize) -> Result<Db, Error> {
    let db = Db::open(db_path)?;
    {
        let conn = db.connect()?;
        conn.init_schema(embedding_dim)?;
    }
    Ok(db)
}

fn classify_open_failure(e: Error) -> ReopenError {
    // Issue #1087: `LogPreparation` means lbug was never asked to open the database, so nothing
    // says it is damaged.
    if matches!(e, Error::LogPreparation(_)) || is_database_lock_error(&e.to_string()) {
        ReopenError::Abort(e)
    } else {
        ReopenError::Failed(e, Box::default())
    }
}

/// The one line that says what recovery moved and where (issue #1088, FR-008).
fn report_files_moved(sink: &Arc<dyn TelemetrySink>, what: &str) {
    eprintln!("liminis-context-graph: recovery: {what}");
    sink.emit(TelemetryEvent::WalAutoRecovery {
        ts_ms: now_ms(),
        phase: "files_set_aside".to_string(),
        from_seq: None,
        cursor_reason: None,
        mutations_replayed: None,
        elapsed_ms: None,
        fallback_reason: None,
    });
}

/// Opens an existing database whose logs stop it from opening, moving aside only as much as it
/// takes and deleting nothing.
///
/// 1. With a frozen log present, open as is: lbug replays a frozen log it can use.
/// 2. If lbug refuses it as a committed checkpoint without its shadow file (issue #1088), move
///    only the frozen log aside and open again. The active `.wal` stays and is replayed.
/// 3. Otherwise, or if that still does not open, move the active `.wal` aside and open at the
///    last checkpoint.
///
/// If a log cannot be prepared for replay (issue #1087), whatever this call moved is put back.
///
/// No `Db` for `db_path` may be open in this process (see
/// [`db_files::held_by_another_process`]).
pub fn reopen_at_checkpoint(
    db_path: &str,
    embedding_dim: usize,
    sink: &Arc<dyn TelemetrySink>,
) -> Result<Db, ReopenError> {
    // Issue #1080: refuse before anything is moved. Remove with `db_path_guard`.
    crate::db_path_guard::check_database_path(db_path).map_err(ReopenError::Abort)?;
    refuse_if_held(db_path).map_err(ReopenError::Abort)?;

    let frozen = db_files::companion(db_path, db_files::FROZEN_LOG_SUFFIX);
    let mut moved = MovedLogs::default();
    if frozen.is_file() {
        match open_and_init(db_path, embedding_dim).map_err(classify_open_failure) {
            Ok(db) => return Ok(db),
            Err(ReopenError::Abort(e)) => return Err(ReopenError::Abort(e)),
            Err(ReopenError::Failed(e, _)) => {
                let shadow = db_files::companion(db_path, db_files::SHADOW_SUFFIX);
                // Defence in depth: lbug emits this wording only when the shadow file is absent,
                // so no on-disk state reaches a different outcome without this check.
                let no_shadow = matches!(
                    std::fs::symlink_metadata(shadow),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound
                );
                if no_shadow && is_missing_shadow_checkpoint_error(&e.to_string()) {
                    let name_base = format!("{db_path}{}.set-aside", db_files::FROZEN_LOG_SUFFIX);
                    let target = db_files::set_aside_file(&frozen, &name_base)
                        .map_err(ReopenError::Abort)?;
                    report_files_moved(
                        sink,
                        &format!(
                            "moved the frozen lbug log {} to {}",
                            frozen.display(),
                            target.display()
                        ),
                    );
                    moved.push(db_path, frozen.clone(), target);
                    match open_and_init(db_path, embedding_dim).map_err(classify_open_failure) {
                        Ok(db) => return Ok(db),
                        Err(ReopenError::Abort(e)) => return Err(abort_reopen(db_path, &moved, e)),
                        Err(ReopenError::Failed(e, _)) => eprintln!(
                            "liminis-context-graph: recovery: the database still does not open: {e}"
                        ),
                    }
                }
            }
        }
    }

    let wal = db_files::companion(db_path, db_files::WAL_SUFFIX);
    if wal.exists() {
        let target = db_files::set_aside_file(&wal, &format!("{db_path}.wal.corrupt"))
            .map_err(ReopenError::Abort)?;
        report_files_moved(
            sink,
            &format!(
                "moved the lbug log {} to {}",
                wal.display(),
                target.display()
            ),
        );
        moved.push(db_path, wal, target);
    }
    open_and_init(db_path, embedding_dim).map_err(|e| match classify_open_failure(e) {
        ReopenError::Abort(e) => abort_reopen(db_path, &moved, e),
        ReopenError::Failed(e, _) => ReopenError::Failed(e, Box::new(moved)),
    })
}

/// Ends a reopen that must not go further. After [`Error::LogPreparation`] (issue #1087) no log is
/// at fault, so what this call moved goes back, and the next start sees what this one saw.
fn abort_reopen(db_path: &str, moved: &MovedLogs, cause: Error) -> ReopenError {
    if matches!(cause, Error::LogPreparation(_)) && !moved.is_empty() {
        moved.put_back(db_path);
    }
    ReopenError::Abort(cause)
}

fn refuse_if_held(db_path: &str) -> Result<(), Error> {
    if db_files::held_by_another_process(db_path) {
        return Err(Error::Ipc(format!(
            "another process has the database at {db_path} open; nothing was moved"
        )));
    }
    Ok(())
}

// ── Rebuilding from the workspace WAL ────────────────────────────────────────

/// What [`rebuild_database`] replayed, summed over every group.
#[derive(Debug, Default, Clone, Copy)]
pub struct RebuildStats {
    pub lines_replayed: u64,
    pub unrecognised_lines: u64,
    pub failed_lines: u64,
    pub unparseable_lines: u64,
    pub legacy_skipped_lines: u64,
    pub replay_elapsed_ms: u64,
}

/// Replaces the database at `db_path` with the one `build` makes there, destroying nothing
/// (issue #1088): the database file and all of lbug's companion files are first moved into a
/// set-aside directory, so none of them can affect the new database. If `build` fails, whatever it
/// created is removed and the old files are moved back; the error says where they are. A panic in
/// `build` is such a failure too. After a success they stay set aside.
///
/// No `Db` for `db_path` may be open in this process, and `build` must not leave one open when it
/// fails: a `Db` checkpoints by path as it drops, so it has to be gone before the old files return.
pub fn replace_database<T>(
    db_path: &str,
    sink: &Arc<dyn TelemetrySink>,
    build: impl FnOnce() -> Result<T, Error>,
) -> Result<T, Error> {
    // Issue #1080: refuse before anything is moved. Remove with `db_path_guard`.
    crate::db_path_guard::check_database_path(db_path)?;
    refuse_if_held(db_path)?;
    let aside = db_files::set_aside_database(db_path)?;
    if let Some(aside) = &aside {
        report_files_moved(sink, &aside.describe());
    }

    // A panic must not skip the restore. Unwinding has already dropped whatever `build` held.
    let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(build)).unwrap_or_else(|p| {
        let what = p
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| p.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown cause".to_string());
        Err(Error::Ipc(format!("the replacement panicked: {what}")))
    });

    built.map_err(|cause| {
        let restored = match &aside {
            Some(aside) => aside.restore(db_path),
            // There was nothing here before, so everything here now is from this attempt.
            None => db_files::remove_database_files(db_path),
        };
        match (restored, &aside) {
            (Ok(()), Some(_)) => {
                eprintln!(
                    "liminis-context-graph: recovery: replacing the database failed; moved the \
                     previous files back to {db_path}"
                );
                Error::Ipc(format!(
                    "replacing the database failed: {cause}; the previous database was put back \
                     at {db_path}"
                ))
            }
            (Ok(()), None) => cause,
            (Err(e), _) => Error::Ipc(format!("replacing the database failed: {cause}; {e}")),
        }
    })
}

/// Rebuilds the whole database from every group's WAL under `wal_root` (the WAL **root**: the
/// database holds every group's data, so replaying one group would silently drop the others,
/// issue #378), through [`replace_database`]: the old files are kept, and put back if the open,
/// the replay or the index build fails.
///
/// Call from `tokio::task::spawn_blocking` (recompute-on-replay uses `Handle::block_on`).
/// `on_replayed` runs between the replay and the index build.
pub fn rebuild_database(
    db_path: &str,
    wal_root: &Path,
    embedding_dim: usize,
    sink: &Arc<dyn TelemetrySink>,
    embedder_ctx: &EmbedderContext,
    on_replayed: impl FnOnce(&RebuildStats),
) -> Result<(Db, RebuildStats), Error> {
    replace_database(db_path, sink, || {
        replay_into_new_database(db_path, wal_root, embedding_dim, embedder_ctx, on_replayed)
    })
}

fn replay_into_new_database(
    db_path: &str,
    wal_root: &Path,
    embedding_dim: usize,
    embedder_ctx: &EmbedderContext,
    on_replayed: impl FnOnce(&RebuildStats),
) -> Result<(Db, RebuildStats), Error> {
    if let Some(parent) = Path::new(db_path).parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let db = open_and_init(db_path, embedding_dim)?;
    let embedding_identity = embedder_ctx.identity();
    let mut total = RebuildStats::default();
    {
        let conn = db.connect()?;
        schema::drop_fts_indexes(&conn);
        let replay_started = Instant::now();
        let mut positions = Vec::new();
        for (gid, dir) in crate::wal_group::list_group_wal_dirs(wal_root)? {
            // issue #526 FR-001/FR-002: recompute embeddings from source text, never bind a
            // vector stored in the WAL.
            let stats = WalReplayer::new(&dir).replay_opts(
                &conn,
                ReplayOptions {
                    from_seq: 0,
                    // #808: the database is new, so the record holds only this rebuild's failures.
                    group_id: Some(gid.clone()),
                    ..ReplayOptions::new(embedder_ctx.recompute_fn_via_handle(), embedding_dim)
                },
            )?;
            total.lines_replayed += stats.lines_replayed;
            total.unrecognised_lines += stats.unrecognised_lines;
            total.failed_lines += stats.failed_lines;
            total.unparseable_lines += stats.unparseable_lines;
            total.legacy_skipped_lines += stats.legacy_skipped_lines;
            if let Some(seq) = stats.last_committed_seq {
                let generation = crate::wal_generation::read_generation(&dir);
                positions.push((
                    gid,
                    seq,
                    generation,
                    stats.embeddings_recompute_had_no_failures(),
                ));
            }
        }
        total.replay_elapsed_ms = replay_started.elapsed().as_millis() as u64;
        on_replayed(&total);
        finish_replayed_database(&conn, wal_root, embedding_dim)?;
        persist_positions(&conn, &positions, &embedding_identity);
    }
    Ok((db, total))
}

/// The backfills a replayed graph needs, then the FTS and HNSW indexes.
fn finish_replayed_database(
    conn: &crate::db::Conn<'_>,
    wal_root: &Path,
    embedding_dim: usize,
) -> Result<(), Error> {
    // A pre-#470 WAL recording's Entity CREATE never mentions summary_embedding, so replaying it
    // verbatim leaves that column NULL: zero-fill before build_indices_and_constraints below ever
    // builds entity_summary_embedding_idx over the column (issue #470).
    if let Err(e) = schema::zero_fill_null_entity_summary_embeddings(conn, embedding_dim) {
        eprintln!("liminis-context-graph: recovery: zero-fill Entity.summary_embedding failed (non-fatal): {e}");
    }
    // Same rationale as above, for Episodic.attributes (issue #528).
    if let Err(e) = schema::zero_fill_null_episodic_attributes(conn) {
        eprintln!("liminis-context-graph: recovery: zero-fill Episodic.attributes failed (non-fatal): {e}");
    }
    // WAL replay bypassed insert_entity/update_entity_created_at, so every replayed row's
    // lookup_key is NULL: backfill it before entity_lookup_key_idx is built over the column
    // (issue #221 FR-006). Persists the outcome to SchemaState too.
    schema::backfill_entity_lookup_keys_and_record_status(conn);
    // `ingested_at` (issue #673): replayed legacy rows have it NULL; fill from the WAL tree.
    schema::backfill_ingested_at_and_record_status(conn, &schema::group_wal_dirs(wal_root));
    conn.build_indices_and_constraints()
}

/// Persists each group's applied-WAL-seq position (issue #353). Call only **after** the index
/// build succeeded: a "known" position for data whose indexes were never confirmed rebuilt would
/// defeat the `null` = "unknown, needs full rebuild" invariant `backfill_applied_seq_if_absent`
/// and `knowledge_status` rely on. Each write is non-fatal: a missed one does not undo the
/// recovery. The embedder's identity is claimed only for a group with no failed recompute
/// (issue #440 FR-006/FR-008).
fn persist_positions(
    conn: &crate::db::Conn<'_>,
    positions: &[(String, u64, Option<String>, bool)],
    embedding_identity: &crate::embedding_cache::EmbeddingIdentity,
) {
    for (gid, seq, generation, fully_recomputed) in positions {
        let identity = fully_recomputed.then_some(embedding_identity);
        if let Err(e) = conn.set_wal_position(gid, *seq, generation.as_deref(), identity) {
            eprintln!(
                "liminis-context-graph: recovery: failed to persist applied_seq={seq} for group {gid:?} (non-fatal): {e}"
            );
        }
    }
}

// ── Full recovery sequence ────────────────────────────────────────────────────

/// Executes the self-recovery sequence synchronously: for startup and `knowledge_recover_full`.
///
/// Intended to be called from `tokio::task::spawn_blocking`. Returns the recovered
/// `Db` and a `RecoveryReport` describing what was done.
///
/// Steps:
/// 1. Reopen at the last checkpoint with [`reopen_at_checkpoint`].
///    On failure, or when the database file is missing → [`rebuild_database`]. A file that could
///    not be moved, or a database held by another process, ends the sequence with an error.
/// 2. Derive `from_seq` with [`derive_resume_cursor`]: just past the position the database
///    records, else from its last episode. A position from another WAL generation replays nothing.
/// 3. Drop FTS indexes, replay WAL mutations at `seq >= from_seq`, rebuild indexes.
/// 4. Return recovered `Db` with report.
///
/// No step deletes a database file or a log (issue #1088). If the rebuild fails, the logs that
/// step 1 moved aside go back with the database (FR-006).
///
/// `wal_root` is the WAL **root** (not one group's own directory). The reopen path only ever
/// needs `group_id`'s own subdirectory — today always the default group, matching the startup
/// backfill's scope — since the data file is kept and only a possible tail is caught up. The
/// rebuild replaces the whole database, so it replays **every** group directory under `wal_root`
/// (issue #378 FR-009).
///
/// `embedder_ctx` (issue #526: mandatory, not `Option`) enables recompute-on-replay (FR-001) for
/// both paths: every replayed row's recognized embedding vector param is recomputed from its
/// co-located source text, and never bound from a value stored in the WAL (FR-002). The resulting
/// model identity is persisted alongside each group's `applied_seq` (FR-007, issue #440). The
/// sync bridge uses `Handle::current().block_on` rather than building its own runtime.
pub fn run_full_recovery_sequence(
    db_path: &str,
    group_id: &str,
    wal_root: &Path,
    embedding_dim: usize,
    sink: Arc<dyn TelemetrySink>,
    embedder_ctx: EmbedderContext,
) -> Result<(Db, RecoveryReport), Error> {
    // Issue #1080 (LadybugDB/ladybug#1553): refuse before any file is moved.
    // Remove with `db_path_guard`.
    crate::db_path_guard::check_database_path(db_path)?;
    let wal_dir = crate::wal_group::group_wal_dir(wal_root, group_id)?;
    sink.emit(TelemetryEvent::WalAutoRecovery {
        ts_ms: now_ms(),
        phase: "corruption_detected".to_string(),
        from_seq: None,
        cursor_reason: None,
        mutations_replayed: None,
        elapsed_ms: None,
        fallback_reason: None,
    });

    // ── Step 1: reopen at the last checkpoint ────────────────────────────────
    let drop_started = Instant::now();
    let database_missing = matches!(
        std::fs::symlink_metadata(db_path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    );
    // What the reopen moved aside before giving up, to put back if the rebuild fails too.
    let mut set_aside_logs = MovedLogs::default();
    // Opening a missing database would create an empty one and catch up only `group_id`.
    let reopened = if database_missing {
        Err("the database file is missing".to_string())
    } else {
        match reopen_at_checkpoint(db_path, embedding_dim, &sink) {
            Ok(db) => Ok(db),
            Err(ReopenError::Abort(e)) => return Err(e),
            Err(ReopenError::Failed(e, moved)) => {
                set_aside_logs = *moved;
                Err(format!("drop_lbug_wal failed: {e}"))
            }
        }
    };
    let drop_elapsed_ms = drop_started.elapsed().as_millis() as u64;

    let caught_up = match reopened {
        Ok(db) => catch_up(
            db,
            group_id,
            &wal_dir,
            wal_root,
            embedding_dim,
            &sink,
            &embedder_ctx,
            drop_elapsed_ms,
        )?,
        Err(reason) => {
            sink.emit(TelemetryEvent::WalAutoRecovery {
                ts_ms: now_ms(),
                phase: "fallback_triggered".to_string(),
                from_seq: None,
                cursor_reason: None,
                mutations_replayed: None,
                elapsed_ms: None,
                fallback_reason: Some(reason.clone()),
            });
            eprintln!(
                "liminis-context-graph: startup recovery: {reason}, falling back to full rebuild"
            );
            let on_replayed = |stats: &RebuildStats| {
                sink.emit(TelemetryEvent::WalAutoRecovery {
                    ts_ms: now_ms(),
                    phase: "replay_complete".to_string(),
                    from_seq: Some(0),
                    cursor_reason: Some(CursorReason::NoEpisodes.as_str().to_string()),
                    mutations_replayed: Some(stats.lines_replayed),
                    elapsed_ms: Some(stats.replay_elapsed_ms),
                    fallback_reason: Some(reason.clone()),
                });
            };
            let (db, stats) = rebuild_database(
                db_path,
                wal_root,
                embedding_dim,
                &sink,
                &embedder_ctx,
                on_replayed,
            )
            .map_err(|e| {
                if set_aside_logs.is_empty() {
                    return e;
                }
                Error::Ipc(format!("{e}; {}", set_aside_logs.put_back(db_path)))
            })?;
            CaughtUp {
                db,
                episodes_before: 0,
                from_seq: 0,
                cursor_reason: CursorReason::NoEpisodes,
                mutations_replayed: stats.lines_replayed,
                replay_elapsed_ms: stats.replay_elapsed_ms,
                fallback_reason: Some(reason),
            }
        }
    };
    let CaughtUp {
        db,
        episodes_before,
        from_seq,
        cursor_reason,
        mutations_replayed,
        replay_elapsed_ms,
        fallback_reason,
    } = caught_up;

    sink.emit(TelemetryEvent::WalAutoRecovery {
        ts_ms: now_ms(),
        phase: "index_build_complete".to_string(),
        from_seq: Some(from_seq),
        cursor_reason: Some(cursor_reason.as_str().to_string()),
        mutations_replayed: Some(mutations_replayed),
        elapsed_ms: None,
        fallback_reason: fallback_reason.clone(),
    });

    let episodes_after = {
        let conn = db.connect()?;
        conn.count_nodes("Episodic").unwrap_or(0)
    };

    sink.emit(TelemetryEvent::WalAutoRecovery {
        ts_ms: now_ms(),
        phase: "recovery_complete".to_string(),
        from_seq: Some(from_seq),
        cursor_reason: Some(cursor_reason.as_str().to_string()),
        mutations_replayed: Some(mutations_replayed),
        elapsed_ms: Some(drop_elapsed_ms + replay_elapsed_ms),
        fallback_reason,
    });

    Ok((
        db,
        RecoveryReport {
            episodes_before,
            mutations_replayed,
            episodes_after,
            indexes_rebuilt: true,
            from_seq,
            cursor_reason,
            drop_elapsed_ms,
        },
    ))
}

/// A recovered database, replayed and indexed, and how it got there.
struct CaughtUp {
    db: Db,
    episodes_before: u64,
    from_seq: u64,
    cursor_reason: CursorReason,
    mutations_replayed: u64,
    replay_elapsed_ms: u64,
    fallback_reason: Option<String>,
}

/// Steps 2 and 3 for a database that reopened: replays whatever `group_id`'s WAL holds that the
/// database does not ([`derive_resume_cursor`]), then rebuilds the indexes.
#[allow(clippy::too_many_arguments)] // one caller; the sequence's own parameters
fn catch_up(
    db: Db,
    group_id: &str,
    wal_dir: &Path,
    wal_root: &Path,
    embedding_dim: usize,
    sink: &Arc<dyn TelemetrySink>,
    embedder_ctx: &EmbedderContext,
    drop_elapsed_ms: u64,
) -> Result<CaughtUp, Error> {
    sink.emit(TelemetryEvent::WalAutoRecovery {
        ts_ms: now_ms(),
        phase: "checkpoint_drop_complete".to_string(),
        from_seq: None,
        cursor_reason: None,
        mutations_replayed: None,
        elapsed_ms: Some(drop_elapsed_ms),
        fallback_reason: None,
    });

    // ── Step 2: resume-cursor derivation ─────────────────────────────────────
    let (from_seq, cursor_reason, episodes_before) = {
        let conn = db.connect()?;
        // As the ordinary startup does before it reads a position (issue #378).
        if let Err(e) = conn.migrate_legacy_singleton_wal_position(group_id) {
            eprintln!(
                "liminis-context-graph: recovery: legacy singleton WalPosition migration failed (non-fatal): {e}"
            );
        }
        let (seq, reason) = derive_resume_cursor(&conn, group_id, wal_dir)?;
        (seq, reason, conn.count_nodes("Episodic").unwrap_or(0))
    };
    sink.emit(TelemetryEvent::WalAutoRecovery {
        ts_ms: now_ms(),
        phase: "cursor_derived".to_string(),
        from_seq: Some(from_seq),
        cursor_reason: Some(cursor_reason.as_str().to_string()),
        mutations_replayed: None,
        elapsed_ms: None,
        fallback_reason: None,
    });

    // ── Step 3: drop FTS, replay WAL mutations, rebuild indexes ──────────────
    let embedding_identity = embedder_ctx.identity();
    let replay_started = Instant::now();
    let (mutations_replayed, replay_elapsed_ms) = {
        let conn = db.connect()?;
        schema::drop_fts_indexes(&conn);
        // With nothing replayed, no position is written either, so the recorded one still shows
        // the reset to `knowledge_rebuild_from_wal` until a live write replaces it.
        let stats = if cursor_reason == CursorReason::GenerationMismatch {
            eprintln!(
                "liminis-context-graph: recovery: the workspace log at {} is not the generation \
                 the database was built from; nothing was replayed from it (see \
                 knowledge_rebuild_from_wal with force_clear)",
                wal_dir.display()
            );
            None
        } else {
            Some(WalReplayer::new(wal_dir).replay_opts(
                &conn,
                ReplayOptions {
                    from_seq,
                    group_id: Some(group_id.to_string()),
                    ..ReplayOptions::new(embedder_ctx.recompute_fn_via_handle(), embedding_dim)
                },
            )?)
        };
        let lines_replayed = stats.as_ref().map_or(0, |s| s.lines_replayed);
        let replay_elapsed_ms = replay_started.elapsed().as_millis() as u64;
        sink.emit(TelemetryEvent::WalAutoRecovery {
            ts_ms: now_ms(),
            phase: "replay_complete".to_string(),
            from_seq: Some(from_seq),
            cursor_reason: Some(cursor_reason.as_str().to_string()),
            mutations_replayed: Some(lines_replayed),
            elapsed_ms: Some(replay_elapsed_ms),
            fallback_reason: None,
        });
        finish_replayed_database(&conn, wal_root, embedding_dim)?;
        let positions: Vec<_> = stats
            .and_then(|stats| {
                Some((
                    group_id.to_string(),
                    stats.last_committed_seq?,
                    crate::wal_generation::read_generation(wal_dir),
                    stats.embeddings_recompute_had_no_failures(),
                ))
            })
            .into_iter()
            .collect();
        persist_positions(&conn, &positions, &embedding_identity);
        (lines_replayed, replay_elapsed_ms)
    };

    Ok(CaughtUp {
        db,
        episodes_before,
        from_seq,
        cursor_reason,
        mutations_replayed,
        replay_elapsed_ms,
        fallback_reason: None,
    })
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    use std::io::Write;

    use crate::db::Db;

    fn make_db_with_schema(dir: &tempfile::TempDir) -> Db {
        let db_path = dir.path().join("test.db").to_str().unwrap().to_string();
        let db = Db::open(&db_path).unwrap();
        {
            let conn = db.connect().unwrap();
            conn.init_schema(4).unwrap();
        }
        db
    }

    fn write_wal_line(wal_dir: &Path, filename: &str, seq: u64, uuid: &str) {
        let content = format!(
            "{{\"seq\":{seq},\"ts\":\"2026-01-01T00:00:00Z\",\"db\":\"test\",\
             \"cypher\":\"CREATE (:Episodic {{uuid: $uuid}})\",\
             \"params\":{{\"uuid\":\"{uuid}\"}}}}\n"
        );
        let path = wal_dir.join(filename);
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        f.write_all(content.as_bytes()).unwrap();
    }

    fn write_wal_mentions_line(wal_dir: &Path, filename: &str, seq: u64, ep_uuid: &str) {
        let content = format!(
            "{{\"seq\":{seq},\"ts\":\"2026-01-01T00:00:00Z\",\"db\":\"test\",\
             \"cypher\":\"MERGE (:MENTIONS {{ep: $ep}})\",\
             \"params\":{{\"ep\":\"{ep_uuid}\"}}}}\n"
        );
        let path = wal_dir.join(filename);
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        f.write_all(content.as_bytes()).unwrap();
    }

    #[test]
    fn resume_cursor_prefers_the_recorded_position() {
        let dir = tempfile::TempDir::new().unwrap();
        let wal_dir = dir.path().join("wal");
        std::fs::create_dir_all(&wal_dir).unwrap();
        let db = make_db_with_schema(&dir);
        let conn = db.connect().unwrap();
        let resume = || derive_resume_cursor(&conn, "g", &wal_dir).unwrap();

        // Nothing recorded, and `0`: the episode cursor decides.
        assert_eq!(resume(), (0, CursorReason::NoEpisodes));
        conn.set_wal_position("g", 0, None, None).unwrap();
        assert_eq!(resume(), (0, CursorReason::NoEpisodes));

        conn.set_wal_position("g", 7, None, None).unwrap();
        assert_eq!(resume(), (8, CursorReason::AppliedPosition));

        // A position from another generation says nothing about the stream on disk. A stream
        // that gained a generation since the position was recorded was reset too.
        let generation_file = wal_dir.join(".wal-generation.json");
        std::fs::write(&generation_file, r#"{"generation":"gen-b"}"#).unwrap();
        assert_eq!(resume(), (8, CursorReason::GenerationMismatch));
        conn.set_wal_position("g", 7, Some("gen-b"), None).unwrap();
        assert_eq!(resume(), (8, CursorReason::AppliedPosition));
        conn.set_wal_position("g", 7, Some("gen-a"), None).unwrap();
        assert_eq!(resume(), (8, CursorReason::GenerationMismatch));
        // A recorded generation that can no longer be read is unknown (ADR-0414).
        std::fs::remove_file(&generation_file).unwrap();
        assert_eq!(resume(), (8, CursorReason::GenerationMismatch));
    }

    // FR-006: a panic part-way through a replacement is a failure like any other.
    #[test]
    fn a_panic_while_replacing_the_database_puts_the_old_files_back() {
        let dir = tempfile::TempDir::new().unwrap();
        let db_path = dir.path().join("t.db").to_str().unwrap().to_string();
        std::fs::write(&db_path, "old database").unwrap();
        std::fs::write(format!("{db_path}.wal"), "old log").unwrap();
        let sink: Arc<dyn TelemetrySink> = Arc::new(crate::telemetry::NoopSink);

        let result: Result<(), Error> = replace_database(&db_path, &sink, || {
            std::fs::write(&db_path, "partial")?;
            std::fs::write(format!("{db_path}.shadow"), "partial")?;
            panic!("replay blew up");
        });

        let message = result.unwrap_err().to_string();
        assert!(message.contains("replay blew up"), "{message}");
        assert!(message.contains("put back"), "{message}");
        assert_eq!(std::fs::read_to_string(&db_path).unwrap(), "old database");
        assert_eq!(
            std::fs::read_to_string(format!("{db_path}.wal")).unwrap(),
            "old log"
        );
        assert!(!Path::new(&format!("{db_path}.shadow")).exists());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    /// A database with one log moved aside, as a reopen leaves it.
    fn database_with_a_moved_log(dir: &tempfile::TempDir) -> (String, PathBuf, PathBuf, MovedLogs) {
        let db_path = dir.path().join("t.db").to_str().unwrap().to_string();
        let original = dir.path().join("t.db.wal");
        let current = dir.path().join("t.db.wal.corrupt-x");
        std::fs::write(&db_path, "database").unwrap();
        std::fs::write(&current, "moved").unwrap();
        let mut moved = MovedLogs::default();
        moved.push(&db_path, original.clone(), current.clone());
        (db_path, original, current, moved)
    }

    // Issue #1087 with #1088: a log that could not be prepared ends the recovery, and what the
    // reopen had moved goes back.
    #[test]
    fn a_log_preparation_failure_aborts_and_puts_the_moved_log_back() {
        let dir = tempfile::TempDir::new().unwrap();
        let (db_path, original, current, moved) = database_with_a_moved_log(&dir);

        let cause = Error::LogPreparation("could not write".to_string());
        assert!(matches!(
            classify_open_failure(cause),
            ReopenError::Abort(_)
        ));
        let cause = Error::LogPreparation("could not write".to_string());
        assert!(matches!(
            abort_reopen(&db_path, &moved, cause),
            ReopenError::Abort(Error::LogPreparation(_))
        ));
        assert_eq!(std::fs::read_to_string(&original).unwrap(), "moved");
        assert!(!current.exists());
    }

    #[test]
    fn another_abort_leaves_the_moved_log_aside() {
        let dir = tempfile::TempDir::new().unwrap();
        let (db_path, original, _, moved) = database_with_a_moved_log(&dir);
        abort_reopen(&db_path, &moved, Error::Ipc("held".to_string()));
        assert!(!original.exists());
    }

    #[test]
    fn putting_a_log_back_never_overwrites() {
        let dir = tempfile::TempDir::new().unwrap();
        let (db_path, original, current, moved) = database_with_a_moved_log(&dir);
        std::fs::write(&original, "newer").unwrap();

        let outcome = moved.put_back(&db_path);

        assert!(outcome.contains("t.db.wal.corrupt-x"), "{outcome}");
        assert_eq!(std::fs::read_to_string(&original).unwrap(), "newer");
        assert_eq!(std::fs::read_to_string(&current).unwrap(), "moved");
    }

    // A log belongs to the database file it was moved from: over a changed file, replaying it
    // could apply its changes twice.
    #[test]
    fn a_log_stays_aside_when_the_database_file_has_changed() {
        let dir = tempfile::TempDir::new().unwrap();
        let (db_path, original, current, moved) = database_with_a_moved_log(&dir);
        std::fs::write(&db_path, "database, checkpointed since").unwrap();

        let outcome = moved.put_back(&db_path);

        assert!(outcome.contains("has changed"), "{outcome}");
        assert!(outcome.contains("t.db.wal.corrupt-x"), "{outcome}");
        assert!(!original.exists());
        assert!(current.exists());
    }

    // FR-012 (d): empty DB → from_seq = 0, CursorReason::NoEpisodes
    #[test]
    fn cursor_no_episodes() {
        let dir = tempfile::TempDir::new().unwrap();
        let wal_dir = dir.path().join("wal");
        std::fs::create_dir_all(&wal_dir).unwrap();

        let db = make_db_with_schema(&dir);
        let conn = db.connect().unwrap();
        let (seq, reason) = derive_episode_cursor(&conn, "g", &wal_dir).unwrap();
        assert_eq!(seq, 0);
        assert_eq!(reason, CursorReason::NoEpisodes);
    }

    // FR-012 (e): episode uuid not found in WAL → from_seq = 0, CursorReason::UuidNotFound
    #[test]
    fn cursor_uuid_not_found_in_wal() {
        let dir = tempfile::TempDir::new().unwrap();
        let wal_dir = dir.path().join("wal");
        std::fs::create_dir_all(&wal_dir).unwrap();

        let db = make_db_with_schema(&dir);
        // Insert an episode directly into DB (bypassing WAL, so uuid won't appear in WAL)
        {
            let conn = db.connect().unwrap();
            conn.raw_query(
                "CREATE (:Episodic {uuid: 'ep-not-in-wal', name: 'Test', group_id: 'g', \
                 created_at: timestamp('2026-01-01'), source: 'text', \
                 source_description: '', content: 'test', valid_at: timestamp('2026-01-01')})",
            )
            .unwrap();
        }
        // Write a WAL file with a different uuid
        write_wal_line(&wal_dir, "0001.jsonl", 5, "ep-different-uuid");

        let conn = db.connect().unwrap();
        let (seq, reason) = derive_episode_cursor(&conn, "g", &wal_dir).unwrap();
        assert_eq!(seq, 0);
        assert_eq!(reason, CursorReason::UuidNotFound);
    }

    // FR-012 (c): DB with one episode and matching WAL file → returns correct seq
    #[test]
    fn cursor_uuid_match_returns_seq() {
        let dir = tempfile::TempDir::new().unwrap();
        let wal_dir = dir.path().join("wal");
        std::fs::create_dir_all(&wal_dir).unwrap();

        let ep_uuid = "ep-abc-123";
        let db = make_db_with_schema(&dir);
        {
            let conn = db.connect().unwrap();
            conn.raw_query(&format!(
                "CREATE (:Episodic {{uuid: '{ep_uuid}', name: 'Test', group_id: 'g', \
                 created_at: timestamp('2026-01-01'), source: 'text', \
                 source_description: '', content: 'test', valid_at: timestamp('2026-01-01')}})"
            ))
            .unwrap();
        }
        // CREATE at seq 10, MENTIONS at seq 15
        write_wal_line(&wal_dir, "0001.jsonl", 10, ep_uuid);
        write_wal_mentions_line(&wal_dir, "0001.jsonl", 15, ep_uuid);

        let conn = db.connect().unwrap();
        let (seq, reason) = derive_episode_cursor(&conn, "g", &wal_dir).unwrap();
        // Must take the minimum seq across all matches
        assert_eq!(seq, 10);
        assert_eq!(reason, CursorReason::UuidMatch);
    }

    // Minimum seq across multiple files
    #[test]
    fn cursor_takes_minimum_seq_across_files() {
        let dir = tempfile::TempDir::new().unwrap();
        let wal_dir = dir.path().join("wal");
        std::fs::create_dir_all(&wal_dir).unwrap();

        let ep_uuid = "ep-multi-file";
        let db = make_db_with_schema(&dir);
        {
            let conn = db.connect().unwrap();
            conn.raw_query(&format!(
                "CREATE (:Episodic {{uuid: '{ep_uuid}', name: 'Test', group_id: 'g', \
                 created_at: timestamp('2026-01-01'), source: 'text', \
                 source_description: '', content: 'test', valid_at: timestamp('2026-01-01')}})"
            ))
            .unwrap();
        }
        write_wal_mentions_line(&wal_dir, "0001.jsonl", 20, ep_uuid);
        write_wal_line(&wal_dir, "0002.jsonl", 7, ep_uuid);

        let conn = db.connect().unwrap();
        let (seq, reason) = derive_episode_cursor(&conn, "g", &wal_dir).unwrap();
        assert_eq!(seq, 7);
        assert_eq!(reason, CursorReason::UuidMatch);
    }

    // ── backfill_applied_seq_if_absent (issue #353) ─────────────────────────────

    /// Fresh DB (no episodes) → backfill writes `0` directly, without touching the WAL dir at
    /// all (a nonexistent wal_dir must not cause an error, since the episode-count guard short
    /// -circuits before any WAL scan).
    #[test]
    fn backfill_fresh_db_writes_zero_without_scanning_wal() {
        let dir = tempfile::TempDir::new().unwrap();
        let wal_dir = dir.path().join("wal-does-not-exist");
        let db = make_db_with_schema(&dir);
        let conn = db.connect().unwrap();

        backfill_applied_seq_if_absent(&conn, "g", &wal_dir).unwrap();

        assert_eq!(conn.get_wal_position("g").unwrap().applied_seq, Some(0));
    }

    /// A DB with zero `Episodic` nodes but a surviving `Entity` (e.g. every episode was
    /// deleted via `remove_episode`, which only `DETACH DELETE`s the `Episodic` node, never
    /// the entities it created — db.rs) must NOT be treated as "genuinely fresh." Backfilling
    /// to `0` here would falsely claim "known, nothing applied" for a graph that actually has
    /// unrecorded content; `null` (backfill declined) is the correct, safe report.
    #[test]
    fn backfill_entity_survives_episode_deletion_is_not_treated_as_fresh() {
        let dir = tempfile::TempDir::new().unwrap();
        let wal_dir = dir.path().join("wal-does-not-exist");
        let db = make_db_with_schema(&dir);
        {
            let conn = db.connect().unwrap();
            conn.raw_query("CREATE (:Entity {uuid: 'orphaned-entity', group_id: 'g'})")
                .unwrap();
        }
        let conn = db.connect().unwrap();

        backfill_applied_seq_if_absent(&conn, "g", &wal_dir).unwrap();

        assert_eq!(
            conn.get_wal_position("g").unwrap().applied_seq,
            None,
            "an Entity-only DB (no episodes) must not be backfilled to 0 — its position is \
             genuinely unknown, not known-empty"
        );
    }

    /// SC-005: a populated DB with no persisted applied-seq record backfills to the episode
    /// cursor's seq, derived via ADR-0026's retroactive mechanism — not `null`.
    #[test]
    fn backfill_populated_db_uuid_match_writes_cursor_seq() {
        let dir = tempfile::TempDir::new().unwrap();
        let wal_dir = dir.path().join("wal");
        std::fs::create_dir_all(&wal_dir).unwrap();

        let ep_uuid = "ep-backfill-match";
        let db = make_db_with_schema(&dir);
        {
            let conn = db.connect().unwrap();
            conn.raw_query(&format!(
                "CREATE (:Episodic {{uuid: '{ep_uuid}', name: 'Test', group_id: 'g', \
                 created_at: timestamp('2026-01-01'), source: 'text', \
                 source_description: '', content: 'test', valid_at: timestamp('2026-01-01')}})"
            ))
            .unwrap();
        }
        write_wal_line(&wal_dir, "0001.jsonl", 41, ep_uuid);

        let conn = db.connect().unwrap();
        backfill_applied_seq_if_absent(&conn, "g", &wal_dir).unwrap();

        assert_eq!(conn.get_wal_position("g").unwrap().applied_seq, Some(41));
    }

    /// SC-007: a populated DB whose last episode's uuid is absent from the WAL leaves
    /// `applied_seq` as `null` (row absent) — the one case where `null` remains correct,
    /// documented action being a full rebuild.
    #[test]
    fn backfill_populated_db_uuid_not_found_leaves_null() {
        let dir = tempfile::TempDir::new().unwrap();
        let wal_dir = dir.path().join("wal");
        std::fs::create_dir_all(&wal_dir).unwrap();

        let db = make_db_with_schema(&dir);
        {
            let conn = db.connect().unwrap();
            conn.raw_query(
                "CREATE (:Episodic {uuid: 'ep-backfill-not-found', name: 'Test', \
                 group_id: 'g', created_at: timestamp('2026-01-01'), source: 'text', \
                 source_description: '', content: 'test', valid_at: timestamp('2026-01-01')})",
            )
            .unwrap();
        }
        write_wal_line(&wal_dir, "0001.jsonl", 5, "ep-completely-different");

        let conn = db.connect().unwrap();
        backfill_applied_seq_if_absent(&conn, "g", &wal_dir).unwrap();

        assert_eq!(conn.get_wal_position("g").unwrap().applied_seq, None);
    }

    /// A DB that already has a persisted position must not be overwritten by backfill —
    /// idempotent, and doesn't relitigate a value that may have advanced since.
    #[test]
    fn backfill_is_a_noop_when_row_already_present() {
        let dir = tempfile::TempDir::new().unwrap();
        let wal_dir = dir.path().join("wal");
        std::fs::create_dir_all(&wal_dir).unwrap();

        let db = make_db_with_schema(&dir);
        let conn = db.connect().unwrap();
        conn.set_wal_position("g", 99, None, None).unwrap();

        backfill_applied_seq_if_absent(&conn, "g", &wal_dir).unwrap();

        assert_eq!(conn.get_wal_position("g").unwrap().applied_seq, Some(99));
    }

    /// FR-010 (issue #378): in a multi-group database, backfilling group A must never derive
    /// its position from group B's episode, even when B's episode is the more recently created
    /// one. Group A here is "populated but episode-less" (an Entity of its own, but no episode)
    /// — the same ambiguous state `backfill_entity_survives_episode_deletion_is_not_treated_as_fresh`
    /// covers in the single-group case — so its backfill must degrade to `null`, not silently
    /// borrow B's cursor (which an unscoped `count_episodics_by_group_ids`/`derive_episode_cursor`
    /// would do, since B's episode is the only one in the database).
    #[test]
    fn backfill_does_not_borrow_a_different_groups_episode() {
        let dir = tempfile::TempDir::new().unwrap();
        let wal_dir = dir.path().join("wal");
        std::fs::create_dir_all(&wal_dir).unwrap();

        let db = make_db_with_schema(&dir);
        {
            let conn = db.connect().unwrap();
            // Group A has an Entity of its own but no episode — populated, not genuinely fresh.
            conn.raw_query(
                "CREATE (:Entity {uuid: 'entity-group-a', name: 'A', group_id: 'group-a', \
                 labels: ['Entity'], created_at: timestamp('2026-01-01'), \
                 name_embedding: [1.0, 0.0, 0.0, 0.0], summary: '', attributes: '{}'})",
            )
            .unwrap();
            // Only group B has an episode.
            conn.raw_query(
                "CREATE (:Episodic {uuid: 'ep-group-b', name: 'Test', group_id: 'group-b', \
                 created_at: timestamp('2026-01-01'), source: 'text', \
                 source_description: '', content: 'test', valid_at: timestamp('2026-01-01')})",
            )
            .unwrap();
        }
        write_wal_line(&wal_dir, "0001.jsonl", 7, "ep-group-b");

        let conn = db.connect().unwrap();
        backfill_applied_seq_if_absent(&conn, "group-a", &wal_dir).unwrap();
        backfill_applied_seq_if_absent(&conn, "group-b", &wal_dir).unwrap();

        assert_eq!(
            conn.get_wal_position("group-a").unwrap().applied_seq,
            None,
            "group-a has no episodes of its own and must not borrow group-b's cursor"
        );
        assert_eq!(
            conn.get_wal_position("group-b").unwrap().applied_seq,
            Some(7),
            "group-b's own backfill must still derive its own cursor correctly"
        );
    }

    /// FR-010: `derive_episode_cursor` itself, called directly for group A, must not pick up
    /// group B's more-recently-created episode uuid.
    #[test]
    fn derive_episode_cursor_is_scoped_to_its_own_group() {
        let dir = tempfile::TempDir::new().unwrap();
        let wal_dir = dir.path().join("wal");
        std::fs::create_dir_all(&wal_dir).unwrap();

        let db = make_db_with_schema(&dir);
        {
            let conn = db.connect().unwrap();
            conn.raw_query(
                "CREATE (:Episodic {uuid: 'ep-a', name: 'A', group_id: 'group-a', \
                 created_at: timestamp('2026-01-01'), source: 'text', \
                 source_description: '', content: 'test', valid_at: timestamp('2026-01-01')})",
            )
            .unwrap();
            // Created later than group-a's episode, so an unscoped lookup would prefer this one.
            conn.raw_query(
                "CREATE (:Episodic {uuid: 'ep-b', name: 'B', group_id: 'group-b', \
                 created_at: timestamp('2026-06-01'), source: 'text', \
                 source_description: '', content: 'test', valid_at: timestamp('2026-06-01')})",
            )
            .unwrap();
        }
        write_wal_line(&wal_dir, "0001.jsonl", 3, "ep-a");
        write_wal_line(&wal_dir, "0001.jsonl", 9, "ep-b");

        let conn = db.connect().unwrap();
        let (seq, reason) = derive_episode_cursor(&conn, "group-a", &wal_dir).unwrap();
        assert_eq!(
            seq, 3,
            "must derive group-a's own episode's seq, not group-b's later one"
        );
        assert_eq!(reason, CursorReason::UuidMatch);
    }
}
