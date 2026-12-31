use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use lbug::{LogicalType, Value};

use crate::{
    error::Error,
    pointer::EndpointSide,
    types::{EntityRow, EpisodicRow, MentionsEdge, PassageResult, RelatesToEdge},
};

/// Supersession state plus source identity of one episode (`get_episode_provenance`, #860).
#[derive(Debug, Clone)]
pub struct EpisodeProvenance {
    pub supersession: crate::belief::EpisodeSupersession,
    /// `None` on a legacy row (#853).
    pub source_file: Option<String>,
    pub source_description: String,
}

/// Map from entity UUID to (episode_uuids, source_descriptions), positionally aligned.
type EpisodeInfoMap = HashMap<String, (Vec<String>, Vec<String>)>;

/// One entity's capped mention list plus the true total (issue #1033). See
/// [`Conn::entity_mentions_capped`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MentionPage {
    /// Newest first; index-aligned with `source_descriptions`.
    pub episode_uuids: Vec<String>,
    pub source_descriptions: Vec<String>,
    /// Total distinct mentioning episodes (>= the list length).
    pub total: usize,
}

/// Mutations drained from a `Conn` and bucketed by the `group_id` whose data they modify
/// (issue #385). Used by the two handlers that are multi-group by design — `group_purge` and
/// `cross_group::rebind_pointers_impl` — so each group's mutations can be flushed to that
/// group's own WAL stream instead of all landing on one caller-named group (FR-001).
pub type GroupedMutations = BTreeMap<String, Vec<(String, serde_json::Value)>>;

/// What a hard delete (`remove_episodes_by_source` / `remove_episodes_by_chunk_id`) did (issue
/// #859, ADR-0859).
#[derive(Debug, Default)]
pub struct DeleteOutcome {
    /// UUIDs of the deleted episodes.
    pub uuids: Vec<String>,
    /// Deletion mutations bucketed by the `group_id` each one removed data from (issue #402).
    pub grouped: GroupedMutations,
    /// Entities that lost a mention in this delete and are now mentioned by no existing episode.
    pub orphaned_entity_uuids: Vec<String>,
    /// Entities / edges deleted by `prune_orphans`; always 0 without it.
    pub pruned_entity_count: usize,
    pub pruned_edge_count: usize,
}

pub struct Db {
    inner: lbug::Database,
    /// Observability for the `Entity.lookup_key` ART-index-backed lookup (issue #221,
    /// ADR-0221; supersedes ADR-0038's in-process `NameIndex`). Lives on `Db` (not `Conn`)
    /// because it must survive across requests; `AppState.db` is swapped wholesale on
    /// `clear_all`/recovery, so a fresh `Db` naturally starts with default (trusted, no
    /// fallback scans yet) status.
    lookup_key_status: LookupKeyStatus,
    /// Count and timestamp of backstop FTS rebuilds (issue #649, ADR-0649); surfaced through
    /// `knowledge_status`. On `Db` for the same reason as `lookup_key_status`.
    fts_repair_status: FtsRepairStatus,
}

/// Observability for the statement-level FTS backstop (issue #649, ADR-0649): how many times a
/// write hit a stale-index error and `Conn` rebuilt all 3 FTS indexes and retried, and when the
/// last such repair finished. The error reads `Detected a stale string primary-key hash index
/// entry (issue #1092) …` on lbug 0.23 and later and `FTS index '<idx>' is inconsistent` on older
/// versions (see `error::is_fts_inconsistent_error`). The open-time marker-driven rebuild is a
/// one-time, logged event and is deliberately not counted here.
#[derive(Default)]
pub struct FtsRepairStatus {
    /// `(count, last_unix_ms)` under one lock so a reader never sees a count paired with
    /// another repair's timestamp (or a timestamp with a count of 0).
    inner: std::sync::Mutex<(u64, u64)>,
}

impl FtsRepairStatus {
    fn record(&self, now_ms: u64) {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        g.0 += 1;
        g.1 = now_ms;
    }

    fn snapshot(&self) -> (u64, Option<u64>) {
        let g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        (g.0, Some(g.1).filter(|ms| *ms != 0))
    }
}

/// Observability for the `lookup_key` ART-index design, surfaced through `knowledge_status`'s
/// `name_index_trusted`/`name_index_fallback_scans` JSON fields (kept on the wire for IPC/
/// Python-side compatibility; FR-012). Narrower than `NameIndex`'s old trust flag: `migrated`
/// reports whether the one-shot `lookup_key` backfill migration (`schema::migrate`) completed
/// without error, not whether every row's key is currently fresh — the database is the source
/// of truth for that now, so there is no per-write staleness to track. `fallback_scans` keeps
/// counting exactly what it counted before: every time `get_entity_by_name_ci_with_scan_fallback`
/// (the Site 1 authority lookup, FR-010) had to fall back past the index.
pub struct LookupKeyStatus {
    migrated: AtomicBool,
    fallback_scans: AtomicU64,
    /// Superset registry of the entity kinds this database is known to hold (issue #615), always
    /// containing the default kind. Broad (kind-less) name resolution probes the `lookup_key`
    /// ART index once per known kind, so an all-`Entity` database pays exactly the single
    /// indexed probe it paid before kinds existed. Seeded by `Conn::refresh_known_kinds` (open,
    /// post-replay backfill funnel) and grown by `insert_entity`; an out-of-band write of a
    /// brand-new kind is invisible until the next refresh — the same accepted limitation as
    /// ADR-0221 FR-011.
    known_kinds: RwLock<BTreeSet<String>>,
}

impl Default for LookupKeyStatus {
    fn default() -> Self {
        Self {
            migrated: AtomicBool::new(true),
            fallback_scans: AtomicU64::new(0),
            known_kinds: RwLock::new(BTreeSet::from([crate::types::DEFAULT_KIND.to_string()])),
        }
    }
}

/// The persisted consumer-side WAL position for one group (issue #353, made per-group by
/// issue #378, scoped to a generation by issue #387): `applied_seq` and the generation it was
/// recorded against, always read/written together as a single row so a caller can never see one
/// without the other — splitting them would reintroduce the two-read/write coordination problem
/// ADR-0353's single-row design was built to avoid (see ADR-0387).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WalPositionRecord {
    /// `None` iff no position has ever been recorded for this group. Row-absence is the sole
    /// representation of "unknown" — both "never written" (fresh group, backfill not yet run)
    /// and "backfill failed" collapse to this, distinct from a written `0` ("nothing applied
    /// yet, but known").
    pub applied_seq: Option<u64>,
    /// The generation `applied_seq` was recorded against. `None` means either no position has
    /// ever been recorded, or the position was recorded before issue #387 (a pre-existing stream
    /// with no generation concept yet) — both collapse to "unknown," never treated as a mismatch
    /// (FR-009).
    pub generation: Option<String>,
    /// The embedding model identifier under which this group's currently-applied vectors were
    /// computed (issue #440, FR-007). `None` means either no position has ever been recorded, or
    /// the position was recorded before this issue (or by a call site with recompute disabled) —
    /// both collapse to "unknown," never treated as a mismatch, mirroring `generation`'s FR-009
    /// semantics.
    pub embedding_model: Option<String>,
    /// The embedding vector dimension paired with `embedding_model`. Always `Some` exactly when
    /// `embedding_model` is `Some` — both are written together by `set_wal_position`.
    pub embedding_dim: Option<i64>,
    /// The effective **document** prefix the group's stored vectors were computed under (issue
    /// #790, FR-008). `None` — a pre-#790 row, or no identity recorded — is read as the empty
    /// prefix by every comparison (FR-011), so upgrading under profile `none` is a `match`.
    pub embedding_doc_prefix: Option<String>,
}

/// A chunk's live same-named episodes, partitioned by attribution (issue #292, ADR-0292).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChunkLineage {
    /// UUIDs a chunk ingest may supersede: `write_path` is NULL (legacy) or `chunk`.
    pub eligible: Vec<String>,
    /// `(uuid, source_description)` of live same-named episodes written by another path; left alone.
    pub left_alone: Vec<(String, String)>,
}

/// One live same-named episode as read by [`Conn::live_chunk_snapshot_for_chunk`] (issue #858,
/// ADR-0858): just the columns `knowledge_process_chunk` compares against a resubmission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkLiveSnapshot {
    pub uuid: String,
    pub content: String,
    pub attributes: String,
    /// Stored `origin`; `None` on a legacy row (read as `primary`).
    pub origin: Option<String>,
    pub source_file: Option<String>,
    pub source_description: String,
    /// `valid_at` as microseconds since the Unix epoch; `None` when NULL or unparsable, which
    /// counts as a difference (fail closed).
    pub valid_at_us: Option<i64>,
    pub doc_id: Option<String>,
    pub write_path: Option<String>,
    /// Document-mode content hash; always `None` on a chunk-mode row.
    pub chunk_hash: Option<String>,
    /// The row carries a scheduled (future-effective) document supersession. It is still "live"
    /// today, but its belief is about to end, so an identical resubmission must take the ordinary
    /// path, which overrides it (issue #858 review).
    pub pending_supersession: bool,
}

/// Outcome of a name-aware extraction-time dedup candidate selection (issue #650, ADR-0650).
/// `vetoed` counts the above-threshold candidates discarded by the identifier-mismatch veto
/// that ranked ahead of `candidate` (all of them when `candidate` is `None`).
#[derive(Debug, Clone, Default)]
pub struct DedupSelection {
    pub candidate: Option<EntityRow>,
    pub vetoed: usize,
}

pub struct Conn<'db> {
    inner: lbug::Connection<'db>,
    /// Recorded mutations as `(cypher_template, json_params)` pairs, in execution order.
    /// DDL / non-parameterized writes via `raw_query`/`cypher_query` record
    /// `(sql, Value::Null)`; value-bearing writes via `exec_params` record
    /// `(template, params)`. Callers drain this after a write and pass the pairs to a
    /// WAL-flush helper. Order-preserving so bound-param and raw paths interleave
    /// correctly. See `wal_exec.rs` for the drain-and-flush pattern (ADR-0015).
    executed_mutations: RefCell<Vec<(String, serde_json::Value)>>,
    lookup_key_status: &'db LookupKeyStatus,
    fts_repair_status: &'db FtsRepairStatus,
    /// True between a successful `BEGIN TRANSACTION` and the matching `COMMIT`/`ROLLBACK`
    /// (maintained by [`Conn::exec_transaction_control`], which every explicit transaction in
    /// the repo goes through). The FTS backstop must not run index DDL inside a transaction.
    in_txn: Cell<bool>,
}

/// Serializes `Db::open` across threads. `INSTALL`/`LOAD EXTENSION` mutate a
/// *process-global* extension install location (not per-Database), so two
/// threads opening fresh Databases concurrently race that shared state and can
/// segfault the lbug C++ engine — a Linux-specific, schedule-sensitive crash
/// that surfaces under parallel `cargo test` (each test opens its own temp DB).
/// Production opens exactly one Database per service, so this lock is
/// contention-free outside the test suite. Poison-tolerant: a panic mid-open
/// must not wedge every other open.
static OPEN_LOCK: Mutex<()> = Mutex::new(());

/// Escapes a path for interpolation into `LOAD EXTENSION '<path>'` (issue #559).
///
/// This is a deliberate, narrow exception to ADR-0024's bound-parameter convention, not a
/// reversion of it: `LOAD EXTENSION` takes a literal path, not a bound parameter (mirroring the
/// same constraint the now-abandoned `CALL home_directory='<path>'` mechanism had — see
/// `lbug_extension_home`'s module doc for why that mechanism was replaced), unlike the
/// table-function `CALL FOO(...)` forms used elsewhere in this file. Reuses the exact
/// backslash-then-quote convention ADR-0022 documented before ADR-0024 superseded it, since that
/// is lbug's own escape sequence, verified independently of this one call site. See ADR-0559.
fn escape_cypher_string_literal(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\'', "\\'")
}

#[cfg(test)]
mod escape_cypher_string_literal_tests {
    use super::*;

    /// FR-006: a path containing a single quote (an operator-supplied `LCG_LBUG_HOME`, or an
    /// unusual `current_exe()` install location) must not be able to break out of the
    /// `LOAD EXTENSION '<path>'` string literal.
    #[test]
    fn single_quote_does_not_break_out_of_the_string_literal() {
        let escaped = escape_cypher_string_literal("/tmp/o'brien's extensions");
        assert_eq!(escaped, "/tmp/o\\'brien\\'s extensions");
        // Reassembled into the same statement shape db.rs uses, the escaped quotes must not
        // terminate the literal early.
        let statement = format!("LOAD EXTENSION '{escaped}'");
        assert_eq!(
            statement.matches('\'').count(),
            4,
            "expected exactly the 2 delimiting quotes plus 2 escaped quotes, got: {statement}"
        );
    }

    #[test]
    fn backslash_is_escaped_before_quote_handling() {
        let escaped = escape_cypher_string_literal(r"C:\staged\ext'ra");
        assert_eq!(escaped, r"C:\\staged\\ext\'ra");
    }

    #[test]
    fn plain_path_is_unchanged() {
        let escaped = escape_cypher_string_literal("/opt/lcg/.lbdb");
        assert_eq!(escaped, "/opt/lcg/.lbdb");
    }
}

impl Db {
    pub fn open(path: &str) -> Result<Self, Error> {
        // Issue #737: LCG_BUFFER_POOL_BYTES / LCG_MAX_THREADS are read on *every* open so that
        // recovery, rebuild, clear and migration-validation reopens all honour them (FR-009).
        let tuning = crate::lbug_config::LbugTuning::from_env()?;
        Self::open_with(path, &tuning)
    }

    /// Like [`Db::open`], but with an explicit lbug tuning instead of reading the environment.
    pub fn open_with(path: &str, tuning: &crate::lbug_config::LbugTuning) -> Result<Self, Error> {
        // Issue #1080: before lbug opens or creates anything (Windows non-ASCII paths,
        // LadybugDB/ladybug#1553). Remove with `db_path_guard`.
        crate::db_path_guard::check_database_path(path)?;
        let _open_guard = OPEN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Issue #1087: lbug replays the log inside `Database::new`, loading whatever extension
        // binaries it names, so records naming another version's must be neutralised first.
        let logs = crate::lbug_log_guard::prepare(path)?;
        let opened = lbug::Database::new(path, tuning.system_config()).map_err(|e| {
            if tuning.is_customized() {
                // Embed the original message verbatim so substring-based classification of
                // real corruption (`is_recoverable` in the service) is unaffected.
                Error::Config(format!(
                    "{}: {e}{}",
                    tuning.open_failure_context(),
                    tuning.open_failure_hint()
                ))
            } else {
                Error::from(e)
            }
        });
        let inner = match opened {
            Ok(inner) => inner,
            Err(e) => {
                logs.restore();
                return Err(e);
            }
        };
        // Both INSTALL and LOAD EXTENSION are write transactions in lbug,
        // and both must run before any vector / FTS use. Extensions persist at
        // the Database level (not per-Connection), so we set them up once here
        // — running them in connect() races concurrent callers. The OPEN_LOCK
        // above additionally serializes this block across Databases.
        let setup_conn = lbug::Connection::new(&inner)?;
        // Issue #559: load a pre-staged extension bundle (release-bundled or operator-provided)
        // directly by absolute path, bypassing INSTALL (and its network download to
        // extension.ladybugdb.com) entirely. Falls back to lbug's existing INSTALL-based default
        // behavior when neither a bundle nor an override is found — see
        // lbug_extension_home::resolve_extension_files for the precedence order.
        //
        // Deliberately NOT `CALL home_directory='<dir>'` + bare `INSTALL vector`/`LOAD EXTENSION
        // vector`: that mechanism was tried first and caused silent row loss in an unrelated
        // RELATES_TO dump/rebuild round trip whenever home_directory was redirected away from
        // the process's real home directory — reproduced deterministically across macOS and
        // Linux, isolated to the redirect itself (see issue #559's Validate-stage discussion).
        // `LOAD EXTENSION '<absolute path>'` never touches home_directory at all: a filesystem
        // path never equals lbug's OFFICIAL_EXTENSION table by exact string match, so
        // ExtensionManager::loadExtension treats it as a USER (not OFFICIAL) extension and
        // dlopen()s the given path directly.
        if let Some(files) = crate::lbug_extension_home::resolve_extension_files()? {
            // Windows (#581): lbug's extension DLLs import libssl-3-x64.dll/libcrypto-3-x64.dll,
            // shipped beside them in the bundle; this puts that directory on the DLL search path
            // (SetDllDirectoryW) before lbug's plain LoadLibraryW. Deliberately process-global —
            // it also removes the current directory from the search order, which is intended for a
            // service process, and any later DLL load in lcg inherits it. OPEN_LOCK only keeps
            // concurrent Db::open calls from racing each other over this setting; it does not
            // stop another thread in the process from calling LoadLibrary (directly or through
            // another crate) while the search path changes. In lcg's single-database service
            // process nothing else loads DLLs concurrently with opening the DB, so that is
            // accepted rather than guarded. A no-op on other platforms.
            crate::lbug_extension_home::expose_extension_dependencies(&files)?;
            for path in [&files.vector, &files.fts] {
                // `to_string_lossy()` would silently replace invalid bytes, which could turn a
                // non-UTF-8 path into a *different*, plausible-looking path that doesn't
                // actually point at the staged file — failing to load it instead of failing
                // loudly. The Cypher statement must be valid UTF-8 regardless, so reject up
                // front instead of mangling.
                let path_str = path.to_str().ok_or_else(|| {
                    Error::Config(format!(
                        "resolved lbug extension path is not valid UTF-8: {}",
                        path.display()
                    ))
                })?;
                let escaped = escape_cypher_string_literal(path_str);
                let _ = setup_conn.query(&format!("LOAD EXTENSION '{escaped}'"))?;
            }
        } else {
            let _ = setup_conn.query("INSTALL vector")?;
            let _ = setup_conn.query("LOAD EXTENSION vector")?;
            let _ = setup_conn.query("INSTALL fts")?;
            let _ = setup_conn.query("LOAD EXTENSION fts")?;
        }
        drop(setup_conn);
        logs.finish();
        Ok(Self {
            inner,
            lookup_key_status: LookupKeyStatus::default(),
            fts_repair_status: FtsRepairStatus::default(),
        })
    }

    /// If `db_path` is absent but `wal_dir` contains `.jsonl` files, creates a fresh DB and
    /// replays the WAL to rebuild it (R-06). Otherwise behaves like `Db::open`.
    ///
    /// Returns the `ReplayStats` from the rebuild alongside the `Db` (FR-001) — `Some` when a
    /// rebuild ran, `None` when it didn't (the DB already existed, or no WAL was present). When
    /// the rebuild's `fidelity_warning` is set, this also emits a `[WAL REBUILD WARNING]` line
    /// (FR-002) so the outcome is observable even if the caller ignores the returned stats —
    /// `open_or_rebuild` is pure `crates/core` library code with no `TelemetrySink`/logging
    /// framework available, so a bracketed-tag `eprintln!` matches this codebase's existing
    /// `[WAL WARN]`/`[WAL PROGRESS]` convention.
    ///
    /// `embedder` (issue #526: mandatory, not `Option` — there is no "recompute disabled" mode)
    /// enables recompute-on-replay (FR-001): every replayed row's recognized embedding vector
    /// param is recomputed from its co-located source text via the given embedder, and never
    /// bound from a value stored in the WAL (FR-002). The resulting model identity is persisted
    /// alongside `applied_seq`/`generation` (FR-007, issue #440). This function has no ambient
    /// tokio runtime — its own test callers run bare-sync — so a dedicated single-threaded
    /// runtime is built internally to drive the embedder.
    pub fn open_or_rebuild(
        db_path: &str,
        wal_dir: &str,
        embedding_dim: usize,
        embedder: crate::embedding_cache::EmbedderContext,
    ) -> Result<(Self, Option<crate::replay::ReplayStats>), Error> {
        let db_exists = Path::new(db_path).exists();
        let wal_dir_path = Path::new(wal_dir);

        let has_wal = wal_dir_path.exists()
            && wal_dir_path
                .read_dir()
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .any(|e| e.path().extension().and_then(|x| x.to_str()) == Some("jsonl"))
                })
                .unwrap_or(false);

        let db = Self::open(db_path)?;

        let stats = if !db_exists && has_wal {
            let conn = db.connect()?;
            conn.init_schema(embedding_dim)?;

            let recompute_embed_fn = build_sync_recompute_fn(&embedder)?;
            let stats = crate::replay::WalReplayer::new(wal_dir).replay_opts(
                &conn,
                crate::replay::ReplayOptions {
                    // #808: fresh DB, so the record holds only this rebuild's own failures.
                    group_id: Some(crate::wal_group::DEFAULT_GROUP_ID.to_string()),
                    ..crate::replay::ReplayOptions::new(recompute_embed_fn, embedding_dim)
                },
            )?;
            if let Some(ref warning) = stats.fidelity_warning {
                eprintln!("[WAL REBUILD WARNING] {warning}");
            }
            // A pre-#470 WAL recording's Entity CREATE never mentions summary_embedding at all,
            // so replaying it verbatim leaves that column NULL — migrate()'s own zero-fill only
            // covers rows already present at migration time, not ones replay creates afterward.
            // Must run before the caller's own build_indices_and_constraints() ever builds
            // entity_summary_embedding_idx over the column (issue #470).
            if let Err(e) =
                crate::schema::zero_fill_null_entity_summary_embeddings(&conn, embedding_dim)
            {
                eprintln!("liminis-context-graph: open_or_rebuild: zero-fill Entity.summary_embedding failed (non-fatal): {e}");
            }
            // Same rationale as above, for Episodic.attributes (issue #528): a pre-#528 WAL
            // recording's Episodic CREATE never mentions attributes, so replaying it verbatim
            // leaves that column NULL.
            if let Err(e) = crate::schema::zero_fill_null_episodic_attributes(&conn) {
                eprintln!("liminis-context-graph: open_or_rebuild: zero-fill Episodic.attributes failed (non-fatal): {e}");
            }
            // WAL replay executes raw recorded Cypher templates, bypassing insert_entity's
            // lookup_key write — backfill any row replay left with a NULL lookup_key before
            // the caller's own build_indices_and_constraints() builds the ART index over the
            // column (issue #221 FR-006). Persists the outcome to SchemaState too, not just the
            // in-process flag — see backfill_entity_lookup_keys_and_record_status's doc comment.
            crate::schema::backfill_entity_lookup_keys_and_record_status(&conn);
            // `ingested_at` (issue #673): legacy WAL lines never mention it, so replay leaves it
            // NULL — fill from the WAL's own creating-line timestamps, else `created_at`.
            crate::schema::backfill_ingested_at_and_record_status(
                &conn,
                &[wal_dir_path.to_path_buf()],
            );
            // Persist the applied-WAL-seq position (issue #353, FR-004) at the precise value
            // the replay just computed — a fresh rebuild is exactly as authoritative as
            // knowledge_rebuild_from_wal's own post-replay write. Non-fatal: a missed write
            // only means the boot-time check falls back to a rescan, not that the rebuild
            // itself is compromised.
            if let Some(seq) = stats.last_committed_seq {
                // `open_or_rebuild` replays exactly one WAL directory into a fresh DB — there is
                // no notion of multiple groups at this call site, so the position it persists is
                // the default group's (issue #378 FR-009: single-group parity). The generation
                // persisted alongside it is whatever is currently on disk for that directory
                // (issue #387) — `None` for a pre-#387 stream, matching FR-009's adopt-on-first-
                // encounter semantics.
                let generation = crate::wal_generation::read_generation(wal_dir_path);
                // issue #440 FR-006/FR-008: only claim the running embedder's identity if
                // no recompute attempt actually failed during this replay — see
                // `ReplayStats::embeddings_recompute_had_no_failures`'s doc comment.
                let embedding_identity = stats
                    .embeddings_recompute_had_no_failures()
                    .then(|| embedder.identity());
                if let Err(e) = conn.set_wal_position(
                    crate::wal_group::DEFAULT_GROUP_ID,
                    seq,
                    generation.as_deref(),
                    embedding_identity.as_ref(),
                ) {
                    eprintln!(
                        "liminis-context-graph: open_or_rebuild: failed to persist applied_seq={seq} (non-fatal): {e}"
                    );
                }
            }
            Some(stats)
        } else {
            // No rebuild ran (DB already existed, or a genuinely fresh DB with no WAL to
            // replay). init_schema is idempotent (CREATE ... IF NOT EXISTS), so it's safe to
            // call unconditionally here — previously this branch left a genuinely fresh DB
            // (no WAL to replay either) with no schema at all.
            let conn = db.connect()?;
            conn.init_schema(embedding_dim)?;
            // Upgrade backfill of `ingested_at` (issue #673); O(1) once marked complete.
            crate::schema::ensure_ingested_at_backfill(&conn, &[wal_dir_path.to_path_buf()]);
            // Carry a pre-378 database's WalPosition {id: 'singleton'} row forward to the
            // default group's own row (issue #378 FR-001/FR-009) before the backfill check below
            // decides whether a position is already known. No-op on a fresh DB (no legacy row)
            // or after the first call (idempotent).
            if let Err(e) =
                conn.migrate_legacy_singleton_wal_position(crate::wal_group::DEFAULT_GROUP_ID)
            {
                eprintln!(
                    "liminis-context-graph: open_or_rebuild: legacy singleton WalPosition migration failed (non-fatal): {e}"
                );
            }
            // Backfill applied_seq for a pre-existing populated DB that predates this feature
            // (FR-007), or set it to 0 for a genuinely fresh DB. Non-fatal: a missed backfill
            // just leaves the boot-time check reporting null (safe — the documented action is
            // a full rebuild).
            if let Err(e) = crate::recovery::backfill_applied_seq_if_absent(
                &conn,
                crate::wal_group::DEFAULT_GROUP_ID,
                wal_dir_path,
            ) {
                eprintln!(
                    "liminis-context-graph: open_or_rebuild: applied_seq backfill failed (non-fatal): {e}"
                );
            }
            None
        };

        Ok((db, stats))
    }

    /// `(count, last_unix_ms)` of backstop FTS rebuilds since this `Db` was opened (issue #649,
    /// ADR-0649), read atomically as a pair; the timestamp is `None` if there has been none.
    pub fn fts_repair_snapshot(&self) -> (u64, Option<u64>) {
        self.fts_repair_status.snapshot()
    }

    /// Opens a fresh connection against the already-set-up database.
    /// Extension setup happens once in `Db::open` because `INSTALL` and
    /// `LOAD EXTENSION` are both write transactions in lbug — running them
    /// per-connection serializes every connect() and races concurrent callers.
    pub fn connect(&self) -> Result<Conn<'_>, Error> {
        let conn = lbug::Connection::new(&self.inner)?;
        Ok(Conn {
            inner: conn,
            executed_mutations: RefCell::new(Vec::new()),
            lookup_key_status: &self.lookup_key_status,
            fts_repair_status: &self.fts_repair_status,
            in_txn: Cell::new(false),
        })
    }
}

/// Builds a synchronous `RecomputeEmbedFn` (issue #440) for `Db::open_or_rebuild`'s bare-sync
/// call site — no ambient tokio runtime is guaranteed here (this function's own test callers run
/// with none), so a dedicated single-threaded runtime is built and owned by the closure itself,
/// per `replay::RecomputeEmbedFn`'s "each caller bridges its own runtime context" design.
fn build_sync_recompute_fn(
    ctx: &crate::embedding_cache::EmbedderContext,
) -> Result<crate::replay::RecomputeEmbedFn, Error> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| Error::Ipc(format!("failed to build embedding-recompute runtime: {e}")))?;
    let embedder = Arc::clone(&ctx.embedder);
    let cache = Arc::clone(&ctx.cache);
    let crate::embedding_cache::EmbeddingIdentity {
        model,
        dim,
        doc_prefix,
    } = ctx.identity();
    // Everything recomputed on replay is stored text: always the Document role (#790).
    Ok(Box::new(move |texts: &[&str]| {
        cache.get_or_compute_batch(
            &model,
            dim,
            crate::embedder::EmbedRole::Document,
            &doc_prefix,
            texts,
            |miss_texts| {
                rt.block_on(embedder.embed_batch(miss_texts, crate::embedder::EmbedRole::Document))
            },
        )
    }))
}

/// Every node table in `schema.rs` that carries a `group_id` column (issue #742). The
/// `--writable-groups` guard enumerates "every group present" from these, so a table added to the
/// schema with a `group_id` must be listed here — `write_policy::tests` derives the expected set
/// from `schema.rs` and fails if this list drifts.
pub const GROUP_SCOPED_NODE_TABLES: &[&str] = &[
    "Entity",
    "Episodic",
    "RelatesToNode_",
    "DocSupersession",
    "DocRevision",
    "Community",
    "Saga",
];

impl<'db> Conn<'db> {
    /// Runs a raw Cypher statement returning no rows; used for DDL (schema/index) and
    /// non-parameterized statements. Records `(sql, Null)` for WAL flushing by callers.
    ///
    /// Value-bearing writes should use [`Conn::exec_params`] instead, which binds typed
    /// parameters (no string interpolation, no escaping) and records the parameterized
    /// form into the WAL.
    pub(crate) fn raw_query(&self, sql: &str) -> Result<(), Error> {
        match self.inner.query(sql) {
            Ok(_) => {}
            Err(e) => {
                let e = Error::from(e);
                if !self.repair_fts_after(&e) {
                    return Err(e);
                }
                let _ = self.inner.query(sql)?;
            }
        }
        self.executed_mutations
            .borrow_mut()
            .push((sql.to_string(), serde_json::Value::Null));
        Ok(())
    }

    /// Like [`Conn::raw_query`] but records nothing into `executed_mutations` and never runs
    /// the FTS backstop. For derived-state maintenance (FTS rebuild, marker writes) that must
    /// not reach the WAL (ADR-0015, ADR-0649).
    pub(crate) fn query_unrecorded(&self, sql: &str) -> Result<(), Error> {
        let _ = self.inner.query(sql)?;
        Ok(())
    }

    /// Like [`Conn::exec_params`] but records nothing and never runs the FTS backstop.
    pub(crate) fn exec_params_unrecorded(
        &self,
        cypher: &str,
        params: serde_json::Value,
    ) -> Result<(), Error> {
        let mut prepared = self.inner.prepare(cypher)?;
        self.execute_prepared(&mut prepared, &params)
    }

    /// Statement-level FTS backstop (issue #649, ADR-0649). If `err` is `FTS index … is
    /// inconsistent` and this connection is not inside an explicit transaction, rebuilds all 3
    /// FTS indexes (unrecorded) and returns `true` so the caller retries its single statement
    /// once. A failed autocommit statement is atomic and the caller already holds the write
    /// lock, so the retry is safe. Inside a transaction (purge, `remove_episodes_by_source`,
    /// WAL replay batches) index DDL is unsafe, so the error propagates unchanged.
    fn repair_fts_after(&self, err: &Error) -> bool {
        if self.in_txn.get() || !crate::error::is_fts_inconsistent_error(err) {
            return false;
        }
        eprintln!(
            "liminis-context-graph: write hit an inconsistent FTS index ({err}); rebuilding all \
             3 FTS indexes and retrying once (time is proportional to corpus size)"
        );
        match crate::schema::rebuild_fts_indexes(self) {
            Ok(()) => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                self.fts_repair_status.record(now);
                true
            }
            Err(e) => {
                eprintln!("liminis-context-graph: FTS backstop rebuild failed: {e}");
                false
            }
        }
    }

    /// `(count, last_unix_ms)` of backstop FTS rebuilds since the owning `Db` was opened.
    pub fn fts_repair_snapshot(&self) -> (u64, Option<u64>) {
        self.fts_repair_status.snapshot()
    }

    /// Number of backstop FTS rebuilds since the owning `Db` was opened (issue #649).
    pub fn fts_repair_count(&self) -> u64 {
        self.fts_repair_snapshot().0
    }

    /// Unix-ms timestamp of the last backstop FTS rebuild, or `None` if there has been none.
    pub fn fts_last_repair_unix_ms(&self) -> Option<u64> {
        self.fts_repair_snapshot().1
    }

    /// Executes a parameterized Cypher statement via lbug prepared-statement binding,
    /// then records `(template, params)` for WAL flushing.
    ///
    /// This is the bound-parameter write path: values are bound as typed lbug `Value`s
    /// (never interpolated into the query text), so no escaping is required and lbug
    /// coerces each bound value to its destination column type (e.g. an RFC-3339 string
    /// into a `TIMESTAMP` column, a numeric list into a `FLOAT[N]` column).
    ///
    /// `cypher` must use `$name` placeholders matching keys in the `params` JSON object.
    pub(crate) fn exec_params(&self, cypher: &str, params: serde_json::Value) -> Result<(), Error> {
        let mut prepared = self.inner.prepare(cypher)?;
        if let Err(e) = self.execute_prepared(&mut prepared, &params) {
            if !self.repair_fts_after(&e) {
                return Err(e);
            }
            // The rebuild invalidates the plan; re-prepare for the single retry.
            let mut prepared = self.inner.prepare(cypher)?;
            self.execute_prepared(&mut prepared, &params)?;
        }
        self.executed_mutations
            .borrow_mut()
            .push((cypher.to_string(), params));
        Ok(())
    }

    /// Prepares a parameterized Cypher statement for repeated execution. Used by the WAL
    /// replay path to prepare a template once and execute many rows against it (the
    /// throughput win over re-planning per row), via [`Conn::execute_prepared`].
    pub(crate) fn prepare(&self, cypher: &str) -> Result<lbug::PreparedStatement, Error> {
        Ok(self.inner.prepare(cypher)?)
    }

    /// Issues a transaction-control statement (`BEGIN TRANSACTION` / `COMMIT` / `ROLLBACK`) via
    /// `Connection::query`, without recording anything into `executed_mutations`.
    ///
    /// Deliberately distinct from [`Conn::raw_query`]: `raw_query` records every call into
    /// `executed_mutations`, a buffer meant for live-write WAL logging that nothing drains for a
    /// replay connection — using it here would accumulate one entry per transaction for the life
    /// of a multi-hour replay, an unbounded-memory regression this issue exists to avoid (User
    /// Story 4), not to introduce in a different place. Used only by WAL replay's `flush_batch`.
    pub(crate) fn exec_transaction_control(&self, sql: &str) -> Result<(), Error> {
        let upper = sql.trim_start().to_ascii_uppercase();
        let is_begin = upper.starts_with("BEGIN");
        let is_end = upper.starts_with("COMMIT") || upper.starts_with("ROLLBACK");
        let result = self.inner.query(sql);
        // BEGIN only opens a transaction if it succeeded; COMMIT/ROLLBACK close it even on
        // error (the engine auto-rolls-back a failed transaction).
        if is_begin && result.is_ok() {
            self.in_txn.set(true);
        } else if is_end {
            self.in_txn.set(false);
        }
        let _ = result?;
        Ok(())
    }

    /// Binds `params` and executes an already-prepared statement. Does **not** record to the
    /// WAL — used by WAL replay (which is rebuilding *from* the WAL and must not re-log) and
    /// internally by [`Conn::exec_params`] (which records separately on success).
    pub(crate) fn execute_prepared(
        &self,
        prepared: &mut lbug::PreparedStatement,
        params: &serde_json::Value,
    ) -> Result<(), Error> {
        // Keep the keys alive in `keys` so we can hand lbug `&str` borrows alongside the
        // owned Values it consumes.
        let (keys, vals): (Vec<String>, Vec<Value>) =
            json_params_to_values(params).into_iter().unzip();
        let bound: Vec<(&str, Value)> = keys.iter().map(|k| k.as_str()).zip(vals).collect();
        self.inner.execute(prepared, bound)?;
        Ok(())
    }

    /// Like [`Conn::execute_prepared`], but returns the row count reported by the query instead
    /// of discarding it. Used only by WAL replay's `MATCH`-prefixed no-op detection (FR-005):
    /// the caller prepares the template with a `RETURN count(*)` probe appended (see
    /// `replay::with_match_count_probe`) so a `MATCH ... SET`/`DETACH DELETE` that matched zero
    /// rows is distinguishable from one that matched and applied. Not used by the live-write
    /// path (`exec_params`), which is unaffected by this addition.
    ///
    /// Falls back to `1` (i.e. "treat as matched") when the result's first row/column isn't a
    /// countable numeric type — this fails toward not inflating the no-op counter rather than
    /// toward silently losing writes, in case a future lbug version changes `count(*)`'s result
    /// shape.
    pub(crate) fn execute_prepared_returning_count(
        &self,
        prepared: &mut lbug::PreparedStatement,
        params: &serde_json::Value,
    ) -> Result<i64, Error> {
        let (keys, vals): (Vec<String>, Vec<Value>) =
            json_params_to_values(params).into_iter().unzip();
        let bound: Vec<(&str, Value)> = keys.iter().map(|k| k.as_str()).zip(vals).collect();
        let result = self.inner.execute(prepared, bound)?;
        let rows: Vec<Vec<Value>> = collect_rows(result)?;
        Ok(rows
            .first()
            .and_then(|row| row.first())
            .map(value_as_match_count)
            .unwrap_or(1))
    }

    /// Runs a parameterized read query via prepared-statement binding and materializes the
    /// result rows. Used by read paths so query values are bound (no string interpolation /
    /// escaping). Does not record to the WAL (reads are not mutations).
    ///
    /// Rows are collected into a `Vec` before returning so the result does not borrow the
    /// transient `PreparedStatement`.
    pub(crate) fn query_params(
        &self,
        cypher: &str,
        params: serde_json::Value,
    ) -> Result<Vec<Vec<Value>>, Error> {
        QUERY_COUNT.with(|c| c.set(c.get() + 1));
        let mut prepared = self.inner.prepare(cypher)?;
        let (keys, vals): (Vec<String>, Vec<Value>) =
            json_params_to_values(&params).into_iter().unzip();
        let bound: Vec<(&str, Value)> = keys.iter().map(|k| k.as_str()).zip(vals).collect();
        let result = self.inner.execute(&mut prepared, bound)?;
        collect_rows(result)
    }

    /// Public pass-through for raw Cypher statements with no result rows.
    pub fn run_cypher(&self, sql: &str) -> Result<(), Error> {
        self.raw_query(sql)
    }

    /// Runs a raw Cypher SELECT and returns all rows as lbug Values.
    pub fn query_cypher_raw(
        &self,
        sql: &str,
    ) -> Result<impl Iterator<Item = Vec<lbug::Value>> + '_, Error> {
        let result = self.inner.query(sql)?;
        // Materialized eagerly so callers keep a plain `Vec<Value>` item (issue #930).
        Ok(collect_rows(result)?.into_iter())
    }

    /// Runs a raw Cypher SELECT and returns rows as string columns (T012 pass-through).
    /// Records `(sql, Null)` on success so `handle_query_cypher` can WAL-log mutation
    /// queries issued via this escape hatch.
    pub fn cypher_query(&self, sql: &str) -> Result<Vec<Vec<String>>, Error> {
        // Same statement-level FTS backstop as `raw_query` (issue #649, ADR-0649): this is the
        // escape hatch for arbitrary mutations, so a delete/update here must self-heal too.
        let result = match self.inner.query(sql) {
            Ok(r) => r,
            Err(e) => {
                let e = Error::from(e);
                if !self.repair_fts_after(&e) {
                    return Err(e);
                }
                self.inner.query(sql)?
            }
        };
        let mut rows = Vec::new();
        for row in collect_rows(result)? {
            rows.push(row.iter().map(value_as_string).collect());
        }
        self.executed_mutations
            .borrow_mut()
            .push((sql.to_string(), serde_json::Value::Null));
        Ok(rows)
    }

    /// Drains and returns all `(cypher_template, params)` mutations recorded since the
    /// last drain (or since the connection was opened). Pass the result to
    /// `wal_exec::wal_flush_chunk` or `wal_exec::wal_flush_ungrouped` to append them to
    /// the application WAL. Non-mutations are silently filtered inside
    /// `WalWriter::log_mutation`.
    pub fn drain_mutations(&self) -> Vec<(String, serde_json::Value)> {
        std::mem::take(&mut *self.executed_mutations.borrow_mut())
    }

    /// Drains mutations recorded since the last drain and merges them into `grouped`'s
    /// `group_id` bucket (issue #385: per-group mutation attribution for `group_purge` and
    /// `cross_group::rebind_pointers_impl`, the two handlers that are multi-group by design).
    /// A no-op if nothing was recorded — an empty bucket is never created, matching
    /// `wal_exec::wal_flush_ungrouped`'s own "empty mutations ⇒ no WAL directory" behavior.
    pub fn drain_mutations_into(&self, grouped: &mut GroupedMutations, group_id: &str) {
        let drained = self.drain_mutations();
        if !drained.is_empty() {
            grouped
                .entry(group_id.to_string())
                .or_default()
                .extend(drained);
        }
    }

    /// Creates the Entity and Episodic node tables. Call once after connecting.
    pub fn init_schema(&self, embedding_dim: usize) -> Result<(), Error> {
        crate::schema::init(self, embedding_dim)?;
        crate::schema::migrate(self, embedding_dim);
        Ok(())
    }

    /// Creates HNSW vector indexes, FTS indexes, the `Entity.lookup_key` secondary ART
    /// index (issue #221) and the `Episodic.name` / `Episodic.doc_id` ART indexes
    /// (issue #291); idempotent.
    pub fn build_indices_and_constraints(&self) -> Result<(), Error> {
        self.create_vector_indexes()?;
        crate::schema::create_fts_indexes(self)?;
        self.create_entity_lookup_key_index()?;
        self.create_episodic_lookup_indexes()
    }

    // ── Entity/Episodic insert ─────────────────────────────────────────────────

    pub fn insert_entity(&self, row: &EntityRow) -> Result<(), Error> {
        // Kind identity (issue #615): an empty kind (a hand-built row) means the default kind.
        let kind =
            crate::types::normalize_kind(Some(row.kind.as_str()).filter(|k| !k.trim().is_empty()))?;
        // Enforce Entity-first label-order invariant (AD-8), and `kind ∈ labels` (FR-001).
        let labels = labels_with_kind(&row.labels, &kind);
        // `summary_embedding` is a fixed-size `FLOAT[N]` column, same as `name_embedding` above
        // — a zero-length list fails to bind ("Unsupported casting LIST with incorrect list
        // entry to ARRAY"). Callers that don't compute a real summary embedding (an empty
        // `EntityRow::default()`-derived value, which every pre-#470 call site produces) get a
        // same-dimension zero vector here, sized off `name_embedding` since that field is always
        // populated with a real, correctly-sized vector by every caller.
        let summary_embedding = if row.summary_embedding.is_empty() {
            vec![0.0f32; row.name_embedding.len()]
        } else {
            row.summary_embedding.clone()
        };
        let lookup_key = compute_lookup_key(&row.group_id, &kind, &row.name);
        let ingested_at = ingested_at_or_now(&row.ingested_at);
        let mut params = serde_json::json!({
            "uuid": row.uuid,
            "name": row.name,
            "group_id": row.group_id,
            "labels": labels,
            "created_at": row.created_at,
            "name_embedding": row.name_embedding,
            "summary": row.summary,
            "attributes": row.attributes,
            "summary_embedding": summary_embedding,
            "kind": kind,
            "lookup_key": lookup_key,
            "ingested_at": ingested_at,
        });
        // Aliases (issue #959, ADR-0959) take their own template, so an entity without aliases
        // logs the exact statement it always did: an aliasless WAL stays byte-identical and an
        // older binary can still rebuild from it.
        let aliases = crate::aliases::union_aliases(&[], &row.aliases, &row.name);
        if aliases.is_empty() {
            self.exec_params(
                "CREATE (:Entity {uuid: $uuid, name: $name, group_id: $group_id, \
                 labels: $labels, created_at: $created_at, name_embedding: $name_embedding, \
                 summary: $summary, attributes: $attributes, \
                 summary_embedding: $summary_embedding, kind: $kind, lookup_key: $lookup_key, \
                 ingested_at: $ingested_at})",
                params,
            )?;
        } else {
            params["aliases"] = serde_json::json!(aliases);
            self.exec_params(
                "CREATE (:Entity {uuid: $uuid, name: $name, group_id: $group_id, \
                 labels: $labels, created_at: $created_at, name_embedding: $name_embedding, \
                 summary: $summary, attributes: $attributes, \
                 summary_embedding: $summary_embedding, kind: $kind, lookup_key: $lookup_key, \
                 ingested_at: $ingested_at, aliases: $aliases})",
                params,
            )?;
        }
        self.register_kind(&kind);
        Ok(())
    }

    pub fn insert_episodic(&self, row: &EpisodicRow) -> Result<(), Error> {
        // Document-mode rows (issue #785) take their own template, so the chunk-mode statement —
        // and with it every chunk-mode WAL line — is byte-identical to before (FR-019). Source
        // identity (issue #853, ADR-0853) deliberately extends both templates with
        // `source_file`/`chunk_id`, appended last, so a rebuild restores them (FR-009).
        if row.revision_id.is_some() {
            return self.insert_document_episodic(row);
        }
        self.exec_params(
            "CREATE (:Episodic {uuid: $uuid, name: $name, group_id: $group_id, \
             created_at: $created_at, source: $source, source_description: $source_description, \
             content: $content, content_embedding: $content_embedding, valid_at: $valid_at, \
             entity_edges: $entity_edges, attributes: $attributes, ingested_at: $ingested_at, \
             superseded_at: $superseded_at, superseded_by: $superseded_by, \
             superseded_by_kind: $superseded_by_kind, \
             supersession_reason: $supersession_reason, doc_id: $doc_id, origin: $origin, \
             write_path: $write_path, source_file: $source_file, chunk_id: $chunk_id})",
            serde_json::json!({
                "uuid": row.uuid,
                "name": row.name,
                "group_id": row.group_id,
                "created_at": row.created_at,
                "source": row.source,
                "source_description": row.source_description,
                "content": row.content,
                "content_embedding": row.content_embedding,
                "valid_at": row.valid_at,
                "entity_edges": row.entity_edges,
                "attributes": row.attributes,
                "ingested_at": ingested_at_or_now(&row.ingested_at),
                "superseded_at": row.superseded_at,
                "superseded_by": row.superseded_by,
                "superseded_by_kind": row.superseded_by_kind,
                "supersession_reason": row.supersession_reason,
                "doc_id": row.doc_id,
                "origin": row.origin,
                "write_path": row.write_path,
                "source_file": row.source_file,
                "chunk_id": row.chunk_id,
            }),
        )
    }

    /// [`Self::insert_episodic`] for a document-mode episode (issue #785): the same columns plus
    /// the revision stamp and span. `revision_committed_at` is normally NULL here — the episode is
    /// written pending and stamped by the revision's commit step.
    fn insert_document_episodic(&self, row: &EpisodicRow) -> Result<(), Error> {
        self.exec_params(
            "CREATE (:Episodic {uuid: $uuid, name: $name, group_id: $group_id, \
             created_at: $created_at, source: $source, source_description: $source_description, \
             content: $content, content_embedding: $content_embedding, valid_at: $valid_at, \
             entity_edges: $entity_edges, attributes: $attributes, ingested_at: $ingested_at, \
             superseded_at: $superseded_at, superseded_by: $superseded_by, \
             superseded_by_kind: $superseded_by_kind, \
             supersession_reason: $supersession_reason, doc_id: $doc_id, origin: $origin, \
             write_path: $write_path, revision_id: $revision_id, \
             revision_committed_at: $revision_committed_at, byte_start: $byte_start, \
             byte_end: $byte_end, heading_path: $heading_path, chunk_hash: $chunk_hash, \
             source_file: $source_file, chunk_id: $chunk_id, \
             extraction_fingerprint: $extraction_fingerprint})",
            serde_json::json!({
                "uuid": row.uuid,
                "name": row.name,
                "group_id": row.group_id,
                "created_at": row.created_at,
                "source": row.source,
                "source_description": row.source_description,
                "content": row.content,
                "content_embedding": row.content_embedding,
                "valid_at": row.valid_at,
                "entity_edges": row.entity_edges,
                "attributes": row.attributes,
                "ingested_at": ingested_at_or_now(&row.ingested_at),
                "superseded_at": row.superseded_at,
                "superseded_by": row.superseded_by,
                "superseded_by_kind": row.superseded_by_kind,
                "supersession_reason": row.supersession_reason,
                "doc_id": row.doc_id,
                "origin": row.origin,
                "write_path": row.write_path,
                "revision_id": row.revision_id,
                "revision_committed_at": row.revision_committed_at,
                "byte_start": row.byte_start,
                "byte_end": row.byte_end,
                "heading_path": row.heading_path.clone().unwrap_or_default(),
                "chunk_hash": row.chunk_hash,
                "source_file": row.source_file,
                "chunk_id": row.chunk_id,
                "extraction_fingerprint": row.extraction_fingerprint,
            }),
        )
    }

    // ── Edge insert ───────────────────────────────────────────────────────────

    /// Inserts a RELATES_TO rel edge and the corresponding RelatesToNode_ shadow node.
    pub fn insert_relates_to_edge(&self, edge: &RelatesToEdge) -> Result<(), Error> {
        // Shadow node for vector search. Nullable fields (valid_at/invalid_at/relation_type)
        // bind as JSON null when absent; lbug accepts null into the nullable columns.
        self.exec_params(
            "CREATE (:RelatesToNode_ {uuid: $uuid, name: $name, group_id: $group_id, \
             created_at: $created_at, fact: $fact, fact_embedding: $fact_embedding, \
             valid_at: $valid_at, invalid_at: $invalid_at, attributes: $attributes, \
             relation_type: $relation_type, ingested_at: $ingested_at, \
             episodes: $episodes, warrant: $warrant, valid_at_source: $valid_at_source})",
            serde_json::json!({
                "uuid": edge.uuid,
                "name": edge.name,
                "group_id": edge.group_id,
                "created_at": edge.created_at,
                "fact": edge.fact,
                "fact_embedding": edge.fact_embedding,
                "valid_at": edge.valid_at,
                "invalid_at": edge.invalid_at,
                "attributes": edge.attributes,
                "relation_type": edge.relation_type,
                "ingested_at": ingested_at_or_now(&edge.ingested_at),
                "episodes": edge.episodes,
                "warrant": edge.warrant,
                "valid_at_source": edge.valid_at_source,
            }),
        )?;

        // Direct Entity→Entity rel. All deployments use the canonical TIMESTAMP schema;
        // the former "non-fatal" catch for Python-schema DBs is removed.
        self.exec_params(
            "MATCH (src:Entity {uuid: $src}), (dst:Entity {uuid: $dst}) \
             CREATE (src)-[:RELATES_TO {uuid: $uuid, name: $name, group_id: $group_id, \
             fact: $fact, valid_at: $valid_at, invalid_at: $invalid_at, \
             attributes: $attributes}]->(dst)",
            serde_json::json!({
                "src": edge.source_node_uuid,
                "dst": edge.target_node_uuid,
                "uuid": edge.uuid,
                "name": edge.name,
                "group_id": edge.group_id,
                "fact": edge.fact,
                "valid_at": edge.valid_at,
                "invalid_at": edge.invalid_at,
                "attributes": edge.attributes,
            }),
        )?;

        // Create both two-hop links in a single statement so either both exist or neither does.
        // Reads use Entity→RelatesToNode_→Entity; the hops carry no meaningful properties —
        // all edge data lives on the RelatesToNode_ shadow node.
        self.exec_params(
            "MATCH (src:Entity {uuid: $src}), \
                   (rn:RelatesToNode_ {uuid: $rn}), \
                   (dst:Entity {uuid: $dst}) \
             CREATE (src)-[:RELATES_TO]->(rn), (rn)-[:RELATES_TO]->(dst)",
            serde_json::json!({
                "src": edge.source_node_uuid,
                "rn": edge.uuid,
                "dst": edge.target_node_uuid,
            }),
        )
    }

    /// Inserts a cross-group `RelatesToEdge` (issue #369) whose foreign endpoint(s) may be
    /// currently unresolved — `source_node_uuid`/`target_node_uuid` is the empty string
    /// sentinel for `Unbound`/`Ambiguous` (see `cross_group::resolve_endpoint`), never a valid
    /// entity UUID.
    ///
    /// Unlike `insert_relates_to_edge`'s single all-or-nothing three-statement shape (a `MATCH`
    /// that fails to bind silently creates zero rows), each hop here is created independently
    /// and only when that side's UUID is non-empty — so a foreign endpoint that doesn't
    /// currently resolve leaves only that hop absent (FR-004) rather than blocking the whole
    /// insert. `MERGE` (not `CREATE`) makes every statement safe to re-run, which is what makes
    /// `cross_group::rebind_pointers` idempotent (FR-009). `insert_relates_to_edge` itself is
    /// left byte-for-byte unchanged — this is a separate function specifically so the hot
    /// intra-group insert path pays zero cost for this feature (SC-004).
    pub fn insert_cross_group_edge(&self, edge: &RelatesToEdge) -> Result<(), Error> {
        self.exec_params(
            "CREATE (:RelatesToNode_ {uuid: $uuid, name: $name, group_id: $group_id, \
             created_at: $created_at, fact: $fact, fact_embedding: $fact_embedding, \
             valid_at: $valid_at, invalid_at: $invalid_at, attributes: $attributes, \
             relation_type: $relation_type, ingested_at: $ingested_at, \
             episodes: $episodes, warrant: $warrant, valid_at_source: $valid_at_source})",
            serde_json::json!({
                "uuid": edge.uuid,
                "name": edge.name,
                "group_id": edge.group_id,
                "created_at": edge.created_at,
                "fact": edge.fact,
                "fact_embedding": edge.fact_embedding,
                "valid_at": edge.valid_at,
                "invalid_at": edge.invalid_at,
                "attributes": edge.attributes,
                "relation_type": edge.relation_type,
                "ingested_at": ingested_at_or_now(&edge.ingested_at),
                "episodes": edge.episodes,
                "warrant": edge.warrant,
                "valid_at_source": edge.valid_at_source,
            }),
        )?;

        if !edge.source_node_uuid.is_empty() && !edge.target_node_uuid.is_empty() {
            self.create_relates_to_direct(edge)?;
        }

        if !edge.source_node_uuid.is_empty() {
            self.create_relates_to_hop(&edge.uuid, EndpointSide::Src, &edge.source_node_uuid)?;
        }
        if !edge.target_node_uuid.is_empty() {
            self.create_relates_to_hop(&edge.uuid, EndpointSide::Dst, &edge.target_node_uuid)?;
        }
        Ok(())
    }

    /// Creates (via `MERGE` on the rel's `uuid` property) the direct `Entity→Entity` compat rel
    /// — matching `insert_relates_to_edge`'s second statement — only meaningful once both
    /// endpoints resolve. Shared by `insert_cross_group_edge` (initial creation, when both sides
    /// already resolve) and `cross_group::rebind_pointers` (when a pointer transitions into
    /// `Bound` and its counterpart side is already resolved too). Callers whose src/dst may have
    /// changed since a prior direct rel was created should call [`Self::delete_relates_to_direct`]
    /// first — `MERGE` matches on `(src, uuid, dst)` together, so a stale rel pointing at a
    /// *different* dst/src is not found and would be left behind rather than replaced.
    pub fn create_relates_to_direct(&self, edge: &RelatesToEdge) -> Result<(), Error> {
        self.exec_params(
            "MATCH (src:Entity {uuid: $src}), (dst:Entity {uuid: $dst}) \
             MERGE (src)-[:RELATES_TO {uuid: $uuid, name: $name, group_id: $group_id, \
             fact: $fact, valid_at: $valid_at, invalid_at: $invalid_at, \
             attributes: $attributes}]->(dst)",
            serde_json::json!({
                "src": edge.source_node_uuid,
                "dst": edge.target_node_uuid,
                "uuid": edge.uuid,
                "name": edge.name,
                "group_id": edge.group_id,
                "fact": edge.fact,
                "valid_at": edge.valid_at,
                "invalid_at": edge.invalid_at,
                "attributes": edge.attributes,
            }),
        )
    }

    /// Removes the direct `Entity→Entity` compat rel for the given edge uuid, if present. The
    /// rel is always created `src→dst` (never the reverse), so this matches that one direction
    /// only — consistent with [`Self::create_relates_to_direct`]. Used by
    /// `cross_group::rebind_pointers` before re-syncing the compat rel (a stale rel may point at
    /// a since-changed src/dst) and when a previously-`Bound` pointer loses resolution (the
    /// compat rel, like the two-hop model, should not survive that).
    pub fn delete_relates_to_direct(&self, rn_uuid: &str) -> Result<(), Error> {
        self.exec_params(
            "MATCH (src:Entity)-[r:RELATES_TO {uuid: $uuid}]->(dst:Entity) DELETE r",
            serde_json::json!({ "uuid": rn_uuid }),
        )
    }

    /// Creates (idempotently, via `MERGE`) one `RelatesToNode_ -[:RELATES_TO]- Entity` hop in
    /// the given direction. Shared by `insert_cross_group_edge` (initial creation) and
    /// `cross_group::rebind_pointers` (re-creating a hop after a pointer resolves).
    pub fn create_relates_to_hop(
        &self,
        rn_uuid: &str,
        side: EndpointSide,
        entity_uuid: &str,
    ) -> Result<(), Error> {
        match side {
            EndpointSide::Src => self.exec_params(
                "MATCH (src:Entity {uuid: $src}), (rn:RelatesToNode_ {uuid: $rn}) \
                 MERGE (src)-[:RELATES_TO]->(rn)",
                serde_json::json!({ "src": entity_uuid, "rn": rn_uuid }),
            ),
            EndpointSide::Dst => self.exec_params(
                "MATCH (rn:RelatesToNode_ {uuid: $rn}), (dst:Entity {uuid: $dst}) \
                 MERGE (rn)-[:RELATES_TO]->(dst)",
                serde_json::json!({ "rn": rn_uuid, "dst": entity_uuid }),
            ),
        }
    }

    /// Removes an existing `RelatesToNode_ -[:RELATES_TO]- Entity` hop in the given direction,
    /// if present. Used by `cross_group::rebind_pointers` to drop a stale hop before creating
    /// the (possibly different) resolved one — e.g. a source rename or re-extraction under a
    /// new UUID generation leaves the old hop pointing at a UUID that no longer names the same
    /// entity, or at a UUID that no longer exists at all.
    pub fn delete_relates_to_hop(&self, rn_uuid: &str, side: EndpointSide) -> Result<(), Error> {
        match side {
            EndpointSide::Src => self.exec_params(
                "MATCH (src:Entity)-[r:RELATES_TO]->(rn:RelatesToNode_ {uuid: $rn}) DELETE r",
                serde_json::json!({ "rn": rn_uuid }),
            ),
            EndpointSide::Dst => self.exec_params(
                "MATCH (rn:RelatesToNode_ {uuid: $rn})-[r:RELATES_TO]->(dst:Entity) DELETE r",
                serde_json::json!({ "rn": rn_uuid }),
            ),
        }
    }

    /// Overwrites `RelatesToNode_.attributes` for the given edge. Used by
    /// `cross_group::rebind_pointers` to persist a re-resolved pointer's new
    /// `resolved_uuid`/`bound_at_seq`/`binding_state` back into the JSON column.
    pub fn update_relates_to_attributes(&self, uuid: &str, attributes: &str) -> Result<(), Error> {
        self.exec_params(
            "MATCH (rn:RelatesToNode_ {uuid: $uuid}) SET rn.attributes = $attributes",
            serde_json::json!({ "uuid": uuid, "attributes": attributes }),
        )
    }

    /// Updates an existing `RelatesToNode_` shadow node's `fact`, `valid_at`, `relation_type`,
    /// and `attributes` in a single `SET` statement, then best-effort syncs the same
    /// `fact`/`valid_at`/`attributes` onto the direct `Entity→Entity` compat rel — reusing
    /// `invalidate_edge`'s non-fatal `SET`-on-rel pattern, since lbug may not support
    /// `SET` on rel properties and a failure here must not fail the whole update. Used by
    /// `knowledge_assert_relationship`'s update-in-place path (issue #379 FR-017): no existing
    /// setter covers `fact`/`valid_at`/`relation_type` in one shot.
    /// `relation_type`/`valid_at` bind as JSON null when `None`, matching `insert_relates_to_edge`.
    ///
    /// Deliberately does **not** touch `fact_embedding`, for the same reason
    /// [`Self::update_entity_core`] doesn't touch `name_embedding`: lbug's HNSW vector index
    /// (built over `RelatesToNode_.fact_embedding`) rejects a plain `SET` on an indexed column —
    /// "Try delete and then insert." Since only the create path (`insert_relates_to_edge`,
    /// before any index exists over the row) ever persists a fact embedding, the caller no
    /// longer computes one at all before calling this update path (issue #444) — the
    /// embedder-unavailable `embedding_warning` fallback is therefore unreachable here.
    pub fn update_relates_to_core(
        &self,
        uuid: &str,
        fact: &str,
        valid_at: Option<&str>,
        relation_type: Option<&str>,
        attributes: &str,
    ) -> Result<(), Error> {
        self.exec_params(
            "MATCH (rn:RelatesToNode_ {uuid: $uuid}) SET rn.fact = $fact, \
             rn.valid_at = $valid_at, rn.relation_type = $relation_type, \
             rn.attributes = $attributes",
            serde_json::json!({
                "uuid": uuid,
                "fact": fact,
                "valid_at": valid_at,
                "relation_type": relation_type,
                "attributes": attributes,
            }),
        )?;
        if let Err(e) = self.exec_params(
            "MATCH (src:Entity)-[r:RELATES_TO {uuid: $uuid}]->(dst:Entity) \
             SET r.fact = $fact, r.valid_at = $valid_at, r.attributes = $attributes",
            serde_json::json!({
                "uuid": uuid,
                "fact": fact,
                "valid_at": valid_at,
                "attributes": attributes,
            }),
        ) {
            eprintln!(
                "liminis-context-graph: SET fact/valid_at/attributes on RELATES_TO rel unsupported or failed (non-fatal): {e}"
            );
        }
        Ok(())
    }

    /// Lists `(uuid, name, group_id, attributes)` for every non-invalidated `RelatesToNode_`
    /// row carrying at least one cross-group pointer, regardless of which source group it
    /// points into — `cross_group::rebind_pointers` filters this candidate set down to
    /// pointers matching its target source group. A `CONTAINS` pre-filter narrows the scan to
    /// nodes carrying the `cross_group_pointers` key at all; full-table, but acceptable since
    /// this is admin-triggered, not on the hot read/write path (mirrors
    /// `count_cross_group_pointers`).
    pub fn list_cross_group_pointer_candidates(
        &self,
    ) -> Result<Vec<(String, String, String, String)>, Error> {
        let rows = self.query_params(
            "MATCH (rn:RelatesToNode_) \
             WHERE rn.attributes CONTAINS '\"cross_group_pointers\"' AND rn.invalid_at IS NULL \
             RETURN rn.uuid, rn.name, rn.group_id, rn.attributes",
            serde_json::json!({}),
        )?;
        Ok(rows
            .into_iter()
            .map(|row| {
                (
                    value_as_string(&row[0]),
                    value_as_string(&row[1]),
                    value_as_string(&row[2]),
                    value_as_string(&row[3]),
                )
            })
            .collect())
    }

    pub fn insert_mentions_edge(&self, e: &MentionsEdge) -> Result<(), Error> {
        self.exec_params(
            "MATCH (ep:Episodic {uuid: $ep}), (en:Entity {uuid: $en}) \
             CREATE (ep)-[:MENTIONS {group_id: $group_id}]->(en)",
            serde_json::json!({
                "ep": e.episodic_uuid,
                "en": e.entity_uuid,
                "group_id": e.group_id,
            }),
        )
    }

    // ── HNSW / FTS indexes ────────────────────────────────────────────────────

    /// Creates HNSW vector indexes on Entity, Episodic, and RelatesToNode_. Idempotent — an
    /// "already exists" error (e.g. a repeat call, or one following `init_schema`) is swallowed;
    /// any other error (missing table, malformed column, ...) propagates so callers can observe a
    /// genuine index-build failure instead of silently treating it as success.
    pub fn create_vector_indexes(&self) -> Result<(), Error> {
        self.create_entity_name_embedding_index()?;
        self.create_episodic_content_embedding_index()?;
        self.create_edge_fact_embedding_index()?;
        self.create_entity_summary_embedding_index()
    }

    /// Drops the 4 HNSW vector indexes. Idempotent — errors (including "no such index") are
    /// suppressed so this is safe to call even when the indexes are already absent. Used by
    /// `handle_rebuild_from_wal` to ensure a from-scratch rebuild doesn't leave a stale
    /// pre-rebuild HNSW index in place after `CREATE_VECTOR_INDEX` stops treating every error
    /// as "already exists, move on."
    pub fn drop_vector_indexes(&self) {
        self.drop_entity_name_embedding_index();
        self.drop_episodic_content_embedding_index();
        self.drop_edge_fact_embedding_index();
        self.drop_entity_summary_embedding_index();
    }

    /// Runs one idempotent `CREATE_VECTOR_INDEX`, swallowing "already exists".
    fn create_vector_index(&self, sql: &str) -> Result<(), Error> {
        if let Err(e) = self.raw_query(sql) {
            if !crate::error::is_already_exists_error(&e) {
                return Err(e);
            }
        }
        Ok(())
    }

    /// Creates just the `Entity.name_embedding` HNSW index. Idempotent. Broken out so
    /// `knowledge_reembed_missing` can drop/rebuild only the indexes of the kinds it writes
    /// (issue #809).
    pub fn create_entity_name_embedding_index(&self) -> Result<(), Error> {
        self.create_vector_index(
            "CALL CREATE_VECTOR_INDEX('Entity', 'entity_name_embedding_idx', \
             'name_embedding', metric := 'cosine')",
        )
    }

    /// Drops just the `Entity.name_embedding` HNSW index. Idempotent — errors are suppressed.
    pub fn drop_entity_name_embedding_index(&self) {
        let _ = self.raw_query("CALL DROP_VECTOR_INDEX('Entity', 'entity_name_embedding_idx')");
    }

    /// Creates just the `Episodic.content_embedding` HNSW index. Idempotent.
    pub fn create_episodic_content_embedding_index(&self) -> Result<(), Error> {
        self.create_vector_index(
            "CALL CREATE_VECTOR_INDEX('Episodic', 'episodic_content_embedding_idx', \
             'content_embedding', metric := 'cosine')",
        )
    }

    /// Drops just the `Episodic.content_embedding` HNSW index. Idempotent — errors suppressed.
    pub fn drop_episodic_content_embedding_index(&self) {
        let _ =
            self.raw_query("CALL DROP_VECTOR_INDEX('Episodic', 'episodic_content_embedding_idx')");
    }

    /// Creates just the `RelatesToNode_.fact_embedding` HNSW index. Idempotent.
    pub fn create_edge_fact_embedding_index(&self) -> Result<(), Error> {
        self.create_vector_index(
            "CALL CREATE_VECTOR_INDEX('RelatesToNode_', 'edge_fact_embedding_idx', \
             'fact_embedding', metric := 'cosine')",
        )
    }

    /// Drops just the `RelatesToNode_.fact_embedding` HNSW index. Idempotent — errors suppressed.
    pub fn drop_edge_fact_embedding_index(&self) {
        let _ =
            self.raw_query("CALL DROP_VECTOR_INDEX('RelatesToNode_', 'edge_fact_embedding_idx')");
    }

    /// Creates just the `Entity.summary_embedding` HNSW index. Idempotent, following the same
    /// "already exists" suppression as `create_vector_indexes`. Broken out as its own function
    /// (rather than folded only into the aggregate) so `knowledge_backfill_summary_embeddings`
    /// can drop/rebuild this single index around its write phase without touching the other 3
    /// (issue #470).
    pub fn create_entity_summary_embedding_index(&self) -> Result<(), Error> {
        self.create_vector_index(
            "CALL CREATE_VECTOR_INDEX('Entity', 'entity_summary_embedding_idx', \
             'summary_embedding', metric := 'cosine')",
        )
    }

    /// Drops just the `Entity.summary_embedding` HNSW index. Idempotent — errors are suppressed.
    /// See `create_entity_summary_embedding_index` for why this is independently callable.
    pub fn drop_entity_summary_embedding_index(&self) {
        let _ = self.raw_query("CALL DROP_VECTOR_INDEX('Entity', 'entity_summary_embedding_idx')");
    }

    /// Creates the secondary ART index on `Entity.lookup_key` (issue #221 FR-002), the
    /// database-native replacement for ADR-0038's in-process `NameIndex`. An explicit `ART`
    /// index type is required — `CREATE INDEX` with no type is only valid for a table's
    /// primary key. Idempotent, following the same "already exists" suppression as
    /// `create_vector_indexes`; a genuine failure (e.g. missing column) propagates.
    pub fn create_entity_lookup_key_index(&self) -> Result<(), Error> {
        if let Err(e) = self
            .raw_query("CREATE ART INDEX entity_lookup_key_idx FOR (e:Entity) ON (e.lookup_key)")
        {
            // A repeat CREATE ART INDEX reports "entity_lookup_key_idx already exists in
            // catalog" — a different wording than CREATE_VECTOR_INDEX/CREATE_FTS_INDEX's
            // "already exists in table", so is_already_exists_error alone doesn't catch it.
            // See is_named_catalog_entry_already_exists_error's doc comment for why that check
            // isn't simply folded into is_already_exists_error.
            if !crate::error::is_already_exists_error(&e)
                && !crate::error::is_named_catalog_entry_already_exists_error(
                    &e,
                    "entity_lookup_key_idx",
                )
            {
                return Err(e);
            }
        }
        Ok(())
    }

    /// Creates the secondary ART indexes on `Episodic.name` and `Episodic.doc_id` (issue #291,
    /// ADR-0291), removing the O(episodes-in-group) scan behind the per-call `chunk_id` lookup
    /// of `knowledge_process_chunk` and the `doc_id` existence/uniqueness checks. The database
    /// maintains both indexes, so no in-process map or invalidation hook is needed. Idempotent,
    /// with the same "already exists in catalog" suppression as
    /// [`Conn::create_entity_lookup_key_index`]; a genuine failure propagates.
    pub fn create_episodic_lookup_indexes(&self) -> Result<(), Error> {
        for (index, column) in [
            ("episodic_name_idx", "name"),
            ("episodic_doc_id_idx", "doc_id"),
        ] {
            if let Err(e) = self.raw_query(&format!(
                "CREATE ART INDEX {index} FOR (ep:Episodic) ON (ep.{column})"
            )) {
                if !crate::error::is_already_exists_error(&e)
                    && !crate::error::is_named_catalog_entry_already_exists_error(&e, index)
                {
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    // ── Retrieval ─────────────────────────────────────────────────────────────

    /// Returns the last `last_n` episodic nodes for a given group, newest first.
    pub fn retrieve_episodes(
        &self,
        group_id: &str,
        last_n: usize,
    ) -> Result<Vec<EpisodicRow>, Error> {
        Ok(self
            .retrieve_episodes_page(Some(&[group_id]), last_n, None, None)?
            .into_iter()
            .map(|(row, _)| row)
            .collect())
    }

    /// Keyset-pageable episode read (issue #667), newest first with a `uuid` tiebreaker so the
    /// order is total and deterministic. `groups` of `None` (or an empty slice) reads every
    /// group; `name_prefix` is a literal, case-sensitive `STARTS WITH`; `after` is the
    /// `(created_at_µs, uuid)` of the last row already returned. Each row is paired with its
    /// `created_at` in microseconds since the epoch — the rendered `created_at` string is
    /// second-precision, so a cursor must be built from this instead.
    pub fn retrieve_episodes_page(
        &self,
        groups: Option<&[&str]>,
        limit: usize,
        name_prefix: Option<&str>,
        after: Option<(i64, &str)>,
    ) -> Result<Vec<(EpisodicRow, i64)>, Error> {
        self.retrieve_episodes_page_by_uuids(groups, limit, name_prefix, after, None, None)
    }

    /// [`Self::retrieve_episodes_page`] narrowed to `uuids` (issue #857). `None` applies no
    /// uuid filter; `Some(&[])` matches nothing. Group scope is still enforced by `groups`, so a
    /// uuid from another group is never returned, and an unknown uuid is simply absent.
    ///
    /// `entity_uuid` (issue #1033) keeps only the episodes that `MENTIONS` that entity (superseded
    /// ones included, so the set equals what an entity's `mention_count` counts); an unknown
    /// entity yields an empty page. Order and keyset paging are unchanged.
    pub fn retrieve_episodes_page_by_uuids(
        &self,
        groups: Option<&[&str]>,
        limit: usize,
        name_prefix: Option<&str>,
        after: Option<(i64, &str)>,
        uuids: Option<&[&str]>,
        entity_uuid: Option<&str>,
    ) -> Result<Vec<(EpisodicRow, i64)>, Error> {
        self.retrieve_episodes_page_inner(
            groups,
            limit,
            name_prefix,
            after,
            uuids,
            entity_uuid,
            None,
        )
    }

    /// [`Self::retrieve_episodes_page_by_uuids`] keeping only episodes live at `live_at_us`
    /// (issue #1041): the Cypher form of `EpisodeOriginInfo::is_live` — not superseded by then,
    /// not part of a revision committed after it, and already ingested. `None` applies no
    /// liveness predicate (the public read's behaviour, byte-for-byte).
    #[allow(clippy::too_many_arguments)]
    fn retrieve_episodes_page_inner(
        &self,
        groups: Option<&[&str]>,
        limit: usize,
        name_prefix: Option<&str>,
        after: Option<(i64, &str)>,
        uuids: Option<&[&str]>,
        entity_uuid: Option<&str>,
        live_at_us: Option<i64>,
    ) -> Result<Vec<(EpisodicRow, i64)>, Error> {
        if uuids.is_some_and(|u| u.is_empty()) {
            return Ok(vec![]);
        }
        let mut preds: Vec<&str> = Vec::new();
        let mut params = serde_json::json!({ "limit": limit.min(i64::MAX as usize) as i64 });
        if let Some(gids) = groups.filter(|g| !g.is_empty()) {
            preds.push("ep.group_id IN $gids");
            params["gids"] = serde_json::json!(gids);
        }
        if let Some(prefix) = name_prefix {
            preds.push("ep.name STARTS WITH $prefix");
            params["prefix"] = serde_json::json!(prefix);
        }
        if let Some(u) = uuids {
            preds.push("ep.uuid IN $uuids");
            params["uuids"] = serde_json::json!(u);
        }
        if let Some(e) = entity_uuid {
            preds.push("en.uuid = $entity_uuid");
            params["entity_uuid"] = serde_json::json!(e);
        }
        if let Some(us) = live_at_us {
            preds.push(EPISODE_LIVE_AT_PREDICATE);
            params["live_at"] = serde_json::json!(micros_to_rfc3339(us)?);
        }
        if let Some((us, uuid)) = after {
            preds.push(
                "(ep.created_at < $created_at \
                 OR (ep.created_at = $created_at AND ep.uuid < $after_uuid))",
            );
            // `created_at` is a TIMESTAMP_PARAM_NAMES name, so this binds as a typed Timestamp
            // and the keyset compares natively at microsecond precision.
            let dt = time::OffsetDateTime::from_unix_timestamp_nanos(us as i128 * 1_000)
                .map_err(|e| Error::Ipc(format!("invalid cursor: {e}")))?;
            params["created_at"] = serde_json::json!(format_datetime_rfc3339_subsecond(dt));
            params["after_uuid"] = serde_json::json!(uuid);
        }
        let where_clause = if preds.is_empty() {
            String::new()
        } else {
            format!("WHERE {} ", preds.join(" AND "))
        };
        // The entity filter joins through MENTIONS; DISTINCT guards duplicate relationships.
        let (match_clause, distinct) = if entity_uuid.is_some() {
            ("MATCH (ep:Episodic)-[:MENTIONS]->(en:Entity)", "DISTINCT ")
        } else {
            ("MATCH (ep:Episodic)", "")
        };
        let cypher = format!(
            "{match_clause} {where_clause}\
             RETURN {distinct}ep.uuid, ep.name, ep.group_id, ep.created_at, ep.source, \
             ep.source_description, ep.content, ep.valid_at, ep.entity_edges, ep.attributes, \
             ep.ingested_at, ep.superseded_at, ep.superseded_by, ep.superseded_by_kind, \
             ep.supersession_reason, ep.doc_id, ep.origin, ep.revision_id, \
             ep.revision_committed_at, ep.byte_start, ep.byte_end, ep.heading_path, ep.chunk_hash, \
             ep.source_file, ep.chunk_id, ep.extraction_fingerprint \
             ORDER BY ep.created_at DESC, ep.uuid DESC LIMIT $limit"
        );
        let result = self.query_params(&cypher, params)?;
        let mut rows = Vec::new();
        for row in result {
            let created_us = value_as_timestamp_micros(&row[3]);
            rows.push((
                EpisodicRow {
                    uuid: value_as_string(&row[0]),
                    name: value_as_string(&row[1]),
                    group_id: value_as_string(&row[2]),
                    created_at: value_as_timestamp_str(&row[3]),
                    source: value_as_string(&row[4]),
                    source_description: value_as_string(&row[5]),
                    content: value_as_string(&row[6]),
                    valid_at: value_as_timestamp_str(&row[7]),
                    entity_edges: value_as_str_list(&row[8]),
                    attributes: value_as_string(&row[9]),
                    ingested_at: value_as_timestamp_str(&row[10]),
                    superseded_at: value_as_optional_timestamp_str(&row[11]),
                    superseded_by: value_as_optional_string(&row[12]),
                    superseded_by_kind: value_as_optional_string(&row[13]),
                    supersession_reason: value_as_optional_string(&row[14]),
                    doc_id: value_as_optional_string(&row[15]),
                    origin: value_as_optional_string(&row[16]),
                    // Document mode (issue #785): NULL — and so absent from the read — on every
                    // other episode, so a chunk-mode read's shape is unchanged (SC-008).
                    revision_id: value_as_optional_string(&row[17]),
                    revision_committed_at: value_as_optional_timestamp_str(&row[18]),
                    byte_start: value_as_optional_i64(&row[19]),
                    byte_end: value_as_optional_i64(&row[20]),
                    heading_path: match &row[21] {
                        lbug::Value::Null(_) => None,
                        v => Some(value_as_str_list(v)),
                    },
                    chunk_hash: value_as_optional_string(&row[22]),
                    // Source identity (issue #853): absent on a legacy row.
                    source_file: value_as_optional_string(&row[23]),
                    chunk_id: value_as_optional_string(&row[24]),
                    extraction_fingerprint: value_as_optional_string(&row[25])
                        .filter(|f| !f.is_empty()),
                    ..Default::default()
                },
                created_us,
            ));
        }
        Ok(rows)
    }

    /// The episodes that `MENTIONS` `entity_uuid` and are live at `live_at_us`, newest first, with
    /// the same `(created_at, uuid)` order as [`Self::retrieve_episodes_page_by_uuids`] (issue
    /// #1041). One query, `LIMIT` pushed into storage.
    pub fn retrieve_live_entity_episodes(
        &self,
        groups: Option<&[&str]>,
        entity_uuid: &str,
        live_at_us: i64,
        limit: usize,
    ) -> Result<Vec<(EpisodicRow, i64)>, Error> {
        self.retrieve_episodes_page_inner(
            groups,
            limit,
            None,
            None,
            None,
            Some(entity_uuid),
            Some(live_at_us),
        )
    }

    /// How many distinct episodes live at `live_at_us` mention `entity_uuid` (issue #1041) — the
    /// total behind [`Self::retrieve_live_entity_episodes`]. One query.
    pub fn live_episode_count_for_entity(
        &self,
        groups: Option<&[&str]>,
        entity_uuid: &str,
        live_at_us: i64,
    ) -> Result<usize, Error> {
        let mut preds = vec!["en.uuid = $entity_uuid", EPISODE_LIVE_AT_PREDICATE];
        let mut params = serde_json::json!({
            "entity_uuid": entity_uuid,
            "live_at": micros_to_rfc3339(live_at_us)?,
        });
        if let Some(gids) = groups.filter(|g| !g.is_empty()) {
            preds.push("ep.group_id IN $gids");
            params["gids"] = serde_json::json!(gids);
        }
        let cypher = format!(
            "MATCH (ep:Episodic)-[:MENTIONS]->(en:Entity) WHERE {} \
             RETURN count(DISTINCT ep.uuid)",
            preds.join(" AND ")
        );
        let rows = self.query_params(&cypher, params)?;
        Ok(rows
            .first()
            .and_then(|r| r.first())
            .map(|v| value_as_match_count(v) as usize)
            .unwrap_or(0))
    }

    /// Deletes an Episodic node and all its connected edges.
    ///
    /// Only ever `DETACH DELETE`s `Episodic` nodes, never `Entity` nodes. Unlike ADR-0038's
    /// in-process `NameIndex`, `Entity.lookup_key`'s secondary ART index is a database-native
    /// structure that lbug itself maintains across insert/update/delete (issue #221) — so
    /// even `crate::group_purge`'s `DETACH DELETE` of `Entity` rows (see
    /// `delete_entities_by_group_ids` below) requires no manual invalidation step here.
    pub fn remove_episode(&self, episode_uuid: &str) -> Result<(), Error> {
        self.exec_params(
            "MATCH (ep:Episodic {uuid: $uuid}) DETACH DELETE ep",
            serde_json::json!({ "uuid": episode_uuid }),
        )
    }

    /// Returns `episode_uuid`'s own `group_id`, or `None` if no such episode exists. Used by
    /// `handle_delete_episode` (issue #378 FR-004) to route that single episode's DELETE
    /// mutation to its *own* group's WAL writer rather than the default group's — unlike the
    /// FR-004-documented default-group-fallback sites, this call targets exactly one episode in
    /// exactly one group, and that group is knowable by reading it before the delete runs, so
    /// misrouting here isn't an inherent limitation of the operation.
    pub fn get_episode_group_id(&self, episode_uuid: &str) -> Result<Option<String>, Error> {
        let rows = self.query_params(
            "MATCH (ep:Episodic {uuid: $uuid}) RETURN ep.group_id",
            serde_json::json!({ "uuid": episode_uuid }),
        )?;
        Ok(rows
            .into_iter()
            .next()
            .and_then(|row| value_as_optional_string(&row[0])))
    }

    /// Every distinct `group_id` present in any node table that carries a `group_id` column
    /// ([`GROUP_SCOPED_NODE_TABLES`], issue #742). A table missing from an older/partial schema
    /// contributes nothing rather than failing — it holds no group data. Used by the
    /// `--writable-groups` guard to decide whether a whole-database operation touches only listed
    /// groups, so it must see every group whose rows such an operation would destroy.
    pub fn list_distinct_group_ids(&self) -> Result<std::collections::BTreeSet<String>, Error> {
        let mut out = std::collections::BTreeSet::new();
        for table in GROUP_SCOPED_NODE_TABLES {
            let q = format!("MATCH (n:{table}) RETURN DISTINCT n.group_id");
            match self.query_params(&q, serde_json::json!({})) {
                Ok(rows) => {
                    for row in rows {
                        if let Some(g) = value_as_optional_string(&row[0]) {
                            out.insert(g);
                        }
                    }
                }
                Err(e) if crate::error::is_missing_table_error(&e) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    /// Deletes every Episodic node that belongs to `source_file` under the exact source-identity
    /// rule (issue #853, ADR-0853, [`crate::source_identity`]), scoped to the given group_ids:
    /// a row whose stored `source_file` equals it byte for byte, or a legacy row (no stored
    /// `source_file`) the safe legacy rule attributes to it. Never a prefix or substring match —
    /// deleting `https://a.com` leaves `https://a.com:8443/...` alone. Superseded episodes of the
    /// source are deleted too. Returns the UUIDs of deleted episodes
    /// alongside a [`GroupedMutations`] bucketing the deletion mutations by the `group_id` each
    /// one actually removed data from (issue #402).
    ///
    /// group_ids is mandatory and must be non-empty (issue #406) — an unscoped, all-groups
    /// query is not representable here; callers must resolve a group scope before calling.
    /// Returns `Error::Ipc` if `group_ids` is empty, as defense in depth against a future
    /// caller bypassing the handler-layer validation.
    ///
    /// Runs one match+delete per `group_id`, wrapped in `BEGIN TRANSACTION`/`COMMIT` (mirroring
    /// `group_purge::purge_groups`'s per-group loop): a single `WHERE group_id IN [...]` call
    /// spanning several groups can't be split back apart into per-group WAL attribution after
    /// the fact, so each group gets its own singleton-slice query and is drained immediately
    /// after (issue #402, following ADR-0385's precedent for `handle_delete_by_group`). The
    /// transaction wrapping is new relative to the pre-#402 single-query form, which was atomic
    /// for free — splitting into N queries needs the same explicit guard so a failure partway
    /// through doesn't leave a partial cross-group delete.
    ///
    /// Deletes `Episodic` nodes only, unless `prune_orphans` is set (issue #859, ADR-0859): the
    /// orphaned entities are then reported *and* deleted with their episode-less edges. Without it
    /// they are only reported in [`DeleteOutcome::orphaned_entity_uuids`]. See
    /// [`Self::delete_episodes_per_group`].
    pub fn remove_episodes_by_source(
        &self,
        source_file: &str,
        group_ids: &[&str],
        prune_orphans: bool,
    ) -> Result<DeleteOutcome, Error> {
        if group_ids.is_empty() {
            return Err(Error::Ipc(
                "remove_episodes_by_source requires a non-empty group_ids".to_string(),
            ));
        }
        self.delete_episodes_per_group(group_ids, prune_orphans, |gid| {
            let single = [gid];
            self.episode_uuids_for_source(source_file, Some(&single), None)
        })
    }

    /// Deletes all Episodic nodes whose name (chunk identifier) matches chunk_id, scoped to the
    /// given group_ids. Returns the UUIDs of deleted episodes alongside a [`GroupedMutations`]
    /// bucketing the deletion mutations by the `group_id` each one actually removed data from
    /// (issue #402).
    ///
    /// Matches on ep.name (which always stores chunk_id) rather than source_description.
    /// Entities left with no mentioning episode are reported, and only deleted on opt-in.
    ///
    /// group_ids is mandatory and must be non-empty (issue #406) — an unscoped, all-groups
    /// query is not representable here; callers must resolve a group scope before calling.
    /// Returns `Error::Ipc` if `group_ids` is empty, as defense in depth against a future
    /// caller bypassing the handler-layer validation.
    ///
    /// Runs one match+delete per `group_id`, wrapped in `BEGIN TRANSACTION`/`COMMIT` — see
    /// `remove_episodes_by_source`'s doc comment above for the full rationale (issue #402).
    ///
    /// Same orphan reporting / `prune_orphans` contract as [`Self::remove_episodes_by_source`].
    pub fn remove_episodes_by_chunk_id(
        &self,
        chunk_id: &str,
        group_ids: &[&str],
        prune_orphans: bool,
    ) -> Result<DeleteOutcome, Error> {
        if group_ids.is_empty() {
            return Err(Error::Ipc(
                "remove_episodes_by_chunk_id requires a non-empty group_ids".to_string(),
            ));
        }
        let match_sql =
            "MATCH (ep:Episodic) WHERE ep.name = $name AND ep.group_id IN $gids RETURN ep.uuid";
        self.delete_episodes_per_group(group_ids, prune_orphans, |gid| {
            let single = [gid];
            let params = serde_json::json!({ "name": chunk_id, "gids": single });
            Ok(self
                .query_params(match_sql, params)?
                .into_iter()
                .map(|row| value_as_string(&row[0]))
                .collect())
        })
    }

    /// The shared per-group body of the two hard deletes (issue #859, ADR-0859). One
    /// `BEGIN TRANSACTION`/`COMMIT` around a loop over `group_ids`; each group's own mutations are
    /// drained into its own bucket immediately after (issue #402), so a pruned entity or edge lands
    /// on the WAL stream of the group it was removed from.
    ///
    /// Per group: (1) `find` selects the episodes to delete; (2) the entities those episodes
    /// mention are collected *before* the delete, since `DETACH DELETE` takes the `MENTIONS` rels
    /// with it; (3) the episodes are deleted; (4) a collected entity that no remaining episode —
    /// superseded ones included — mentions is an **orphan** and is reported. Only entities that lost
    /// a mention here are candidates, so pre-existing orphans and asserted-only entities are never
    /// reported or pruned. An unmentioned entity that a same-group edge still supports — an asserted
    /// edge (no `episodes`) or one citing a surviving episode — is not an orphan either
    /// ([`Self::split_supported`]). With `prune_orphans`, (5) the group's `RelatesToNode_` rows left
    /// with no surviving episode, and those hopping to an orphan, are deleted, then (6) the orphans.
    /// Edges go first so none is left dangling; a warranted edge (empty `episodes`) is never a
    /// candidate. (7) Pruning ends with a cross-group pointer re-check limited to the pointers that
    /// resolved to a pruned entity ([`crate::cross_group::rebind_pointers_to_entities`]), so another
    /// group's pointer at one records `unbound` rather than going stale while every other pointer is
    /// left alone. That re-check writes the pointer owners' WAL streams, which is why the write
    /// policy requires them to be writable when `prune_orphans` is set.
    fn delete_episodes_per_group(
        &self,
        group_ids: &[&str],
        prune_orphans: bool,
        find: impl Fn(&str) -> Result<Vec<String>, Error>,
    ) -> Result<DeleteOutcome, Error> {
        self.exec_transaction_control("BEGIN TRANSACTION")?;
        let mut out = DeleteOutcome::default();
        let mutate_result = (|| -> Result<(), Error> {
            for gid in group_ids {
                let uuids = find(gid)?;
                if uuids.is_empty() {
                    continue;
                }
                self.delete_episodes_in_group(gid, uuids, prune_orphans, false, &mut out)?;
            }
            Ok(())
        })();

        match mutate_result {
            Ok(()) => self.exec_transaction_control("COMMIT")?,
            Err(e) => {
                let _ = self.exec_transaction_control("ROLLBACK");
                return Err(e);
            }
        }
        Ok(out)
    }

    /// The transaction-less per-group body of [`Self::delete_episodes_per_group`] (issue #998
    /// extracted it so a document commit can reclaim abandoned episodes inside its own
    /// transaction). The caller owns the `BEGIN`/`COMMIT`.
    ///
    /// **Drains this connection's whole mutation buffer** into `out.grouped[gid]` right after the
    /// delete, so statements the caller recorded earlier on the same connection land in `gid`'s
    /// bucket first, in order. `strip_surviving_edges` additionally rewrites the `episodes` of
    /// every edge that cited a deleted episode but is kept (it still cites a surviving one) so it
    /// no longer names an episode that no longer exists.
    fn delete_episodes_in_group(
        &self,
        gid: &str,
        uuids: Vec<String>,
        prune_orphans: bool,
        strip_surviving_edges: bool,
        out: &mut DeleteOutcome,
    ) -> Result<(), Error> {
        let candidates = self.entities_mentioned_by_episodes(gid, &uuids)?;
        let edge_candidates = if prune_orphans || strip_surviving_edges {
            self.edges_citing_episodes(gid, &uuids)?
        } else {
            Vec::new()
        };
        self.exec_params(
            "MATCH (ep:Episodic) WHERE ep.uuid IN $uuids DETACH DELETE ep",
            serde_json::json!({ "uuids": uuids }),
        )?;
        self.drain_mutations_into(&mut out.grouped, gid);

        let still_mentioned = self.entities_with_any_mention(&candidates)?;
        let unmentioned: Vec<String> = candidates
            .into_iter()
            .filter(|u| !still_mentioned.contains(u))
            .collect();
        let (orphans, orphan_edges) = self.split_supported(gid, unmentioned)?;
        if prune_orphans {
            self.prune_after_delete(gid, &orphans, &orphan_edges, &edge_candidates, out)?;
        }
        if strip_surviving_edges {
            let doomed: std::collections::HashSet<&String> = uuids.iter().collect();
            let cited: Vec<String> = edge_candidates
                .iter()
                .flat_map(|(_, eps)| eps.iter().cloned())
                .collect();
            let surviving = self.existing_episode_uuids(&cited)?;
            for (edge, eps) in &edge_candidates {
                if !eps.iter().any(|e| surviving.contains(e)) {
                    continue; // deleted by the prune above
                }
                let kept: Vec<String> = eps
                    .iter()
                    .filter(|e| !doomed.contains(e))
                    .cloned()
                    .collect();
                // Fixed value keyed by uuid, so a replayed statement is idempotent.
                self.exec_params(
                    "MATCH (rn:RelatesToNode_) WHERE rn.uuid = $uuid SET rn.episodes = $episodes",
                    serde_json::json!({ "uuid": edge, "episodes": kept }),
                )?;
            }
            self.drain_mutations_into(&mut out.grouped, gid);
        }
        out.uuids.extend(uuids);
        out.orphaned_entity_uuids.extend(orphans);
        Ok(())
    }

    /// Reclaims abandoned pending document episodes (issue #998, ADR-0998): hard-deletes `uuids`
    /// of `group_id`, prunes the entities and edges only they supported (the ADR-0859 rule), and
    /// strips the deleted uuids from the `episodes` of any surviving edge. Runs inside the
    /// caller's transaction; see [`Self::delete_episodes_in_group`] for the buffer-drain contract.
    pub fn reclaim_abandoned_episodes(
        &self,
        group_id: &str,
        uuids: &[String],
    ) -> Result<DeleteOutcome, Error> {
        let mut out = DeleteOutcome::default();
        if !uuids.is_empty() {
            self.delete_episodes_in_group(group_id, uuids.to_vec(), true, true, &mut out)?;
        }
        Ok(out)
    }

    /// Splits the entities no episode mentions into `(orphans, edges hopping to an orphan)`.
    ///
    /// An unmentioned entity is **not** an orphan while a same-group edge still supports it: an
    /// edge with no `episodes` (asserted / warranted, ADR-0859) or one citing an episode that still
    /// exists. Such an entity is neither reported nor pruned, so `prune_orphans` can never erase an
    /// asserted relationship or an extracted edge a surviving episode cites. What remains of an
    /// orphan's edges is, by construction, unsupported, and goes with it.
    fn split_supported(
        &self,
        gid: &str,
        unmentioned: Vec<String>,
    ) -> Result<(Vec<String>, Vec<String>), Error> {
        let hops = self.edge_hops_of_entities(gid, &unmentioned)?;
        let cited: Vec<String> = hops
            .iter()
            .flat_map(|(_, _, eps)| eps.iter().cloned())
            .collect();
        let surviving = self.existing_episode_uuids(&cited)?;
        let supported: std::collections::HashSet<&String> = hops
            .iter()
            .filter(|(_, _, eps)| eps.is_empty() || eps.iter().any(|e| surviving.contains(e)))
            .map(|(entity, _, _)| entity)
            .collect();
        let orphans: Vec<String> = unmentioned
            .iter()
            .filter(|u| !supported.contains(u))
            .cloned()
            .collect();
        let orphan_set: std::collections::HashSet<&String> = orphans.iter().collect();
        let edges: BTreeSet<String> = hops
            .iter()
            .filter(|(entity, _, _)| orphan_set.contains(entity))
            .map(|(_, edge, _)| edge.clone())
            .collect();
        Ok((orphans, edges.into_iter().collect()))
    }

    /// Steps (5)–(7) of [`Self::delete_episodes_per_group`] for one group.
    fn prune_after_delete(
        &self,
        gid: &str,
        orphans: &[String],
        orphan_edges: &[String],
        edge_candidates: &[(String, Vec<String>)],
        out: &mut DeleteOutcome,
    ) -> Result<(), Error> {
        // An edge is left with no episodes when none of the episodes it cited still exists.
        let cited: Vec<String> = edge_candidates
            .iter()
            .flat_map(|(_, eps)| eps.iter().cloned())
            .collect();
        let surviving = self.existing_episode_uuids(&cited)?;
        let mut edges: BTreeSet<String> = edge_candidates
            .iter()
            .filter(|(_, eps)| !eps.iter().any(|e| surviving.contains(e)))
            .map(|(u, _)| u.clone())
            .collect();
        // An edge hopping to a pruned entity must not outlive it.
        edges.extend(orphan_edges.iter().cloned());
        let edges: Vec<String> = edges.into_iter().collect();
        if edges.is_empty() && orphans.is_empty() {
            return Ok(());
        }
        self.delete_relates_to_direct_by_uuids(&edges)?;
        self.delete_relates_to_by_uuids(&edges)?;
        self.delete_entities_by_uuids(orphans)?;
        self.drain_mutations_into(&mut out.grouped, gid);
        out.pruned_edge_count += edges.len();
        out.pruned_entity_count += orphans.len();
        if !orphans.is_empty() {
            let ts = ingested_at_or_now("");
            let (_, rebind) =
                crate::cross_group::rebind_pointers_to_entities(self, gid, &ts, orphans)?;
            for (owning, mutations) in rebind {
                out.grouped.entry(owning).or_default().extend(mutations);
            }
        }
        Ok(())
    }

    /// UUIDs of the `group_id` entities mentioned by any of the given episodes. Sorted.
    fn entities_mentioned_by_episodes(
        &self,
        group_id: &str,
        episode_uuids: &[String],
    ) -> Result<Vec<String>, Error> {
        let rows = self.query_params(
            "MATCH (ep:Episodic)-[:MENTIONS]->(n:Entity) \
             WHERE ep.uuid IN $uuids AND n.group_id = $gid RETURN DISTINCT n.uuid",
            serde_json::json!({ "uuids": episode_uuids, "gid": group_id }),
        )?;
        let mut v: Vec<String> = rows.into_iter().map(|r| value_as_string(&r[0])).collect();
        v.sort();
        Ok(v)
    }

    /// The subset of `entity_uuids` mentioned by at least one existing episode — superseded
    /// episodes count, so readable history is never pruned.
    fn entities_with_any_mention(
        &self,
        entity_uuids: &[String],
    ) -> Result<std::collections::HashSet<String>, Error> {
        if entity_uuids.is_empty() {
            return Ok(Default::default());
        }
        let rows = self.query_params(
            "MATCH (ep:Episodic)-[:MENTIONS]->(n:Entity) WHERE n.uuid IN $uuids \
             RETURN DISTINCT n.uuid",
            serde_json::json!({ "uuids": entity_uuids }),
        )?;
        Ok(rows.into_iter().map(|r| value_as_string(&r[0])).collect())
    }

    /// `(uuid, episodes)` of the `group_id` edges that cite at least one of `episode_uuids`. A
    /// group-scoped scan filtered in Rust: list membership has no index, and this runs only when
    /// pruning was requested.
    fn edges_citing_episodes(
        &self,
        group_id: &str,
        episode_uuids: &[String],
    ) -> Result<Vec<(String, Vec<String>)>, Error> {
        let doomed: std::collections::HashSet<&String> = episode_uuids.iter().collect();
        let rows = self.query_params(
            "MATCH (rn:RelatesToNode_) WHERE rn.group_id = $gid RETURN rn.uuid, rn.episodes",
            serde_json::json!({ "gid": group_id }),
        )?;
        Ok(rows
            .into_iter()
            .map(|r| (value_as_string(&r[0]), value_as_str_list(&r[1])))
            .filter(|(_, eps)| eps.iter().any(|e| doomed.contains(e)))
            .collect())
    }

    /// The subset of `episode_uuids` that still exist.
    fn existing_episode_uuids(
        &self,
        episode_uuids: &[String],
    ) -> Result<std::collections::HashSet<String>, Error> {
        if episode_uuids.is_empty() {
            return Ok(Default::default());
        }
        let rows = self.query_params(
            "MATCH (ep:Episodic) WHERE ep.uuid IN $uuids RETURN ep.uuid",
            serde_json::json!({ "uuids": episode_uuids }),
        )?;
        Ok(rows.into_iter().map(|r| value_as_string(&r[0])).collect())
    }

    /// `(entity uuid, edge uuid, edge episodes)` for every `group_id`-owned edge with a hop to or
    /// from any of `entity_uuids`.
    fn edge_hops_of_entities(
        &self,
        group_id: &str,
        entity_uuids: &[String],
    ) -> Result<Vec<(String, String, Vec<String>)>, Error> {
        if entity_uuids.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = BTreeSet::new();
        for q in [
            "MATCH (rn:RelatesToNode_)-[:RELATES_TO]->(n:Entity) \
             WHERE n.uuid IN $uuids AND rn.group_id = $gid RETURN DISTINCT n.uuid, rn.uuid, rn.episodes",
            "MATCH (n:Entity)-[:RELATES_TO]->(rn:RelatesToNode_) \
             WHERE n.uuid IN $uuids AND rn.group_id = $gid RETURN DISTINCT n.uuid, rn.uuid, rn.episodes",
        ] {
            let rows = self.query_params(
                q,
                serde_json::json!({ "uuids": entity_uuids, "gid": group_id }),
            )?;
            out.extend(rows.into_iter().map(|r| {
                (
                    value_as_string(&r[0]),
                    value_as_string(&r[1]),
                    value_as_str_list(&r[2]),
                )
            }));
        }
        Ok(out.into_iter().collect())
    }

    /// `DETACH DELETE`s the `Entity` nodes with these uuids (issue #859). Uuid-keyed, so WAL replay
    /// reproduces it and a zero-row replay is a harmless no-op. No index invalidation is needed
    /// (ADR-0038/ADR-0221: `Entity.lookup_key` is maintained by lbug).
    pub fn delete_entities_by_uuids(&self, uuids: &[String]) -> Result<(), Error> {
        if uuids.is_empty() {
            return Ok(());
        }
        self.exec_params(
            "MATCH (e:Entity) WHERE e.uuid IN $uuids DETACH DELETE e",
            serde_json::json!({ "uuids": uuids }),
        )
    }

    /// `DETACH DELETE`s the `RelatesToNode_` nodes with these uuids (issue #859). Removes their
    /// two-hop `RELATES_TO` rels; the direct `Entity→Entity` compat rel is separate, see
    /// [`Self::delete_relates_to_direct_by_uuids`].
    pub fn delete_relates_to_by_uuids(&self, uuids: &[String]) -> Result<(), Error> {
        if uuids.is_empty() {
            return Ok(());
        }
        self.exec_params(
            "MATCH (rn:RelatesToNode_) WHERE rn.uuid IN $uuids DETACH DELETE rn",
            serde_json::json!({ "uuids": uuids }),
        )
    }

    /// Batched [`Self::delete_relates_to_direct`]: removes the direct `Entity→Entity` compat rels
    /// carrying these edge uuids, which `DETACH DELETE` of the `RelatesToNode_` does not reach.
    pub fn delete_relates_to_direct_by_uuids(&self, uuids: &[String]) -> Result<(), Error> {
        if uuids.is_empty() {
            return Ok(());
        }
        self.exec_params(
            "MATCH (src:Entity)-[r:RELATES_TO]->(dst:Entity) WHERE r.uuid IN $uuids DELETE r",
            serde_json::json!({ "uuids": uuids }),
        )
    }

    // ── Belief time: supersession and lookups (issue #705, ADR-0705) ───────────

    /// UUIDs of `group_id`'s still-live (`superseded_at IS NULL`) episodes named `chunk_id`,
    /// excluding `exclude`. Group-scoped by construction: supersession never crosses a group.
    pub fn live_episode_uuids_for_chunk(
        &self,
        chunk_id: &str,
        group_id: &str,
        exclude: &[String],
        as_of: &str,
    ) -> Result<Vec<String>, Error> {
        // An episode a document supersession has scheduled to end at a future effective date
        // (issue #707) is still live: a correction before then ends belief at the correction.
        let rows = self.query_params(
            "MATCH (ep:Episodic) \
             WHERE ep.name = $name AND ep.group_id = $gid \
             AND (ep.superseded_at IS NULL \
                  OR ((ep.superseded_by_kind = 'document' OR ep.supersession_reason = 'document_removed') \
                       AND ep.superseded_at > $live_at)) \
             RETURN ep.uuid",
            serde_json::json!({ "name": chunk_id, "gid": group_id, "live_at": as_of }),
        )?;
        Ok(rows
            .into_iter()
            .map(|r| value_as_string(&r[0]))
            .filter(|u| !exclude.contains(u))
            .collect())
    }

    /// The live episodes of `group_id` named `chunk_id` (same live predicate as
    /// [`Self::live_episode_uuids_for_chunk`], `exclude` honoured), partitioned by whether a chunk
    /// ingest may treat them as its own prior lineage (issue #292, ADR-0292). Used only by the
    /// routine-ingest revise path; the by-name operations keep the unpartitioned lookup.
    pub fn live_chunk_lineage_for_chunk(
        &self,
        chunk_id: &str,
        group_id: &str,
        exclude: &[String],
        as_of: &str,
    ) -> Result<ChunkLineage, Error> {
        let rows = self.query_params(
            "MATCH (ep:Episodic) \
             WHERE ep.name = $name AND ep.group_id = $gid \
             AND (ep.superseded_at IS NULL \
                  OR ((ep.superseded_by_kind = 'document' OR ep.supersession_reason = 'document_removed') \
                       AND ep.superseded_at > $live_at)) \
             RETURN ep.uuid, ep.source_description, ep.write_path",
            serde_json::json!({ "name": chunk_id, "gid": group_id, "live_at": as_of }),
        )?;
        let mut lineage = ChunkLineage::default();
        for r in rows {
            let uuid = value_as_string(&r[0]);
            if exclude.contains(&uuid) {
                continue;
            }
            let wp = value_as_optional_string(&r[2]);
            if crate::types::write_path_is_chunk_eligible(wp.as_deref()) {
                lineage.eligible.push(uuid);
            } else {
                lineage.left_alone.push((uuid, value_as_string(&r[1])));
            }
        }
        Ok(lineage)
    }

    /// Every live episode of `group_id` named `chunk_id`, with the columns a resubmission is
    /// compared against (issue #858, ADR-0858). Same liveness predicate as
    /// [`Self::live_chunk_lineage_for_chunk`]; group-scoped by construction.
    pub fn live_chunk_snapshot_for_chunk(
        &self,
        chunk_id: &str,
        group_id: &str,
        as_of: &str,
    ) -> Result<Vec<ChunkLiveSnapshot>, Error> {
        let rows = self.query_params(
            "MATCH (ep:Episodic) \
             WHERE ep.name = $name AND ep.group_id = $gid \
             AND (ep.superseded_at IS NULL \
                  OR ((ep.superseded_by_kind = 'document' OR ep.supersession_reason = 'document_removed') \
                       AND ep.superseded_at > $live_at)) \
             RETURN ep.uuid, ep.content, ep.attributes, ep.origin, ep.source_file, \
             ep.source_description, ep.valid_at, ep.doc_id, ep.write_path, ep.chunk_hash, \
             ep.superseded_at",
            serde_json::json!({ "name": chunk_id, "gid": group_id, "live_at": as_of }),
        )?;
        Ok(rows
            .into_iter()
            .map(|r| ChunkLiveSnapshot {
                uuid: value_as_string(&r[0]),
                content: value_as_string(&r[1]),
                attributes: value_as_string(&r[2]),
                origin: value_as_optional_string(&r[3]),
                source_file: value_as_optional_string(&r[4]),
                source_description: value_as_string(&r[5]),
                valid_at_us: value_as_optional_timestamp_micros(&r[6]),
                doc_id: value_as_optional_string(&r[7]),
                write_path: value_as_optional_string(&r[8]),
                chunk_hash: value_as_optional_string(&r[9]),
                pending_supersession: value_as_optional_timestamp_str(&r[10]).is_some(),
            })
            .collect())
    }

    /// Marks the given episodes superseded. uuid-keyed, fixed-valued and guarded, so WAL tail
    /// replay over an overlapping seq range is idempotent (ADR-0026) and a second supersession can
    /// never overwrite the first's timestamp. The guard is `superseded_at IS NULL`, or a document
    /// supersession still pending at `superseded_at` (issue #707), which a correction pre-empts;
    /// after that the kind is no longer `document`, so a replay matches nothing. Never touches
    /// `valid_at` / `invalid_at` (FR-008). `superseded_by` is `None` for `chunk_removed`, which has
    /// no superseding episode; the supersession columns are then cleared of any pre-empted
    /// document supersession.
    pub fn supersede_episodes_by_uuids(
        &self,
        uuids: &[String],
        superseded_at: &str,
        superseded_by: Option<&str>,
        reason: &str,
    ) -> Result<(), Error> {
        if uuids.is_empty() {
            return Ok(());
        }
        const GUARD: &str = "ep.uuid IN $uuids AND (ep.superseded_at IS NULL \
             OR ((ep.superseded_by_kind = 'document' OR ep.supersession_reason = 'document_removed') \
                  AND ep.superseded_at > $superseded_at))";
        match superseded_by {
            Some(by) => self.exec_params(
                &format!(
                    "MATCH (ep:Episodic) WHERE {GUARD} \
                     SET ep.superseded_at = $superseded_at, ep.superseded_by = $superseded_by, \
                     ep.superseded_by_kind = 'episode', ep.supersession_reason = $reason"
                ),
                serde_json::json!({
                    "uuids": uuids,
                    "superseded_at": superseded_at,
                    "superseded_by": by,
                    "reason": reason,
                }),
            ),
            None => self.exec_params(
                &format!(
                    "MATCH (ep:Episodic) WHERE {GUARD} \
                     SET ep.superseded_at = $superseded_at, ep.superseded_by = NULL, \
                     ep.superseded_by_kind = NULL, ep.supersession_reason = $reason"
                ),
                serde_json::json!({
                    "uuids": uuids,
                    "superseded_at": superseded_at,
                    "reason": reason,
                }),
            ),
        }
    }

    /// Supersedes `uuids` for a document supersession (issue #707): kind `document`, reason
    /// `document_superseded`, `superseded_by` the superseding document's `doc_id`. Guarded by
    /// `superseded_at IS NULL` so replay is idempotent and an already-corrected episode is left
    /// alone. Never touches `valid_at` / `invalid_at` (FR-008).
    pub fn supersede_episodes_for_document(
        &self,
        uuids: &[String],
        superseded_at: &str,
        superseding_doc_id: &str,
    ) -> Result<(), Error> {
        if uuids.is_empty() {
            return Ok(());
        }
        self.exec_params(
            "MATCH (ep:Episodic) WHERE ep.uuid IN $uuids AND ep.superseded_at IS NULL \
             SET ep.superseded_at = $superseded_at, ep.superseded_by = $superseded_by, \
             ep.superseded_by_kind = 'document', ep.supersession_reason = 'document_superseded'",
            serde_json::json!({
                "uuids": uuids,
                "superseded_at": superseded_at,
                "superseded_by": superseding_doc_id,
            }),
        )
    }

    /// Whether `group_id` holds at least one episode with this `doc_id`.
    pub fn doc_is_known(&self, group_id: &str, doc_id: &str) -> Result<bool, Error> {
        let rows = self.query_params(
            "MATCH (ep:Episodic) WHERE ep.group_id = $gid AND ep.doc_id = $doc_id \
             RETURN ep.uuid LIMIT 1",
            serde_json::json!({ "gid": group_id, "doc_id": doc_id }),
        )?;
        Ok(!rows.is_empty())
    }

    /// UUIDs of the episodes of `doc_id` in `group_id` that no supersession has touched.
    pub fn live_episode_uuids_for_doc(
        &self,
        group_id: &str,
        doc_id: &str,
    ) -> Result<Vec<String>, Error> {
        let rows = self.query_params(
            "MATCH (ep:Episodic) WHERE ep.group_id = $gid AND ep.doc_id = $doc_id \
             AND ep.superseded_at IS NULL RETURN ep.uuid ORDER BY ep.uuid",
            serde_json::json!({ "gid": group_id, "doc_id": doc_id }),
        )?;
        Ok(rows.into_iter().map(|r| value_as_string(&r[0])).collect())
    }

    /// UUIDs of the episodes of `doc_id` in `group_id` that `knowledge_retire_document` would end at
    /// `superseded_at` (issue #859): the untouched ones, plus those a retirement already scheduled
    /// for a *later* instant, so a second retire can move the date earlier. Same predicate as the
    /// guard of [`Self::supersede_episodes_by_uuids`], so listing and writing never disagree. An
    /// episode a document supersession or a correction already ended is never included.
    pub fn retirable_episode_uuids_for_doc(
        &self,
        group_id: &str,
        doc_id: &str,
        superseded_at: &str,
    ) -> Result<Vec<String>, Error> {
        let rows = self.query_params(
            "MATCH (ep:Episodic) WHERE ep.group_id = $gid AND ep.doc_id = $doc_id \
             AND (ep.superseded_at IS NULL \
                  OR (ep.supersession_reason = 'document_removed' \
                      AND ep.superseded_at > $superseded_at)) \
             RETURN ep.uuid ORDER BY ep.uuid",
            serde_json::json!({
                "gid": group_id,
                "doc_id": doc_id,
                "superseded_at": superseded_at,
            }),
        )?;
        Ok(rows.into_iter().map(|r| value_as_string(&r[0])).collect())
    }

    /// The earliest `superseded_at` (µs since the epoch) any `document_removed` episode of `doc_id`
    /// carries, past or scheduled — what a no-op retire reports so the caller can see why nothing
    /// changed.
    pub fn existing_retirement_at(
        &self,
        group_id: &str,
        doc_id: &str,
    ) -> Result<Option<i64>, Error> {
        let rows = self.query_params(
            "MATCH (ep:Episodic) WHERE ep.group_id = $gid AND ep.doc_id = $doc_id \
             AND ep.supersession_reason = 'document_removed' \
             RETURN ep.superseded_at ORDER BY ep.superseded_at ASC LIMIT 1",
            serde_json::json!({ "gid": group_id, "doc_id": doc_id }),
        )?;
        Ok(rows
            .first()
            .and_then(|r| value_as_optional_timestamp_micros(&r[0])))
    }

    /// Distinct chunk names (`ep.name`) of `doc_id`'s episodes in `group_id`, whatever their
    /// liveness — what a retire registers as in flight (issue #859, ADR-0858).
    pub fn chunk_names_for_doc(&self, group_id: &str, doc_id: &str) -> Result<Vec<String>, Error> {
        let rows = self.query_params(
            "MATCH (ep:Episodic) WHERE ep.group_id = $gid AND ep.doc_id = $doc_id \
             RETURN DISTINCT ep.name ORDER BY ep.name",
            serde_json::json!({ "gid": group_id, "doc_id": doc_id }),
        )?;
        Ok(rows.into_iter().map(|r| value_as_string(&r[0])).collect())
    }

    /// Creates the `DocSupersession` record for `rec.superseded_doc_id`. MERGE on the key with
    /// `ON CREATE SET`, so a replayed statement never overwrites the first record's values.
    pub fn create_doc_supersession(
        &self,
        rec: &crate::belief::DocSupersessionRecord,
        effective_at: &str,
        recorded_at: &str,
    ) -> Result<(), Error> {
        self.exec_params(
            "MERGE (d:DocSupersession {key: $key}) \
             ON CREATE SET d.group_id = $group_id, d.superseded_doc_id = $superseded_doc_id, \
             d.superseding_doc_id = $superseding_doc_id, d.effective_at = $effective_at, \
             d.recorded_at = $recorded_at",
            serde_json::json!({
                "key": doc_supersession_key(&rec.group_id, &rec.superseded_doc_id),
                "group_id": rec.group_id,
                "superseded_doc_id": rec.superseded_doc_id,
                "superseding_doc_id": rec.superseding_doc_id,
                "effective_at": effective_at,
                "recorded_at": recorded_at,
            }),
        )
    }

    /// The supersession records for the given `(group_id, superseded_doc_id)` keys, one batched
    /// lookup. Absent keys are simply missing from the map.
    pub fn get_doc_supersessions(
        &self,
        keys: &[(String, String)],
    ) -> Result<crate::belief::DocRecords, Error> {
        let mut out = crate::belief::DocRecords::new();
        if keys.is_empty() {
            return Ok(out);
        }
        let key_strs: Vec<String> = keys
            .iter()
            .map(|(g, d)| doc_supersession_key(g, d))
            .collect();
        let rows = self.query_params(
            "MATCH (d:DocSupersession) WHERE d.key IN $keys \
             RETURN d.group_id, d.superseded_doc_id, d.superseding_doc_id, \
             d.effective_at, d.recorded_at",
            serde_json::json!({ "keys": key_strs }),
        )?;
        for r in rows {
            let rec = crate::belief::DocSupersessionRecord {
                group_id: value_as_string(&r[0]),
                superseded_doc_id: value_as_string(&r[1]),
                superseding_doc_id: value_as_string(&r[2]),
                effective_at_us: value_as_timestamp_micros(&r[3]),
                recorded_at_us: value_as_timestamp_micros(&r[4]),
            };
            out.insert((rec.group_id.clone(), rec.superseded_doc_id.clone()), rec);
        }
        Ok(out)
    }

    /// Page of `DocSupersession` rows for dump.
    /// Columns: [key, group_id, superseded_doc_id, superseding_doc_id, effective_at, recorded_at]
    pub(crate) fn dump_doc_supersession_page(
        &self,
        group_id: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Vec<lbug::Value>>, Error> {
        let rows = if let Some(gid) = group_id {
            self.query_params(
                "MATCH (n:DocSupersession) WHERE n.group_id = $gid \
                 RETURN n.key, n.group_id, n.superseded_doc_id, n.superseding_doc_id, \
                 n.effective_at, n.recorded_at \
                 ORDER BY n.key SKIP $offset LIMIT $limit",
                serde_json::json!({ "gid": gid, "offset": offset as i64, "limit": limit as i64 }),
            )
        } else {
            self.query_params(
                "MATCH (n:DocSupersession) \
                 RETURN n.key, n.group_id, n.superseded_doc_id, n.superseding_doc_id, \
                 n.effective_at, n.recorded_at \
                 ORDER BY n.key SKIP $offset LIMIT $limit",
                serde_json::json!({ "offset": offset as i64, "limit": limit as i64 }),
            )
        };
        match rows {
            Err(e) if e.to_string().contains("does not exist") => Ok(Vec::new()),
            other => other,
        }
    }

    /// Whether the `DocSupersession` table exists (a database opened without the schema step has
    /// none).
    pub fn has_doc_supersession_table(&self) -> bool {
        self.query_params(
            "MATCH (d:DocSupersession) RETURN d.key LIMIT 0",
            serde_json::json!({}),
        )
        .is_ok()
    }

    /// Deletes the `DocSupersession` records of the given groups (group purge, issue #707).
    pub fn delete_doc_supersessions_by_group_ids(&self, group_ids: &[&str]) -> Result<(), Error> {
        if group_ids.is_empty() {
            return Ok(());
        }
        self.exec_params(
            "MATCH (d:DocSupersession) WHERE d.group_id IN $gids DELETE d",
            serde_json::json!({ "gids": group_ids }),
        )
    }

    // ── Document revisions (issue #785, ADR-0785) ─────────────────────────────

    /// Creates the `DocRevision` row of a committed revision. `MERGE ... ON CREATE SET` on the
    /// server-minted uuid, so a replayed statement never overwrites the first row.
    pub fn insert_doc_revision(
        &self,
        rev: &crate::document::DocRevisionRecord,
    ) -> Result<(), Error> {
        self.exec_params(
            "MERGE (r:DocRevision {uuid: $uuid}) \
             ON CREATE SET r.group_id = $group_id, r.doc_id = $doc_id, r.title = $title, \
             r.source_path = $source_path, r.origin = $origin, r.effective_at = $effective_at, \
             r.committed_at = $committed_at, r.reference_time = $reference_time, \
             r.attributes = $attributes, r.content_hash = $content_hash, r.byte_len = $byte_len, \
             r.chunker_version = $chunker_version, r.chunk_names = $chunk_names, \
             r.previous_revision_id = $previous_revision_id",
            serde_json::json!({
                "uuid": rev.revision_id,
                "group_id": rev.group_id,
                "doc_id": rev.doc_id,
                "title": rev.title,
                "source_path": rev.source_path,
                "origin": rev.origin,
                "effective_at": rev.effective_at,
                "committed_at": rev.committed_at,
                "reference_time": rev.reference_time,
                "attributes": rev.attributes,
                "content_hash": rev.content_hash,
                "byte_len": rev.byte_len,
                "chunker_version": rev.chunker_version,
                "chunk_names": rev.chunk_names,
                "previous_revision_id": rev.previous_revision_id,
            }),
        )
    }

    /// The latest committed revision of `(group_id, doc_id)`, if any.
    pub fn latest_doc_revision(
        &self,
        group_id: &str,
        doc_id: &str,
    ) -> Result<Option<crate::document::DocRevisionRecord>, Error> {
        let rows = match self.query_params(
            "MATCH (r:DocRevision) WHERE r.group_id = $gid AND r.doc_id = $doc_id \
             RETURN r.uuid, r.group_id, r.doc_id, r.title, r.source_path, r.origin, \
             r.effective_at, r.committed_at, r.reference_time, r.attributes, r.content_hash, \
             r.byte_len, r.chunker_version, r.chunk_names, r.previous_revision_id \
             ORDER BY r.committed_at DESC, r.uuid DESC LIMIT 1",
            serde_json::json!({ "gid": group_id, "doc_id": doc_id }),
        ) {
            Err(e) if e.to_string().contains("does not exist") => return Ok(None),
            other => other?,
        };
        Ok(rows.first().map(|r| doc_revision_from_row(r)))
    }

    /// Every live (not superseded) episode of `(group_id, doc_id)` with the columns the
    /// document-mode baseline needs (issue #785), plus the doc-less chunk-mode episodes that
    /// belong to the document by exact source identity (issue #1055, ADR-1055).
    ///
    /// The second set is the mode-transition fallback: live, chunk-eligible episodes of the same
    /// group with no `doc_id` whose stored `source_file` is byte-equal to `doc_id`, or — for
    /// legacy rows with no stored `source_file` — that the #853 legacy rule attributes to it
    /// ([`crate::source_identity::episode_matches_source`], the rule `knowledge_delete_by_source`
    /// uses). Never a prefix or substring match; rows with any `doc_id` and document-mode rows
    /// are never taken. Each uuid appears once.
    pub fn document_baseline_episodes(
        &self,
        group_id: &str,
        doc_id: &str,
    ) -> Result<Vec<crate::document::diff::BaselineEpisode>, Error> {
        const COLUMNS: &str = "ep.uuid, ep.name, ep.write_path, ep.revision_id, \
             ep.revision_committed_at, ep.heading_path, ep.chunk_hash, ep.byte_start, ep.content";
        let live_at = ingested_at_or_now("");
        let rows = self.query_params(
            &format!(
                "MATCH (ep:Episodic) WHERE ep.group_id = $gid AND ep.doc_id = $doc_id \
                 AND (ep.superseded_at IS NULL \
                      OR (ep.supersession_reason = 'document_removed' \
                          AND ep.superseded_at > $live_at)) \
                 RETURN {COLUMNS}"
            ),
            serde_json::json!({
                "gid": group_id,
                "doc_id": doc_id,
                "live_at": live_at,
            }),
        )?;
        let mut episodes: Vec<crate::document::diff::BaselineEpisode> =
            rows.iter().map(|r| baseline_episode_from_row(r)).collect();

        // Mode-transition fallback. An empty `doc_id` never matches anything.
        if !doc_id.is_empty() {
            let rows = self.query_params(
                &format!(
                    "MATCH (ep:Episodic) WHERE ep.group_id = $gid \
                     AND (ep.doc_id IS NULL OR ep.doc_id = '') \
                     AND (ep.write_path IS NULL OR ep.write_path = '' OR ep.write_path = 'chunk') \
                     AND (ep.superseded_at IS NULL \
                          OR (ep.supersession_reason = 'document_removed' \
                              AND ep.superseded_at > $live_at)) \
                     AND (ep.source_file = $src \
                          OR ((ep.source_file IS NULL OR ep.source_file = '') \
                              AND (ep.source_description = $src \
                                   OR ep.source_description STARTS WITH $prefix))) \
                     RETURN {COLUMNS}, ep.source_file, ep.source_description"
                ),
                serde_json::json!({
                    "gid": group_id,
                    "src": doc_id,
                    "prefix": format!("{doc_id}:"),
                    "live_at": live_at,
                }),
            )?;
            let mut seen: std::collections::HashSet<String> =
                episodes.iter().map(|e| e.uuid.clone()).collect();
            for row in &rows {
                let source_file = value_as_optional_string(&row[9]);
                let write_path = value_as_optional_string(&row[2]);
                if !crate::source_identity::episode_matches_source(
                    source_file.as_deref(),
                    &value_as_string(&row[10]),
                    &value_as_string(&row[1]),
                    write_path.as_deref(),
                    doc_id,
                ) {
                    continue;
                }
                let ep = baseline_episode_from_row(row);
                if seen.insert(ep.uuid.clone()) {
                    episodes.push(ep);
                }
            }
        }
        Ok(episodes)
    }

    /// The pending (uncommitted) document unit episodes of `(group_id, doc_id)` left by earlier
    /// attempts (issue #998): written by the document path, stamped with a revision, never
    /// committed, not superseded. The adoption pool and the reclaim set.
    pub fn document_pending_episodes(
        &self,
        group_id: &str,
        doc_id: &str,
    ) -> Result<Vec<crate::document::adopt::PendingEpisode>, Error> {
        let rows = self.query_params(
            "MATCH (ep:Episodic) WHERE ep.group_id = $gid AND ep.doc_id = $doc_id \
             AND ep.write_path = $write_path AND ep.revision_id IS NOT NULL \
             AND ep.revision_committed_at IS NULL AND ep.superseded_at IS NULL \
             RETURN ep.uuid, ep.content, ep.chunk_hash, ep.extraction_fingerprint, ep.ingested_at",
            serde_json::json!({
                "gid": group_id,
                "doc_id": doc_id,
                "write_path": crate::types::WRITE_PATH_DOCUMENT,
            }),
        )?;
        Ok(rows
            .into_iter()
            .map(|r| crate::document::adopt::PendingEpisode {
                uuid: value_as_string(&r[0]),
                content: value_as_string(&r[1]),
                chunk_hash: value_as_optional_string(&r[2]).unwrap_or_default(),
                fingerprint: value_as_optional_string(&r[3]).filter(|f| !f.is_empty()),
                ingested_at_us: match &r[4] {
                    lbug::Value::Null(_) => 0,
                    other => value_as_timestamp_micros(other),
                },
            })
            .collect())
    }

    /// Re-stamps one pending episode an ingest **adopted** from an earlier abandoned attempt
    /// (issue #998): everything a freshly extracted unit of the committing revision would carry
    /// that differs from the earlier attempt — the revision, its span and heading path in this
    /// revision, and the name-derived columns (an `added` chunk is minted a new name every
    /// attempt). The text, graph rows, fingerprint and `ingested_at` stay. Fixed values keyed by
    /// uuid, so a replayed statement is idempotent.
    #[allow(clippy::too_many_arguments)]
    pub fn restamp_adopted_episode(
        &self,
        uuid: &str,
        revision_id: &str,
        name: &str,
        byte_start: i64,
        byte_end: i64,
        heading_path: &[String],
        source_description: &str,
        source_file: &str,
    ) -> Result<(), Error> {
        self.exec_params(
            "MATCH (ep:Episodic) WHERE ep.uuid = $uuid AND ep.superseded_at IS NULL \
             SET ep.revision_id = $revision_id, ep.name = $name, ep.chunk_id = $name, \
             ep.byte_start = $byte_start, ep.byte_end = $byte_end, \
             ep.heading_path = $heading_path, ep.source_description = $source_description, \
             ep.source_file = $source_file",
            serde_json::json!({
                "uuid": uuid,
                "revision_id": revision_id,
                "name": name,
                "byte_start": byte_start,
                "byte_end": byte_end,
                "heading_path": heading_path,
                "source_description": source_description,
                "source_file": source_file,
            }),
        )
    }

    /// Re-stamps one live episode of an **unchanged** chunk with the committing revision's id,
    /// its span in that revision's content and its current heading path (issue #785). The text
    /// is identical (same content hash), so only its position and context moved; without this a
    /// carried-forward episode would keep a span into an older revision the client no longer
    /// holds. `revision_committed_at` is deliberately left alone: the episode has been believed
    /// since its own commit, and belief history must not move. Fixed values keyed by uuid, so a
    /// replayed statement is idempotent.
    pub fn restamp_carried_episode(
        &self,
        uuid: &str,
        revision_id: &str,
        byte_start: i64,
        byte_end: i64,
        heading_path: &[String],
    ) -> Result<(), Error> {
        self.exec_params(
            "MATCH (ep:Episodic) WHERE ep.uuid = $uuid AND ep.superseded_at IS NULL \
             SET ep.revision_id = $revision_id, ep.byte_start = $byte_start, \
             ep.byte_end = $byte_end, ep.heading_path = $heading_path",
            serde_json::json!({
                "uuid": uuid,
                "revision_id": revision_id,
                "byte_start": byte_start,
                "byte_end": byte_end,
                "heading_path": heading_path,
            }),
        )
    }

    /// Stamps a revision's episodes committed at `committed_at` (issue #785). Guarded on
    /// `revision_committed_at IS NULL`, so a replayed statement never moves the instant.
    pub fn mark_revision_committed(
        &self,
        uuids: &[String],
        revision_committed_at: &str,
    ) -> Result<(), Error> {
        if uuids.is_empty() {
            return Ok(());
        }
        self.exec_params(
            "MATCH (ep:Episodic) WHERE ep.uuid IN $uuids AND ep.revision_committed_at IS NULL \
             SET ep.revision_committed_at = $revision_committed_at",
            serde_json::json!({ "uuids": uuids, "revision_committed_at": revision_committed_at }),
        )
    }

    /// Whether the `DocRevision` table exists.
    pub fn has_doc_revision_table(&self) -> bool {
        self.query_params(
            "MATCH (r:DocRevision) RETURN r.uuid LIMIT 0",
            serde_json::json!({}),
        )
        .is_ok()
    }

    /// Deletes the `DocRevision` rows of the given groups (group purge, issue #785).
    pub fn delete_doc_revisions_by_group_ids(&self, group_ids: &[&str]) -> Result<(), Error> {
        if group_ids.is_empty() {
            return Ok(());
        }
        self.exec_params(
            "MATCH (r:DocRevision) WHERE r.group_id IN $gids DELETE r",
            serde_json::json!({ "gids": group_ids }),
        )
    }

    /// Page of `DocRevision` rows for dump, in [`doc_revision_from_row`]'s column order.
    pub(crate) fn dump_doc_revision_page(
        &self,
        group_id: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Vec<lbug::Value>>, Error> {
        const COLS: &str = "RETURN r.uuid, r.group_id, r.doc_id, r.title, r.source_path, \
             r.origin, r.effective_at, r.committed_at, r.reference_time, r.attributes, \
             r.content_hash, r.byte_len, r.chunker_version, r.chunk_names, \
             r.previous_revision_id ORDER BY r.uuid SKIP $offset LIMIT $limit";
        let rows = match group_id {
            Some(gid) => self.query_params(
                &format!("MATCH (r:DocRevision) WHERE r.group_id = $gid {COLS}"),
                serde_json::json!({ "gid": gid, "offset": offset as i64, "limit": limit as i64 }),
            ),
            None => self.query_params(
                &format!("MATCH (r:DocRevision) {COLS}"),
                serde_json::json!({ "offset": offset as i64, "limit": limit as i64 }),
            ),
        };
        match rows {
            Err(e) if e.to_string().contains("does not exist") => Ok(Vec::new()),
            other => other,
        }
    }

    /// `knowledge_mark_chunk_removed`'s storage half: supersedes every live episode named
    /// `chunk_id` in each of `group_ids` with reason `chunk_removed`, one group at a time, and
    /// returns the superseded UUIDs alongside a [`GroupedMutations`] bucketing each group's
    /// mutations (the shape of [`Self::remove_episodes_by_chunk_id`], whose explicit-deletion
    /// contract this deliberately does not change). Deletes nothing.
    pub fn supersede_chunk_episodes(
        &self,
        chunk_id: &str,
        group_ids: &[&str],
        superseded_at: &str,
    ) -> Result<(Vec<String>, GroupedMutations), Error> {
        if group_ids.is_empty() {
            return Err(Error::Ipc(
                "supersede_chunk_episodes requires a non-empty group_ids".to_string(),
            ));
        }
        let mut grouped: GroupedMutations = GroupedMutations::new();
        let mut all_uuids: Vec<String> = Vec::new();
        for gid in group_ids {
            let uuids = self.live_episode_uuids_for_chunk(chunk_id, gid, &[], superseded_at)?;
            if uuids.is_empty() {
                continue;
            }
            self.supersede_episodes_by_uuids(&uuids, superseded_at, None, "chunk_removed")?;
            self.drain_mutations_into(&mut grouped, gid);
            all_uuids.extend(uuids);
        }
        Ok((all_uuids, grouped))
    }

    /// Belief-relevant columns for the given edge UUIDs (one batched lookup, keyed by uuid so the
    /// group scoping of whatever read produced the UUIDs carries over).
    pub fn get_edge_belief_rows(
        &self,
        uuids: &[String],
    ) -> Result<std::collections::HashMap<String, crate::belief::EdgeBeliefRow>, Error> {
        let mut out = std::collections::HashMap::new();
        if uuids.is_empty() {
            return Ok(out);
        }
        let rows = self.query_params(
            "MATCH (rn:RelatesToNode_) WHERE rn.uuid IN $uuids \
             RETURN rn.uuid, rn.ingested_at, rn.episodes, rn.warrant, rn.valid_at_source",
            serde_json::json!({ "uuids": uuids }),
        )?;
        for r in rows {
            let uuid = value_as_string(&r[0]);
            let ingested = match &r[1] {
                lbug::Value::Null(_) => None,
                other => Some(value_as_timestamp_micros(other)),
            };
            out.insert(
                uuid.clone(),
                crate::belief::EdgeBeliefRow {
                    uuid,
                    ingested_at_us: ingested,
                    episodes: value_as_str_list(&r[2]),
                    warrant: value_as_optional_string(&r[3]),
                    valid_at_source: value_as_optional_string(&r[4]),
                },
            );
        }
        Ok(out)
    }

    /// Supersession state for the given episode UUIDs. A UUID absent from the result no longer
    /// exists (hard-deleted).
    pub fn get_episode_supersession(
        &self,
        uuids: &[String],
    ) -> Result<std::collections::HashMap<String, crate::belief::EpisodeSupersession>, Error> {
        let mut out = std::collections::HashMap::new();
        if uuids.is_empty() {
            return Ok(out);
        }
        let rows = self.query_params(
            "MATCH (ep:Episodic) WHERE ep.uuid IN $uuids \
             RETURN ep.uuid, ep.superseded_at, ep.superseded_by_kind, ep.superseded_by, \
             ep.supersession_reason, ep.group_id, ep.doc_id, ep.revision_id, \
             ep.revision_committed_at",
            serde_json::json!({ "uuids": uuids }),
        )?;
        for r in rows {
            out.insert(
                value_as_string(&r[0]),
                episode_supersession_from_cols(&r[1..=8]),
            );
        }
        Ok(out)
    }

    /// Supersession state **and** source identity of the given episode UUIDs, in one batched
    /// lookup (`knowledge_walk` `include_provenance`, #860). A UUID absent from the result no
    /// longer exists (hard-deleted). `source_file` is `None` on legacy rows (#853).
    pub fn get_episode_provenance(
        &self,
        uuids: &[String],
    ) -> Result<std::collections::HashMap<String, EpisodeProvenance>, Error> {
        let mut out = std::collections::HashMap::new();
        if uuids.is_empty() {
            return Ok(out);
        }
        let rows = self.query_params(
            "MATCH (ep:Episodic) WHERE ep.uuid IN $uuids \
             RETURN ep.uuid, ep.superseded_at, ep.superseded_by_kind, ep.superseded_by, \
             ep.supersession_reason, ep.group_id, ep.doc_id, ep.revision_id, \
             ep.revision_committed_at, ep.source_file, ep.source_description",
            serde_json::json!({ "uuids": uuids }),
        )?;
        for r in rows {
            let superseded = match &r[1] {
                lbug::Value::Null(_) => None,
                other => Some(value_as_timestamp_micros(other)),
            };
            let sup = crate::belief::EpisodeSupersession {
                superseded_at_us: superseded,
                kind: value_as_optional_string(&r[2]),
                superseded_by: value_as_optional_string(&r[3]),
                reason: value_as_optional_string(&r[4]),
                group_id: value_as_string(&r[5]),
                doc_id: value_as_optional_string(&r[6]),
                revision_id_present: value_as_optional_string(&r[7]).is_some(),
                revision_committed_at_us: match &r[8] {
                    lbug::Value::Null(_) => None,
                    other => Some(value_as_timestamp_micros(other)),
                },
            };
            out.insert(
                value_as_string(&r[0]),
                EpisodeProvenance {
                    supersession: sup,
                    source_file: value_as_optional_string(&r[9]),
                    source_description: value_as_optional_string(&r[10]).unwrap_or_default(),
                },
            );
        }
        Ok(out)
    }

    /// `source_description` of the given episode UUIDs, in batched lookups of at most 200 UUIDs
    /// (issue #960). A UUID absent from the result no longer exists (hard-deleted); a NULL
    /// description comes back as `""`. Deliberately applies no live-episode filter: a superseded
    /// episode that is still stored keeps its description.
    pub fn get_episode_source_descriptions(
        &self,
        uuids: &[String],
    ) -> Result<HashMap<String, String>, Error> {
        let mut out = HashMap::new();
        for chunk in uuids.chunks(200) {
            let rows = self.query_params(
                "MATCH (ep:Episodic) WHERE ep.uuid IN $uuids \
                 RETURN ep.uuid, ep.source_description",
                serde_json::json!({ "uuids": chunk }),
            )?;
            for r in rows {
                out.insert(
                    value_as_string(&r[0]),
                    value_as_optional_string(&r[1]).unwrap_or_default(),
                );
            }
        }
        Ok(out)
    }

    // ── Episode origin (issue #752, ADR-0752) ─────────────────────────────────

    /// Origin, document and supersession state of the given episodes (one batched, uuid-keyed
    /// lookup). A UUID absent from the result no longer exists (hard-deleted).
    pub fn get_episode_origin_info(
        &self,
        uuids: &[String],
    ) -> Result<HashMap<String, crate::origin::EpisodeOriginInfo>, Error> {
        let mut out = HashMap::new();
        if uuids.is_empty() {
            return Ok(out);
        }
        let rows = self.query_params(
            "MATCH (ep:Episodic) WHERE ep.uuid IN $uuids \
             RETURN ep.uuid, coalesce(ep.origin, ''), ep.doc_id, ep.superseded_at, ep.group_id, \
             ep.revision_id, ep.revision_committed_at",
            serde_json::json!({ "uuids": uuids }),
        )?;
        for r in rows {
            out.insert(
                value_as_string(&r[0]),
                episode_origin_info_from_cols(&r[1], &r[2], &r[3], &r[4], &r[5], &r[6]),
            );
        }
        Ok(out)
    }

    /// The distinct origins already recorded for episodes of `doc_id` in `group_id` (superseded
    /// episodes included: a document has one origin for its whole life, FR-013).
    ///
    /// Pending document-mode episodes (issue #785: `revision_id` set, `revision_committed_at`
    /// NULL) are excluded. They come from a revision that never committed, so they were never
    /// believed. Counting them would let one failed first ingest fix the document's origin for
    /// good, and a retry with the correct origin would then be refused.
    pub fn origins_for_doc(
        &self,
        group_id: &str,
        doc_id: &str,
    ) -> Result<Vec<crate::origin::Origin>, Error> {
        let rows = self.query_params(
            "MATCH (ep:Episodic) WHERE ep.group_id = $gid AND ep.doc_id = $doc_id \
             AND (ep.revision_id IS NULL OR ep.revision_committed_at IS NOT NULL) \
             RETURN DISTINCT coalesce(ep.origin, '')",
            serde_json::json!({ "gid": group_id, "doc_id": doc_id }),
        )?;
        let mut out: Vec<crate::origin::Origin> = Vec::new();
        for r in rows {
            let o = crate::origin::Origin::from_stored(Some(&value_as_string(&r[0])));
            if !out.contains(&o) {
                out.push(o);
            }
        }
        Ok(out)
    }

    /// Already-ingested episodes of `group_id` that could carry `target` (a lowercase, normalised
    /// note ID) as their source ID: a `doc_id` or source description mentioning `target`, or a chunk
    /// id starting `target#`. A pre-filter only — the caller derives the real source IDs
    /// from the rows ([`crate::source_id::known_source_ids_of_rows`]) and compares them exactly.
    /// Uncommitted revisions (never believed) are excluded; superseded episodes still count, since
    /// the note was ingested. Case-insensitive via `lower()` (stored IDs may be mixed-case).
    /// Capped, because one match is enough to know a note. The substring predicates over-match
    /// (`note-1` also matches `note-10`, `xnote-1`), so rows that look like an exact source ID —
    /// `doc_id = target`, a name starting `target#`, or a source description whose file stem starts
    /// `target` — are ordered first; a crowd of near-misses therefore cannot push the real note out
    /// of the cap.
    pub fn episode_id_rows_for_target(
        &self,
        group_id: &str,
        target: &str,
    ) -> Result<Vec<crate::source_id::EpisodeIdRow>, Error> {
        let rows = self.query_params(
            "MATCH (ep:Episodic) WHERE ep.group_id = $gid \
             AND (ep.revision_id IS NULL OR ep.revision_committed_at IS NOT NULL) \
             AND (lower(coalesce(ep.doc_id, '')) CONTAINS $t \
                  OR lower(ep.name) STARTS WITH $tp \
                  OR lower(ep.source_description) CONTAINS $t) \
             RETURN ep.name, ep.source_description, coalesce(ep.doc_id, ''), ep.write_path \
             ORDER BY CASE WHEN lower(coalesce(ep.doc_id, '')) = $t \
                            OR lower(ep.name) STARTS WITH $tp \
                            OR lower(ep.source_description) STARTS WITH $td \
                            OR lower(ep.source_description) STARTS WITH $tc \
                            OR lower(ep.source_description) CONTAINS $sd \
                            OR lower(ep.source_description) CONTAINS $sc \
                       THEN 0 ELSE 1 END \
             LIMIT 50",
            serde_json::json!({
                "gid": group_id,
                "t": target,
                "tp": format!("{target}#"),
                "td": format!("{target}."),
                "tc": format!("{target}:"),
                "sd": format!("/{target}."),
                "sc": format!("/{target}:"),
            }),
        )?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let doc = value_as_string(&r[2]);
                let wp = value_as_string(&r[3]);
                crate::source_id::EpisodeIdRow {
                    name: value_as_string(&r[0]),
                    source_description: value_as_string(&r[1]),
                    doc_id: if doc.is_empty() { None } else { Some(doc) },
                    is_chunk_path: crate::types::write_path_is_chunk_eligible(if wp.is_empty() {
                        None
                    } else {
                        Some(wp.as_str())
                    }),
                }
            })
            .collect())
    }

    /// Origins of the episodes of `group_id` named `chunk_id` that are live at `as_of` (the same
    /// predicate as [`Self::live_episode_uuids_for_chunk`]).
    pub fn live_origins_for_chunk(
        &self,
        chunk_id: &str,
        group_id: &str,
        as_of: &str,
    ) -> Result<Vec<crate::origin::Origin>, Error> {
        let uuids = self.live_episode_uuids_for_chunk(chunk_id, group_id, &[], as_of)?;
        let info = self.get_episode_origin_info(&uuids)?;
        Ok(info.values().map(|i| i.origin).collect())
    }

    /// `write_path` of each given episode (issue #292); `None` for a NULL (pre-marker) column.
    /// Not part of any episode read: it exists for administration and tests.
    pub fn get_episode_write_paths(
        &self,
        uuids: &[String],
    ) -> Result<HashMap<String, Option<String>>, Error> {
        if uuids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = self.query_params(
            "MATCH (ep:Episodic) WHERE ep.uuid IN $uuids RETURN ep.uuid, ep.write_path",
            serde_json::json!({ "uuids": uuids }),
        )?;
        Ok(rows
            .into_iter()
            .map(|r| (value_as_string(&r[0]), value_as_optional_string(&r[1])))
            .collect())
    }

    /// Origins of the live episodes a chunk revise could supersede: like
    /// [`Self::live_origins_for_chunk`] but restricted to the chunk-eligible rows (issue #292), so
    /// a foreign same-named episode never makes a revise refuse.
    pub fn live_revisable_origins_for_chunk(
        &self,
        chunk_id: &str,
        group_id: &str,
        as_of: &str,
    ) -> Result<Vec<crate::origin::Origin>, Error> {
        let lineage = self.live_chunk_lineage_for_chunk(chunk_id, group_id, &[], as_of)?;
        let info = self.get_episode_origin_info(&lineage.eligible)?;
        Ok(info.values().map(|i| i.origin).collect())
    }

    /// Origin rows of the episodes that mention each of `entity_uuids`
    /// (`Episodic-[:MENTIONS]->Entity`): `(entity uuid, episode uuid, info)`.
    pub fn entity_mention_origins(
        &self,
        entity_uuids: &[String],
    ) -> Result<Vec<(String, String, crate::origin::EpisodeOriginInfo)>, Error> {
        Ok(self
            .entity_mention_rows(entity_uuids)?
            .into_iter()
            .map(|r| (r.entity_uuid, r.episode_uuid, r.info))
            .collect())
    }

    /// Like [`Self::entity_mention_origins`] but also carrying the episode's description, stored
    /// source file and creation time — what `find_entities`' `include_episodes` needs (issue
    /// #857). One batched query for all of `entity_uuids`, never one per entity.
    pub fn entity_mention_rows(&self, entity_uuids: &[String]) -> Result<Vec<MentionRow>, Error> {
        if entity_uuids.is_empty() {
            return Ok(vec![]);
        }
        let rows = self.query_params(
            "MATCH (ep:Episodic)-[:MENTIONS]->(n:Entity) WHERE n.uuid IN $uuids \
             RETURN DISTINCT n.uuid, ep.uuid, coalesce(ep.origin, ''), ep.doc_id, \
             ep.superseded_at, ep.group_id, ep.source_description, ep.source_file, \
             ep.created_at, ep.revision_id, ep.revision_committed_at",
            serde_json::json!({ "uuids": entity_uuids }),
        )?;
        Ok(rows
            .into_iter()
            .map(|r| MentionRow {
                entity_uuid: value_as_string(&r[0]),
                episode_uuid: value_as_string(&r[1]),
                info: episode_origin_info_from_cols(&r[2], &r[3], &r[4], &r[5], &r[9], &r[10]),
                source_description: value_as_string(&r[6]),
                source_file: value_as_optional_string(&r[7]).filter(|f| !f.is_empty()),
                created_at_us: value_as_timestamp_micros(&r[8]),
            })
            .collect())
    }

    /// Entities among `entity_uuids` with at least one live primary or external mention — the
    /// set a derived or answer episode may not rewrite or merge into (FR-010).
    pub fn entities_with_corroborating_mention(
        &self,
        entity_uuids: &[String],
        as_of_us: i64,
    ) -> Result<std::collections::HashSet<String>, Error> {
        Ok(self
            .entity_mention_origins(entity_uuids)?
            .into_iter()
            // Write-side guard: deliberately the supersession-only predicate, so a *pending*
            // primary revision (about to become live at commit) still shields the entity
            // (issue #883, ADR-0857 addendum).
            .filter(|(_, _, i)| i.origin.is_corroborating() && i.is_unsuperseded(as_of_us))
            .map(|(e, _, _)| e)
            .collect())
    }

    /// Edges sharing `(group, source entity, target entity, name)` with any of `keys`' edges —
    /// the read-time "same fact" equivalence class (ADR-0752): `(edge uuid, group, source,
    /// target, name, producing episodes)`. Over-matches on the src×dst cross product are filtered
    /// by the caller.
    pub fn sibling_edge_rows(
        &self,
        group_ids: &[String],
        source_uuids: &[String],
        target_uuids: &[String],
    ) -> Result<Vec<SiblingEdgeRow>, Error> {
        if group_ids.is_empty() || source_uuids.is_empty() || target_uuids.is_empty() {
            return Ok(vec![]);
        }
        let rows = self.query_params(
            "MATCH (src:Entity)-[:RELATES_TO]->(rn:RelatesToNode_)-[:RELATES_TO]->(dst:Entity) \
             WHERE rn.group_id IN $gids AND src.uuid IN $srcs AND dst.uuid IN $dsts \
             RETURN rn.uuid, rn.group_id, src.uuid, dst.uuid, rn.name, rn.episodes",
            serde_json::json!({
                "gids": group_ids, "srcs": source_uuids, "dsts": target_uuids,
            }),
        )?;
        Ok(rows
            .into_iter()
            .map(|r| SiblingEdgeRow {
                uuid: value_as_string(&r[0]),
                group_id: value_as_string(&r[1]),
                source_uuid: value_as_string(&r[2]),
                target_uuid: value_as_string(&r[3]),
                name: value_as_string(&r[4]),
                episodes: value_as_str_list(&r[5]),
            })
            .collect())
    }

    /// Every episode of `group_id` with the columns a stamp rule selects on (no content, no
    /// embedding), ordered by uuid. An admin-only full scan.
    pub fn stamp_candidates(&self, group_id: &str) -> Result<Vec<StampCandidate>, Error> {
        let rows = self.query_params(
            "MATCH (ep:Episodic) WHERE ep.group_id = $gid \
             RETURN ep.uuid, ep.doc_id, coalesce(ep.origin, ''), ep.source_description, \
             ep.attributes ORDER BY ep.uuid",
            serde_json::json!({ "gid": group_id }),
        )?;
        Ok(rows
            .into_iter()
            .map(|r| StampCandidate {
                uuid: value_as_string(&r[0]),
                doc_id: value_as_optional_string(&r[1]),
                origin: crate::origin::Origin::from_stored(Some(&value_as_string(&r[2]))),
                source_description: value_as_string(&r[3]),
                attributes: value_as_string(&r[4]),
            })
            .collect())
    }

    /// Sets `origin` on the given episodes. uuid-keyed and fixed-valued, so replaying it (also
    /// over an overlapping tail range) is idempotent. No LLM or embedding is involved.
    pub fn stamp_origin(
        &self,
        uuids: &[String],
        origin: crate::origin::Origin,
    ) -> Result<(), Error> {
        if uuids.is_empty() {
            return Ok(());
        }
        self.exec_params(
            "MATCH (ep:Episodic) WHERE ep.uuid IN $uuids SET ep.origin = $origin",
            serde_json::json!({ "uuids": uuids, "origin": origin.as_str() }),
        )
    }

    // ── Document move (issue #903, ADR-0903) ───────────────────────────────────

    /// Every episode of `group_id` (all groups when `None`) as the identity columns a move
    /// matches and rewrites — no content, no embedding — flagged `live` by the
    /// `delete_by_source` live predicate. A document's superseded revisions are part of its
    /// history and move with it, so they are returned too (`group_id = None` is used only to tell
    /// a cross-group request from an unknown source). Ordered by uuid.
    pub fn move_candidates(
        &self,
        group_id: Option<&str>,
        live_at: &str,
    ) -> Result<Vec<MoveCandidate>, Error> {
        let group_pred = if group_id.is_some() {
            "ep.group_id = $gid AND "
        } else {
            ""
        };
        let mut params = serde_json::json!({ "live_at": live_at });
        if let Some(g) = group_id {
            params["gid"] = serde_json::json!(g);
        }
        let live: HashSet<String> = self
            .query_params(
                &format!(
                    "MATCH (ep:Episodic) WHERE {group_pred}{LIVE_EPISODE_PREDICATE} \
                     RETURN ep.uuid"
                ),
                params.clone(),
            )?
            .into_iter()
            .map(|r| value_as_string(&r[0]))
            .collect();
        let cypher = format!(
            "MATCH (ep:Episodic) WHERE {group_pred}true \
             RETURN ep.uuid, ep.group_id, ep.doc_id, ep.source_file, ep.source_description, \
             ep.name, ep.chunk_id, ep.write_path ORDER BY ep.uuid"
        );
        Ok(self
            .query_params(&cypher, params)?
            .into_iter()
            .map(|r| {
                let uuid = value_as_string(&r[0]);
                MoveCandidate {
                    live: live.contains(&uuid),
                    uuid,
                    group_id: value_as_string(&r[1]),
                    doc_id: value_as_optional_string(&r[2]).filter(|s| !s.is_empty()),
                    source_file: value_as_optional_string(&r[3]).filter(|s| !s.is_empty()),
                    source_description: value_as_string(&r[4]),
                    name: value_as_string(&r[5]),
                    chunk_id: value_as_optional_string(&r[6]).filter(|s| !s.is_empty()),
                    write_path: value_as_optional_string(&r[7]),
                }
            })
            .collect())
    }

    /// Sets the changed identity columns of one episode to their final values. uuid-keyed and
    /// fixed-valued (never derived from the current row), so replaying it — also over an
    /// overlapping tail range — is idempotent. Only columns the move changes are `SET`, so every
    /// bound value is a concrete string (no untyped NULL parameter).
    pub fn rekey_episode(&self, uuid: &str, change: &EpisodeRekey) -> Result<(), Error> {
        let mut sets: Vec<&str> = Vec::new();
        let mut params = serde_json::json!({ "uuid": uuid });
        for (col, val) in [
            ("doc_id", &change.doc_id),
            ("source_file", &change.source_file),
            ("source_description", &change.source_description),
            ("name", &change.name),
            ("chunk_id", &change.chunk_id),
        ] {
            if let Some(v) = val {
                sets.push(col);
                params[col] = serde_json::json!(v);
            }
        }
        if sets.is_empty() {
            return Ok(());
        }
        let set_clause = sets
            .iter()
            .map(|c| format!("ep.{c} = ${c}"))
            .collect::<Vec<_>>()
            .join(", ");
        self.exec_params(
            &format!("MATCH (ep:Episodic) WHERE ep.uuid = $uuid SET {set_clause}"),
            params,
        )
    }

    /// The identity-bearing columns of every `DocRevision` row of `(group_id, doc_id)`.
    pub fn doc_revision_rows_for_doc(
        &self,
        group_id: &str,
        doc_id: &str,
    ) -> Result<Vec<DocRevisionKeys>, Error> {
        let rows = match self.query_params(
            "MATCH (r:DocRevision) WHERE r.group_id = $gid AND r.doc_id = $doc_id \
             RETURN r.uuid, r.source_path, r.chunk_names ORDER BY r.uuid",
            serde_json::json!({ "gid": group_id, "doc_id": doc_id }),
        ) {
            Err(e) if e.to_string().contains("does not exist") => return Ok(Vec::new()),
            other => other?,
        };
        Ok(rows
            .into_iter()
            .map(|r| DocRevisionKeys {
                uuid: value_as_string(&r[0]),
                source_path: value_as_optional_string(&r[1]),
                chunk_names: value_as_str_list(&r[2]),
            })
            .collect())
    }

    /// The document-level state `(group_id, doc_id)` carries outside `Episodic`, for every id in
    /// `doc_ids` at once (a folder rename is hundreds of destinations, so this is four queries,
    /// not four per move): `DocRevision` rows, a `DocSupersession` record as the superseded
    /// and as the superseding document, and episodes whose `superseded_by` names it. Ids with no
    /// such state are absent from the map. A missing table (a graph that never used the feature)
    /// reads as no state.
    pub fn destination_doc_state(
        &self,
        group_id: &str,
        doc_ids: &[String],
    ) -> Result<HashMap<String, DestDocState>, Error> {
        let mut out: HashMap<String, DestDocState> = HashMap::new();
        if doc_ids.is_empty() {
            return Ok(out);
        }
        let params = serde_json::json!({ "gid": group_id, "ids": doc_ids });
        let mut read =
            |cypher: &str, bump: &mut dyn FnMut(&mut DestDocState)| -> Result<(), Error> {
                let rows = match self.query_params(cypher, params.clone()) {
                    Err(e) if e.to_string().contains("does not exist") => return Ok(()),
                    other => other?,
                };
                for r in rows {
                    bump(out.entry(value_as_string(&r[0])).or_default());
                }
                Ok(())
            };
        read(
            "MATCH (r:DocRevision) WHERE r.group_id = $gid AND r.doc_id IN $ids RETURN r.doc_id",
            &mut |st| st.revisions += 1,
        )?;
        read(
            "MATCH (d:DocSupersession) WHERE d.group_id = $gid AND d.superseded_doc_id IN $ids \
             RETURN d.superseded_doc_id",
            &mut |st| st.superseded_record = true,
        )?;
        read(
            "MATCH (d:DocSupersession) WHERE d.group_id = $gid AND d.superseding_doc_id IN $ids \
             RETURN d.superseding_doc_id",
            &mut |st| st.superseding_records += 1,
        )?;
        read(
            "MATCH (ep:Episodic) WHERE ep.group_id = $gid AND ep.superseded_by_kind = 'document' \
             AND ep.superseded_by IN $ids RETURN ep.superseded_by",
            &mut |st| st.superseded_by_episodes += 1,
        )?;
        Ok(out)
    }

    /// Re-keys one `DocRevision` row to its final `doc_id`, `source_path` and `chunk_names`
    /// (uuid-keyed, fixed-valued).
    pub fn rekey_doc_revision(
        &self,
        uuid: &str,
        doc_id: &str,
        source_path: Option<&str>,
        chunk_names: &[String],
    ) -> Result<(), Error> {
        match source_path {
            Some(sp) => self.exec_params(
                "MATCH (r:DocRevision) WHERE r.uuid = $uuid \
                 SET r.doc_id = $doc_id, r.source_path = $source_path, \
                 r.chunk_names = $chunk_names",
                serde_json::json!({
                    "uuid": uuid, "doc_id": doc_id, "source_path": sp, "chunk_names": chunk_names,
                }),
            ),
            None => self.exec_params(
                "MATCH (r:DocRevision) WHERE r.uuid = $uuid \
                 SET r.doc_id = $doc_id, r.chunk_names = $chunk_names",
                serde_json::json!({
                    "uuid": uuid, "doc_id": doc_id, "chunk_names": chunk_names,
                }),
            ),
        }
    }

    /// Deletes the `DocSupersession` record keyed by `(group_id, superseded_doc_id)`. Used with
    /// [`Self::create_doc_supersession`] to re-key a record: its primary key is derived from the
    /// superseded `doc_id`, and a primary key cannot be `SET`.
    pub fn delete_doc_supersession(
        &self,
        group_id: &str,
        superseded_doc_id: &str,
    ) -> Result<(), Error> {
        self.exec_params(
            "MATCH (d:DocSupersession) WHERE d.key = $key DELETE d",
            serde_json::json!({ "key": doc_supersession_key(group_id, superseded_doc_id) }),
        )
    }

    /// Points the `DocSupersession` record of `superseded_doc_id` at a new superseding document
    /// (uuid-free but fixed-valued: keyed by the record's primary key).
    pub fn set_doc_supersession_superseding(
        &self,
        group_id: &str,
        superseded_doc_id: &str,
        superseding_doc_id: &str,
    ) -> Result<(), Error> {
        self.exec_params(
            "MATCH (d:DocSupersession) WHERE d.key = $key SET d.superseding_doc_id = $superseding",
            serde_json::json!({
                "key": doc_supersession_key(group_id, superseded_doc_id),
                "superseding": superseding_doc_id,
            }),
        )
    }

    /// `DocSupersession` records of `group_id` where `doc_id` is the superseding document.
    pub fn doc_supersessions_superseded_by(
        &self,
        group_id: &str,
        doc_id: &str,
    ) -> Result<Vec<String>, Error> {
        match self.query_params(
            "MATCH (d:DocSupersession) WHERE d.group_id = $gid AND d.superseding_doc_id = $doc_id \
             RETURN d.superseded_doc_id ORDER BY d.superseded_doc_id",
            serde_json::json!({ "gid": group_id, "doc_id": doc_id }),
        ) {
            Err(e) if e.to_string().contains("does not exist") => Ok(Vec::new()),
            other => Ok(other?.into_iter().map(|r| value_as_string(&r[0])).collect()),
        }
    }

    /// UUIDs of `group_id`'s episodes whose `superseded_by` (kind `document`) is `doc_id`.
    pub fn episode_uuids_superseded_by_doc(
        &self,
        group_id: &str,
        doc_id: &str,
    ) -> Result<Vec<String>, Error> {
        let rows = self.query_params(
            "MATCH (ep:Episodic) WHERE ep.group_id = $gid AND ep.superseded_by_kind = 'document' \
             AND ep.superseded_by = $doc_id RETURN ep.uuid ORDER BY ep.uuid",
            serde_json::json!({ "gid": group_id, "doc_id": doc_id }),
        )?;
        Ok(rows.into_iter().map(|r| value_as_string(&r[0])).collect())
    }

    /// Rewrites `superseded_by` (a superseding document's `doc_id`) on the given episodes.
    pub fn set_superseded_by_doc(&self, uuids: &[String], doc_id: &str) -> Result<(), Error> {
        if uuids.is_empty() {
            return Ok(());
        }
        self.exec_params(
            "MATCH (ep:Episodic) WHERE ep.uuid IN $uuids AND ep.superseded_by_kind = 'document' \
             SET ep.superseded_by = $superseded_by",
            serde_json::json!({ "uuids": uuids, "superseded_by": doc_id }),
        )
    }

    /// The `DocSupersession` record superseded by `(group_id, superseded_doc_id)`, if any.
    pub fn doc_supersession_for(
        &self,
        group_id: &str,
        superseded_doc_id: &str,
    ) -> Result<Option<crate::belief::DocSupersessionRecord>, Error> {
        let key = (group_id.to_string(), superseded_doc_id.to_string());
        Ok(self
            .get_doc_supersessions(std::slice::from_ref(&key))?
            .remove(&key))
    }

    // ── Notebook lint scans (issue #755, ADR-0755) ────────────────────────────
    //
    // Read-only, keyset-chunked (`uuid > $after ORDER BY uuid LIMIT $limit`) scans that fill a
    // `LintSnapshot`. No content and no embedding is read; aggregation happens in Rust (the
    // pattern `origin_reads` uses) so no aggregating Cypher is needed.

    /// One chunk of episodes ordered by uuid, optionally group-scoped.
    pub fn lint_scan_episodes(
        &self,
        group_ids: Option<&[String]>,
        after: Option<&str>,
        limit: usize,
        with_attributes: bool,
    ) -> Result<Vec<crate::lint::snapshot::LintEpisode>, Error> {
        let mut preds: Vec<&str> = Vec::new();
        if group_ids.is_some() {
            preds.push("ep.group_id IN $gids");
        }
        if after.is_some() {
            preds.push("ep.uuid > $after");
        }
        let where_clause = if preds.is_empty() {
            String::new()
        } else {
            format!("WHERE {} ", preds.join(" AND "))
        };
        let attrs = if with_attributes {
            ", ep.attributes"
        } else {
            ""
        };
        let cypher = format!(
            "MATCH (ep:Episodic) {where_clause}RETURN ep.uuid, ep.group_id, ep.doc_id, \
             coalesce(ep.origin, ''), ep.superseded_at, ep.superseded_by_kind, \
             ep.supersession_reason, ep.revision_id, ep.revision_committed_at{attrs} \
             ORDER BY ep.uuid LIMIT $limit"
        );
        let mut params = serde_json::json!({ "limit": limit.min(i64::MAX as usize) as i64 });
        if let Some(g) = group_ids {
            params["gids"] = serde_json::json!(g);
        }
        if let Some(a) = after {
            params["after"] = serde_json::json!(a);
        }
        let rows = self.query_params(&cypher, params)?;
        Ok(rows
            .into_iter()
            .map(|r| crate::lint::snapshot::LintEpisode {
                uuid: value_as_string(&r[0]),
                group_id: value_as_string(&r[1]),
                doc_id: value_as_optional_string(&r[2]),
                origin: crate::origin::Origin::from_stored(Some(&value_as_string(&r[3]))),
                superseded_at_us: match &r[4] {
                    lbug::Value::Null(_) => None,
                    other => Some(value_as_timestamp_micros(other)),
                },
                superseded_by_kind: value_as_optional_string(&r[5]),
                supersession_reason: value_as_optional_string(&r[6]),
                revision_id_present: value_as_optional_string(&r[7]).is_some(),
                revision_committed_at_us: match &r[8] {
                    lbug::Value::Null(_) => None,
                    other => Some(value_as_timestamp_micros(other)),
                },
                attributes: if with_attributes {
                    value_as_optional_string(&r[9])
                } else {
                    None
                },
            })
            .collect())
    }

    /// One chunk of edges (with endpoints and their groups) ordered by edge uuid.
    pub fn lint_scan_edges(
        &self,
        group_ids: Option<&[String]>,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<crate::lint::snapshot::LintEdge>, Error> {
        let mut preds: Vec<&str> = Vec::new();
        if group_ids.is_some() {
            // An edge is in scope when it, or either endpoint, belongs to a scoped group: a
            // cross-group edge (ADR-0615) is keyed on one group but still anchors the entity in
            // the other, which orphan detection must see.
            preds.push("(rn.group_id IN $gids OR src.group_id IN $gids OR dst.group_id IN $gids)");
        }
        if after.is_some() {
            preds.push("rn.uuid > $after");
        }
        let where_clause = if preds.is_empty() {
            String::new()
        } else {
            format!("WHERE {} ", preds.join(" AND "))
        };
        let cypher = format!(
            "MATCH (src:Entity)-[:RELATES_TO]->(rn:RelatesToNode_)-[:RELATES_TO]->(dst:Entity) \
             {where_clause}RETURN rn.uuid, rn.group_id, src.uuid, dst.uuid, src.group_id, \
             dst.group_id, rn.name, rn.relation_type, rn.episodes, rn.warrant, rn.ingested_at \
             ORDER BY rn.uuid LIMIT $limit"
        );
        let mut params = serde_json::json!({ "limit": limit.min(i64::MAX as usize) as i64 });
        if let Some(g) = group_ids {
            params["gids"] = serde_json::json!(g);
        }
        if let Some(a) = after {
            params["after"] = serde_json::json!(a);
        }
        let rows = self.query_params(&cypher, params)?;
        Ok(rows
            .into_iter()
            .map(|r| crate::lint::snapshot::LintEdge {
                belief: crate::belief::EdgeBeliefRow {
                    uuid: value_as_string(&r[0]),
                    ingested_at_us: match &r[10] {
                        lbug::Value::Null(_) => None,
                        other => Some(value_as_timestamp_micros(other)),
                    },
                    episodes: value_as_str_list(&r[8]),
                    warrant: value_as_optional_string(&r[9]),
                    valid_at_source: None,
                },
                group_id: value_as_string(&r[1]),
                source: value_as_string(&r[2]),
                target: value_as_string(&r[3]),
                source_group: value_as_string(&r[4]),
                target_group: value_as_string(&r[5]),
                name: value_as_string(&r[6]),
                relation_type: value_as_optional_string(&r[7]),
            })
            .collect())
    }

    /// One chunk of entities (uuid, group, name, kind) ordered by uuid.
    pub fn lint_scan_entities(
        &self,
        group_ids: Option<&[String]>,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<crate::lint::snapshot::LintEntity>, Error> {
        let mut preds: Vec<&str> = Vec::new();
        if group_ids.is_some() {
            preds.push("e.group_id IN $gids");
        }
        if after.is_some() {
            preds.push("e.uuid > $after");
        }
        let where_clause = if preds.is_empty() {
            String::new()
        } else {
            format!("WHERE {} ", preds.join(" AND "))
        };
        let cypher = format!(
            "MATCH (e:Entity) {where_clause}RETURN e.uuid, e.group_id, e.name, e.kind \
             ORDER BY e.uuid LIMIT $limit"
        );
        let mut params = serde_json::json!({ "limit": limit.min(i64::MAX as usize) as i64 });
        if let Some(g) = group_ids {
            params["gids"] = serde_json::json!(g);
        }
        if let Some(a) = after {
            params["after"] = serde_json::json!(a);
        }
        let rows = self.query_params(&cypher, params)?;
        Ok(rows
            .into_iter()
            .map(|r| crate::lint::snapshot::LintEntity {
                uuid: value_as_string(&r[0]),
                group_id: value_as_string(&r[1]),
                name: value_as_string(&r[2]),
                kind: value_as_kind(&r[3]),
            })
            .collect())
    }

    /// `(episode uuid, entity uuid)` for every `MENTIONS` edge of the given episodes.
    pub fn lint_scan_mentions(
        &self,
        episode_uuids: &[String],
    ) -> Result<Vec<(String, String)>, Error> {
        if episode_uuids.is_empty() {
            return Ok(vec![]);
        }
        let rows = self.query_params(
            "MATCH (ep:Episodic)-[:MENTIONS]->(n:Entity) WHERE ep.uuid IN $uuids \
             RETURN DISTINCT ep.uuid, n.uuid",
            serde_json::json!({ "uuids": episode_uuids }),
        )?;
        Ok(rows
            .into_iter()
            .map(|r| (value_as_string(&r[0]), value_as_string(&r[1])))
            .collect())
    }

    // ── Status episode breakdown scans (issue #884, ADR-0884) ─────────────────
    //
    // Narrow, content-free, keyset-paged scans. They only project columns; classification stays in
    // Rust over `EpisodeSupersession` / `belief::evaluate` so liveness has a single definition.

    /// One chunk of every `Episodic` row ordered by uuid, as `(uuid, supersession state)`. The
    /// state's `group_id` is the episode's group.
    pub fn breakdown_scan_episodes(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, crate::belief::EpisodeSupersession)>, Error> {
        let where_clause = if after.is_some() {
            "WHERE ep.uuid > $after "
        } else {
            ""
        };
        let cypher = format!(
            "MATCH (ep:Episodic) {where_clause}RETURN ep.uuid, ep.superseded_at, \
             ep.superseded_by_kind, ep.superseded_by, ep.supersession_reason, ep.group_id, \
             ep.doc_id, ep.revision_id, ep.revision_committed_at \
             ORDER BY ep.uuid LIMIT $limit"
        );
        let mut params = serde_json::json!({ "limit": limit.min(i64::MAX as usize) as i64 });
        if let Some(a) = after {
            params["after"] = serde_json::json!(a);
        }
        let rows = self.query_params(&cypher, params)?;
        Ok(rows
            .into_iter()
            .map(|r| {
                (
                    value_as_string(&r[0]),
                    episode_supersession_from_cols(&r[1..=8]),
                )
            })
            .collect())
    }

    /// One chunk of every edge ordered by uuid, as `(belief row, group_id)`.
    pub fn breakdown_scan_edges(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(crate::belief::EdgeBeliefRow, String)>, Error> {
        let where_clause = if after.is_some() {
            "WHERE rn.uuid > $after "
        } else {
            ""
        };
        let cypher = format!(
            "MATCH (rn:RelatesToNode_) {where_clause}RETURN rn.uuid, rn.ingested_at, \
             rn.episodes, rn.warrant, rn.valid_at_source, rn.group_id \
             ORDER BY rn.uuid LIMIT $limit"
        );
        let mut params = serde_json::json!({ "limit": limit.min(i64::MAX as usize) as i64 });
        if let Some(a) = after {
            params["after"] = serde_json::json!(a);
        }
        let rows = self.query_params(&cypher, params)?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let uuid = value_as_string(&r[0]);
                (
                    crate::belief::EdgeBeliefRow {
                        uuid,
                        ingested_at_us: match &r[1] {
                            lbug::Value::Null(_) => None,
                            other => Some(value_as_timestamp_micros(other)),
                        },
                        episodes: value_as_str_list(&r[2]),
                        warrant: value_as_optional_string(&r[3]),
                        valid_at_source: value_as_optional_string(&r[4]),
                    },
                    value_as_string(&r[5]),
                )
            })
            .collect())
    }

    /// `group_id` of each given entity (chunked). A uuid absent from the result no longer exists.
    pub fn entity_groups(
        &self,
        uuids: &[String],
    ) -> Result<std::collections::HashMap<String, String>, Error> {
        let mut out = std::collections::HashMap::new();
        for part in uuids.chunks(1000) {
            let rows = self.query_params(
                "MATCH (e:Entity) WHERE e.uuid IN $uuids RETURN e.uuid, e.group_id",
                serde_json::json!({ "uuids": part }),
            )?;
            for r in rows {
                out.insert(value_as_string(&r[0]), value_as_string(&r[1]));
            }
        }
        Ok(out)
    }

    /// Names of the given entities, for citing a report page. A uuid absent from the result no
    /// longer exists.
    pub fn lint_entity_names(
        &self,
        uuids: &[String],
    ) -> Result<std::collections::HashMap<String, String>, Error> {
        let mut out = std::collections::HashMap::new();
        for part in uuids.chunks(1000) {
            let rows = self.query_params(
                "MATCH (e:Entity) WHERE e.uuid IN $uuids RETURN e.uuid, e.name",
                serde_json::json!({ "uuids": part }),
            )?;
            for r in rows {
                out.insert(value_as_string(&r[0]), value_as_string(&r[1]));
            }
        }
        Ok(out)
    }

    /// Stored `name_embedding` of the given entities (empty embeddings omitted). Read only for the
    /// handful of entities on one report page; no embedding is ever computed.
    pub fn lint_entity_embeddings(
        &self,
        uuids: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<f32>>, Error> {
        let mut out = std::collections::HashMap::new();
        for part in uuids.chunks(1000) {
            let rows = self.query_params(
                "MATCH (e:Entity) WHERE e.uuid IN $uuids RETURN e.uuid, e.name_embedding",
                serde_json::json!({ "uuids": part }),
            )?;
            for r in rows {
                let emb = value_as_float_array(&r[1]);
                if !emb.is_empty() {
                    out.insert(value_as_string(&r[0]), emb);
                }
            }
        }
        Ok(out)
    }

    // ── Correction reads (issue #706, ADR-0706) ───────────────────────────────

    /// Full belief-relevant episode rows for the given UUIDs. A UUID absent from the result was
    /// hard-deleted. Timestamps are microseconds (see [`value_as_timestamp_micros`]).
    pub fn get_episode_rows(
        &self,
        uuids: &[String],
    ) -> Result<std::collections::HashMap<String, crate::correction_reads::EpisodeRecord>, Error>
    {
        let mut out = std::collections::HashMap::new();
        if uuids.is_empty() {
            return Ok(out);
        }
        let rows = self.query_params(
            "MATCH (ep:Episodic) WHERE ep.uuid IN $uuids RETURN ep.uuid, ep.name, ep.group_id, \
             ep.ingested_at, ep.superseded_at, ep.superseded_by, ep.supersession_reason, \
             ep.revision_id, ep.revision_committed_at",
            serde_json::json!({ "uuids": uuids }),
        )?;
        for r in rows {
            let rec = episode_record_from_row(&r);
            out.insert(rec.uuid.clone(), rec);
        }
        Ok(out)
    }

    /// Every episode (live or superseded) named `name` in `group_id` — the candidate pool for
    /// recovering a revision's units (see `correction_reads::revision_unit_uuids`).
    pub fn get_episode_rows_by_name(
        &self,
        group_id: &str,
        name: &str,
    ) -> Result<Vec<crate::correction_reads::EpisodeRecord>, Error> {
        let rows = self.query_params(
            "MATCH (ep:Episodic) WHERE ep.name = $name AND ep.group_id = $gid \
             RETURN ep.uuid, ep.name, ep.group_id, ep.ingested_at, ep.superseded_at, \
             ep.superseded_by, ep.supersession_reason, ep.revision_id, ep.revision_committed_at",
            serde_json::json!({ "name": name, "gid": group_id }),
        )?;
        Ok(rows.iter().map(|r| episode_record_from_row(r)).collect())
    }

    /// Edges in `group_id` whose producing-episode list contains any of `episode_uuids`, with
    /// `episodes` populated. One group-scoped list-membership query per episode (the sets are a
    /// revision's units — a handful), deduplicated by edge uuid, ordered by uuid.
    pub fn get_edges_produced_by_episodes(
        &self,
        group_id: &str,
        episode_uuids: &[String],
    ) -> Result<Vec<RelatesToEdge>, Error> {
        let mut seen = std::collections::BTreeMap::new();
        for ep in episode_uuids {
            let rows = self.query_params(
                "MATCH (rn:RelatesToNode_) \
                 WHERE rn.group_id = $gid AND list_contains(rn.episodes, $ep) \
                 OPTIONAL MATCH (src:Entity)-[:RELATES_TO]->(rn) \
                 OPTIONAL MATCH (rn)-[:RELATES_TO]->(dst:Entity) \
                 RETURN rn.uuid, rn.name, coalesce(src.uuid, ''), coalesce(dst.uuid, ''), \
                 rn.group_id, rn.fact, rn.episodes",
                serde_json::json!({ "gid": group_id, "ep": ep }),
            )?;
            for r in rows {
                let uuid = value_as_string(&r[0]);
                seen.entry(uuid.clone()).or_insert_with(|| RelatesToEdge {
                    uuid,
                    name: value_as_string(&r[1]),
                    source_node_uuid: value_as_string(&r[2]),
                    target_node_uuid: value_as_string(&r[3]),
                    group_id: value_as_string(&r[4]),
                    fact: value_as_string(&r[5]),
                    episodes: value_as_str_list(&r[6]),
                    ..Default::default()
                });
            }
        }
        Ok(seen.into_values().collect())
    }

    /// Episodes in `group_id` that MENTION any of `entity_uuids`, with the entities each one
    /// matched. `ingested_at` is read in microseconds so the caller can apply an exact half-open
    /// window (a Cypher timestamp parameter would lose that precision, ADR-0705). Ordered by
    /// ingest time then uuid.
    pub fn get_mentioning_episodes(
        &self,
        group_id: &str,
        entity_uuids: &[String],
    ) -> Result<Vec<crate::correction_reads::MentioningEpisode>, Error> {
        if entity_uuids.is_empty() {
            return Ok(vec![]);
        }
        let rows = self.query_params(
            "MATCH (ep:Episodic)-[:MENTIONS]->(n:Entity) \
             WHERE n.uuid IN $uuids AND ep.group_id = $gid \
             RETURN ep.uuid, ep.name, ep.ingested_at, ep.source_description, n.uuid, \
             ep.source_file, ep.chunk_id",
            serde_json::json!({ "uuids": entity_uuids, "gid": group_id }),
        )?;
        let mut by_uuid: std::collections::BTreeMap<
            String,
            crate::correction_reads::MentioningEpisode,
        > = std::collections::BTreeMap::new();
        for r in rows {
            let uuid = value_as_string(&r[0]);
            let entity = value_as_string(&r[4]);
            let entry = by_uuid.entry(uuid.clone()).or_insert_with(|| {
                crate::correction_reads::MentioningEpisode {
                    uuid,
                    name: value_as_string(&r[1]),
                    ingested_at_us: match &r[2] {
                        lbug::Value::Null(_) => None,
                        other => Some(value_as_timestamp_micros(other)),
                    },
                    source_description: value_as_string(&r[3]),
                    matched_entity_uuids: vec![],
                    source_file: value_as_optional_string(&r[5]),
                    chunk_id: value_as_optional_string(&r[6]),
                }
            });
            if !entry.matched_entity_uuids.contains(&entity) {
                entry.matched_entity_uuids.push(entity);
            }
        }
        let mut out: Vec<_> = by_uuid.into_values().collect();
        for ep in &mut out {
            ep.matched_entity_uuids.sort();
        }
        out.sort_by(|a, b| (a.ingested_at_us, &a.uuid).cmp(&(b.ingested_at_us, &b.uuid)));
        Ok(out)
    }

    /// Count of legacy edges (no producing episode and no warrant marker — FR-007), for
    /// `knowledge_status`. `group_ids: None` counts every group.
    pub fn count_legacy_edges(&self, group_ids: Option<&[&str]>) -> Result<u64, Error> {
        let (cypher, params) = match group_ids {
            Some(g) => (
                "MATCH (rn:RelatesToNode_) WHERE rn.group_id IN $gids \
                 AND (rn.warrant IS NULL OR rn.warrant = '') \
                 AND (rn.episodes IS NULL OR size(rn.episodes) = 0) RETURN count(rn)",
                serde_json::json!({ "gids": g }),
            ),
            None => (
                "MATCH (rn:RelatesToNode_) WHERE (rn.warrant IS NULL OR rn.warrant = '') \
                 AND (rn.episodes IS NULL OR size(rn.episodes) = 0) RETURN count(rn)",
                serde_json::json!({}),
            ),
        };
        let rows = self.query_params(cypher, params)?;
        Ok(rows
            .first()
            .map(|r| match &r[0] {
                lbug::Value::Int64(i) => *i as u64,
                _ => 0,
            })
            .unwrap_or(0))
    }

    // ── Group-scoped purge (issue #361) ─────────────────────────────────────────
    //
    // These are the only other places, besides `crate::group_purge`, that delete `Entity` or
    // `RelatesToNode_` nodes — see the warning on `remove_episode` above. Every query here is
    // scoped by `group_id IN $gids` and nothing else, which is what makes FR-008 (a
    // `RelatesToNode_` owned by a group outside `$gids` is never touched) hold by construction:
    // a node whose own `group_id` isn't in the list is simply never matched.

    /// Returns the count of `Entity` nodes in the given group_ids.
    pub fn count_entities_by_group_ids(&self, group_ids: &[&str]) -> Result<u64, Error> {
        self.count_by_group_ids("Entity", "e", group_ids)
    }

    /// Returns the count of `Episodic` nodes in the given group_ids.
    pub fn count_episodics_by_group_ids(&self, group_ids: &[&str]) -> Result<u64, Error> {
        self.count_by_group_ids("Episodic", "ep", group_ids)
    }

    /// Returns the count of `RelatesToNode_` nodes (i.e. RELATES_TO edges, see
    /// `count_relates_to_edges`) owned by the given group_ids. Scoped by the edge's own
    /// `group_id`, not either endpoint's — matching `get_edges_by_group_ids`.
    pub fn count_relates_to_by_group_ids(&self, group_ids: &[&str]) -> Result<u64, Error> {
        self.count_by_group_ids("RelatesToNode_", "rn", group_ids)
    }

    /// Counts the `Entity` nodes in `group_id` whose interpretation (`kind`) would change if
    /// `label` were added to (`adding`) or removed from the group's identity-bearing set
    /// (issues #616 D1 and #776). Kind-aware: a node whose stored `kind` already matches what
    /// extraction under the new set would assign is not a carrier.
    ///
    /// - **Removing** `label`: carriers are nodes with `kind = label`. Ancestry plays no part —
    ///   kind is never inherited.
    /// - **Adding** `label`: carriers are nodes that carry `label`, whose `kind` is not already
    ///   `label` (NULL and empty count as "not `label`"), and which carry none of
    ///   `descendants` (the label's strict descendants in the new ontology). Kind comes from
    ///   the primary (leaf) type alone, so a node of a subtype would not change; carrying no
    ///   descendant label is the proxy for "`label` is this node's leaf type".
    ///
    /// A group-scoped scan, one query per call, not an indexed lookup; callers run it only when
    /// a group's identity-bearing set actually differs from its recorded one.
    pub fn count_identity_carriers(
        &self,
        group_id: &str,
        label: &str,
        adding: bool,
        descendants: &[String],
    ) -> Result<u64, Error> {
        let mut params = serde_json::json!({ "gid": group_id, "label": label });
        let mut cypher = String::from("MATCH (e:Entity) WHERE e.group_id = $gid AND ");
        if adding {
            cypher.push_str(
                "$label IN e.labels AND (e.kind IS NULL OR e.kind = '' OR e.kind <> $label)",
            );
            for (i, d) in descendants.iter().enumerate() {
                cypher.push_str(&format!(" AND NOT ($d{i} IN e.labels)"));
                params[format!("d{i}")] = serde_json::Value::String(d.clone());
            }
        } else {
            cypher.push_str("e.kind = $label");
        }
        cypher.push_str(" RETURN count(*)");
        let rows = self.query_params(&cypher, params)?;
        for row in rows {
            match &row[0] {
                lbug::Value::Int64(n) => return Ok(*n as u64),
                lbug::Value::UInt64(n) => return Ok(*n),
                lbug::Value::Int32(n) => return Ok(*n as u64),
                _ => {}
            }
        }
        Ok(0)
    }

    /// The distinct stored `kind` values of `Entity` nodes in `group_id`, excluding NULL, `''`
    /// and the default kind (`types::DEFAULT_KIND`). Group-scoped and unindexed. The D1 guard
    /// used it for #778 and stopped in 0.20.1 (#919), because an asserted kind (ADR-0615) is not
    /// evidence of an identity removal; kept for the follow-up fix of #778.
    pub fn distinct_non_default_kinds(&self, group_id: &str) -> Result<Vec<String>, Error> {
        let rows = self.query_params(
            "MATCH (e:Entity) WHERE e.group_id = $gid AND e.kind IS NOT NULL AND e.kind <> '' \
             AND e.kind <> $dk RETURN DISTINCT e.kind",
            serde_json::json!({ "gid": group_id, "dk": crate::types::DEFAULT_KIND }),
        )?;
        let mut kinds: Vec<String> = rows
            .into_iter()
            .filter_map(|row| match row.first() {
                Some(lbug::Value::String(s)) => Some(s.clone()),
                _ => None,
            })
            .collect();
        kinds.sort();
        kinds.dedup();
        Ok(kinds)
    }

    fn count_by_group_ids(&self, label: &str, var: &str, group_ids: &[&str]) -> Result<u64, Error> {
        let sql = format!("MATCH ({var}:{label}) WHERE {var}.group_id IN $gids RETURN count(*)");
        let rows = self.query_params(&sql, serde_json::json!({ "gids": group_ids }))?;
        for row in rows {
            match &row[0] {
                lbug::Value::Int64(n) => return Ok(*n as u64),
                lbug::Value::UInt64(n) => return Ok(*n),
                lbug::Value::Int32(n) => return Ok(*n as u64),
                _ => {}
            }
        }
        Ok(0)
    }

    /// `DETACH DELETE`s every `Entity` node in the given group_ids. This is the deliberate,
    /// sole-with-`delete_relates_to_by_group_ids` exception to the "only ever `Episodic`" rule
    /// documented on `remove_episode`. No caller-side index invalidation is needed: the
    /// `Entity.lookup_key` ART index is maintained by lbug itself across this delete
    /// (issue #221) — unlike ADR-0038's in-process `NameIndex`, which this exception was
    /// originally written to warn callers about.
    pub fn delete_entities_by_group_ids(&self, group_ids: &[&str]) -> Result<(), Error> {
        self.exec_params(
            "MATCH (e:Entity) WHERE e.group_id IN $gids DETACH DELETE e",
            serde_json::json!({ "gids": group_ids }),
        )
    }

    /// `DETACH DELETE`s every `Episodic` node in the given group_ids.
    pub fn delete_episodics_by_group_ids(&self, group_ids: &[&str]) -> Result<(), Error> {
        self.exec_params(
            "MATCH (ep:Episodic) WHERE ep.group_id IN $gids DETACH DELETE ep",
            serde_json::json!({ "gids": group_ids }),
        )
    }

    /// `DETACH DELETE`s every `RelatesToNode_` node *owned by* the given group_ids (i.e. whose
    /// own `rn.group_id` is in the list) — never one merely hopped-to by an `Entity` being
    /// deleted elsewhere. A cross-group edge's `RelatesToNode_` belongs to the layer group that
    /// asserted it, not to either endpoint's group (FR-008), so this only ever removes
    /// same-group edges; a foreign `RelatesToNode_` loses its hop when the purged-group `Entity`
    /// it pointed to is `DETACH DELETE`d, but the node itself is never matched here.
    pub fn delete_relates_to_by_group_ids(&self, group_ids: &[&str]) -> Result<(), Error> {
        self.exec_params(
            "MATCH (rn:RelatesToNode_) WHERE rn.group_id IN $gids DETACH DELETE rn",
            serde_json::json!({ "gids": group_ids }),
        )
    }

    /// Returns all Entity nodes in the given group_ids, or every group when `group_ids` is
    /// `None`. `Some(&[])` is a real, non-`None` filter and matches no groups.
    pub fn get_entities_by_group_ids(
        &self,
        group_ids: Option<&[&str]>,
    ) -> Result<Vec<EntityRow>, Error> {
        let (cypher, params) = match group_ids {
            Some(gids) => (
                "MATCH (e:Entity) WHERE e.group_id IN $gids \
                 RETURN e.uuid, e.name, e.group_id, e.labels, e.created_at, \
                 e.summary, e.attributes, e.kind, e.ingested_at, e.aliases",
                serde_json::json!({ "gids": gids }),
            ),
            None => (
                "MATCH (e:Entity) \
                 RETURN e.uuid, e.name, e.group_id, e.labels, e.created_at, \
                 e.summary, e.attributes, e.kind, e.ingested_at, e.aliases",
                serde_json::json!({}),
            ),
        };
        let result = self.query_params(cypher, params)?;
        let mut rows = Vec::new();
        for row in result {
            rows.push(EntityRow {
                uuid: value_as_string(&row[0]),
                name: value_as_string(&row[1]),
                group_id: value_as_string(&row[2]),
                labels: value_as_str_list(&row[3]),
                created_at: value_as_timestamp_str(&row[4]),
                summary: value_as_string(&row[5]),
                attributes: value_as_string(&row[6]),
                kind: value_as_kind(&row[7]),
                ingested_at: value_as_timestamp_str(&row[8]),
                aliases: value_as_str_list(&row[9]),
                ..Default::default()
            });
        }
        Ok(rows)
    }

    /// Returns all RELATES_TO edges in the given group_ids, or every group when `group_ids` is
    /// `None`. `Some(&[])` is a real, non-`None` filter and matches no groups.
    pub fn get_edges_by_group_ids(
        &self,
        group_ids: Option<&[&str]>,
    ) -> Result<Vec<RelatesToEdge>, Error> {
        let (cypher, params) = match group_ids {
            Some(gids) => (
                "MATCH (src:Entity)-[:RELATES_TO]->(rn:RelatesToNode_)-[:RELATES_TO]->(dst:Entity) \
                 WHERE rn.group_id IN $gids \
                 RETURN rn.uuid, rn.name, src.uuid, dst.uuid, rn.group_id, rn.fact, \
                 rn.valid_at, rn.invalid_at, rn.attributes, rn.relation_type, rn.ingested_at, rn.created_at",
                serde_json::json!({ "gids": gids }),
            ),
            None => (
                "MATCH (src:Entity)-[:RELATES_TO]->(rn:RelatesToNode_)-[:RELATES_TO]->(dst:Entity) \
                 RETURN rn.uuid, rn.name, src.uuid, dst.uuid, rn.group_id, rn.fact, \
                 rn.valid_at, rn.invalid_at, rn.attributes, rn.relation_type, rn.ingested_at, rn.created_at",
                serde_json::json!({}),
            ),
        };
        self.collect_relates_to_edges(cypher, params)
    }

    /// Returns RELATES_TO edges for the given UUIDs.
    pub fn get_edges_by_uuids(&self, uuids: &[&str]) -> Result<Vec<RelatesToEdge>, Error> {
        if uuids.is_empty() {
            return Ok(vec![]);
        }
        self.collect_relates_to_edges(
            "MATCH (src:Entity)-[:RELATES_TO]->(rn:RelatesToNode_)-[:RELATES_TO]->(dst:Entity) \
             WHERE rn.uuid IN $uuids \
             RETURN rn.uuid, rn.name, src.uuid, dst.uuid, rn.group_id, rn.fact, \
             rn.valid_at, rn.invalid_at, rn.attributes, rn.relation_type, rn.ingested_at, rn.created_at",
            serde_json::json!({ "uuids": uuids }),
        )
    }

    fn collect_relates_to_edges(
        &self,
        cypher: &str,
        params: serde_json::Value,
    ) -> Result<Vec<RelatesToEdge>, Error> {
        let result = self.query_params(cypher, params)?;
        let mut rows = Vec::new();
        for row in result {
            rows.push(relates_to_edge_from_row(&row));
        }
        Ok(rows)
    }

    // ── Search helpers ────────────────────────────────────────────────────────

    /// BM25 full-text search on Entity nodes; returns (uuid, score) pairs.
    /// `group_ids: None` searches across every group; `Some(&[])` is a real filter and matches
    /// no groups.
    pub fn fts_search_entities(
        &self,
        query: &str,
        group_ids: Option<&[&str]>,
        limit: usize,
    ) -> Result<Vec<(String, f64)>, Error> {
        self.fts_search_entities_kind(query, group_ids, None, limit)
    }

    /// [`Self::fts_search_entities`] with an optional `kind` predicate (issue #615) applied
    /// inside the query, before `LIMIT`, so the candidate pool is already kind-filtered.
    pub fn fts_search_entities_kind(
        &self,
        query: &str,
        group_ids: Option<&[&str]>,
        kind: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, f64)>, Error> {
        let filter = entity_search_filter(group_ids.is_some(), kind.is_some());
        let cypher = format!(
            "CALL QUERY_FTS_INDEX('Entity', 'node_name_and_summary', $q) \
             WITH node, score {filter} \
             RETURN node.uuid, score \
             ORDER BY score DESC LIMIT $limit"
        );
        let mut params = serde_json::json!({ "q": query, "limit": limit as i64 });
        if let Some(gids) = group_ids {
            params["gids"] = serde_json::json!(gids);
        }
        if let Some(kind) = kind {
            params["kind"] = serde_json::json!(kind);
        }
        self.collect_uuid_score_pairs(&cypher, params)
    }

    /// BM25 full-text search on RelatesToNode_ (facts); returns (uuid, score) pairs.
    /// `group_ids: None` searches across every group; `Some(&[])` is a real filter and matches
    /// no groups.
    pub fn fts_search_edges(
        &self,
        query: &str,
        group_ids: Option<&[&str]>,
        limit: usize,
    ) -> Result<Vec<(String, f64)>, Error> {
        let gid_filter = match group_ids {
            Some(_) => "WHERE node.group_id IN $gids",
            None => "",
        };
        let cypher = format!(
            "CALL QUERY_FTS_INDEX('RelatesToNode_', 'edge_name_and_fact', $q) \
             WITH node, score {gid_filter} \
             RETURN node.uuid, score \
             ORDER BY score DESC LIMIT $limit"
        );
        let mut params = serde_json::json!({ "q": query, "limit": limit as i64 });
        if let Some(gids) = group_ids {
            params["gids"] = serde_json::json!(gids);
        }
        self.collect_uuid_score_pairs(&cypher, params)
    }

    /// HNSW vector search on Entity nodes; returns (uuid, distance) pairs (lower = closer).
    /// `group_ids: None` searches across every group; `Some(&[])` is a real filter and matches
    /// no groups.
    pub fn vector_search_entities(
        &self,
        embedding: &[f32],
        group_ids: Option<&[&str]>,
        limit: usize,
    ) -> Result<Vec<(String, f64)>, Error> {
        self.vector_search_entities_kind(embedding, group_ids, None, limit)
    }

    /// [`Self::vector_search_entities`] with an optional `kind` predicate (issue #615). The
    /// predicate runs after the ANN probe, so when it is set the probe's `k` is oversampled
    /// ([`KIND_ANN_OVERSAMPLE`]) to keep a rare kind from being crowded out of the pool.
    pub fn vector_search_entities_kind(
        &self,
        embedding: &[f32],
        group_ids: Option<&[&str]>,
        kind: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, f64)>, Error> {
        self.vector_index_search_kind(
            "entity_name_embedding_idx",
            embedding,
            group_ids,
            kind,
            limit,
        )
    }

    /// Shared body of the two Entity vector searches: probe `index`, then filter by group/kind.
    fn vector_index_search_kind(
        &self,
        index: &str,
        embedding: &[f32],
        group_ids: Option<&[&str]>,
        kind: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, f64)>, Error> {
        let filter = entity_search_filter(group_ids.is_some(), kind.is_some());
        let cypher = format!(
            "CALL QUERY_VECTOR_INDEX('Entity', '{index}', $emb, $k) \
             WITH node, distance {filter} \
             RETURN node.uuid, distance \
             ORDER BY distance ASC LIMIT $limit"
        );
        let k = if kind.is_some() {
            limit.saturating_mul(KIND_ANN_OVERSAMPLE)
        } else {
            limit
        };
        let mut params =
            serde_json::json!({ "emb": embedding, "k": k as i64, "limit": limit as i64 });
        if let Some(gids) = group_ids {
            params["gids"] = serde_json::json!(gids);
        }
        if let Some(kind) = kind {
            params["kind"] = serde_json::json!(kind);
        }
        self.collect_uuid_score_pairs(&cypher, params)
    }

    /// HNSW vector search on Entity.summary_embedding (issue #470); returns (uuid, distance)
    /// pairs (lower = closer). Mirrors `vector_search_entities` exactly, querying
    /// `entity_summary_embedding_idx` instead of `entity_name_embedding_idx` — this is the query
    /// side of meaning-based retrieval against an entity's `summary`, fused into
    /// `hybrid_entity_search`'s RRF alongside the existing name-vector and FTS lists.
    /// `group_ids: None` searches across every group; `Some(&[])` is a real filter and matches
    /// no groups.
    pub fn vector_search_entities_by_summary(
        &self,
        embedding: &[f32],
        group_ids: Option<&[&str]>,
        limit: usize,
    ) -> Result<Vec<(String, f64)>, Error> {
        self.vector_search_entities_by_summary_kind(embedding, group_ids, None, limit)
    }

    /// [`Self::vector_search_entities_by_summary`] with an optional `kind` predicate (issue
    /// #615); see [`Self::vector_search_entities_kind`].
    pub fn vector_search_entities_by_summary_kind(
        &self,
        embedding: &[f32],
        group_ids: Option<&[&str]>,
        kind: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, f64)>, Error> {
        self.vector_index_search_kind(
            "entity_summary_embedding_idx",
            embedding,
            group_ids,
            kind,
            limit,
        )
    }

    /// HNSW vector search on RelatesToNode_ (facts); returns (uuid, distance) pairs.
    /// `group_ids: None` searches across every group; `Some(&[])` is a real filter and matches
    /// no groups.
    pub fn vector_search_edges(
        &self,
        embedding: &[f32],
        group_ids: Option<&[&str]>,
        limit: usize,
    ) -> Result<Vec<(String, f64)>, Error> {
        let gid_filter = match group_ids {
            Some(_) => "WHERE node.group_id IN $gids",
            None => "",
        };
        let cypher = format!(
            "CALL QUERY_VECTOR_INDEX('RelatesToNode_', 'edge_fact_embedding_idx', \
             $emb, $limit) \
             WITH node, distance {gid_filter} \
             RETURN node.uuid, distance \
             ORDER BY distance ASC LIMIT $limit"
        );
        let mut params = serde_json::json!({ "emb": embedding, "limit": limit as i64 });
        if let Some(gids) = group_ids {
            params["gids"] = serde_json::json!(gids);
        }
        self.collect_uuid_score_pairs(&cypher, params)
    }

    /// HNSW vector search on Episodic nodes; returns PassageResult rows with score = raw distance.
    /// Caller must convert distance → similarity: `score = 1.0 - distance`.
    /// Optional `group_ids` filter is pushed into the Cypher WHERE clause after the HNSW scan.
    pub fn vector_search_episodic(
        &self,
        embedding: &[f32],
        group_ids: Option<&[&str]>,
        limit: usize,
    ) -> Result<Vec<PassageResult>, Error> {
        self.vector_search_episodic_origins(embedding, group_ids, limit, None, None)
    }

    /// [`Self::vector_search_episodic`] with an optional episode-`origins` filter (issue #752,
    /// FR-014): `Some(origins)` keeps only passages whose episode's origin is in the list (a NULL
    /// or empty stored origin is `primary`). Like the group filter it runs after the ANN probe,
    /// so the probe is oversampled ([`KIND_ANN_OVERSAMPLE`]) to keep a rare origin from being
    /// crowded out; recall of a rare origin is mitigated, not guaranteed. Every returned passage
    /// carries its episode's `origin`.
    ///
    /// `believed_at_us: Some(t)` (issue #1054) keeps only passages whose episode is believed at
    /// `t` (see [`BELIEVED_EPISODE_PREDICATE`]). It is the third post-probe predicate and is
    /// oversampled the same way, so up to `limit` believed passages come back whenever the
    /// oversampled probe holds that many; `None` applies no belief filter.
    pub fn vector_search_episodic_origins(
        &self,
        embedding: &[f32],
        group_ids: Option<&[&str]>,
        limit: usize,
        origins: Option<&[crate::origin::Origin]>,
        believed_at_us: Option<i64>,
    ) -> Result<Vec<PassageResult>, Error> {
        let where_clause = episodic_where_clause(group_ids, origins, believed_at_us);
        let probe = if origins.is_some() || believed_at_us.is_some() {
            limit.saturating_mul(KIND_ANN_OVERSAMPLE)
        } else {
            limit
        };
        let cypher = format!(
            "CALL QUERY_VECTOR_INDEX('Episodic', 'episodic_content_embedding_idx', $emb, $probe) \
             WITH node, distance {where_clause} \
             RETURN node.uuid, node.name, node.content, node.source_description, \
             node.group_id, node.created_at, node.valid_at, node.attributes, distance, \
             coalesce(node.origin, ''), node.source_file, node.chunk_id \
             ORDER BY distance ASC LIMIT $limit"
        );
        let mut params = serde_json::json!({
            "emb": embedding,
            "limit": limit as i64,
            "probe": probe as i64,
        });
        add_episodic_filter_params(&mut params, group_ids, origins, believed_at_us);
        let result = self.query_params(&cypher, params)?;
        Ok(result
            .iter()
            .map(|row| passage_from_row(row, value_as_f64(&row[8]), 9))
            .collect())
    }

    /// BM25 full-text search on Episodic nodes (issue #789, FR-011); returns `(uuid, score)`
    /// pairs, best first, after the group and origin filters.
    ///
    /// Queries the existing `episode_content` index (so it also matches `source` and
    /// `source_description`). The filter predicates run inside the FTS call, before `LIMIT`, so a
    /// matching in-scope episode is not crowded out by out-of-scope ones; they are the same
    /// predicates, with the same `Primary` → `''` rule and the same "empty `group_ids` means no
    /// group filter" rule, as [`Self::vector_search_episodic_origins`]. `query` is bound as
    /// `$q`; callers pass it through `search::sanitize_fts_query`.
    pub fn fts_search_episodic(
        &self,
        query: &str,
        group_ids: Option<&[&str]>,
        origins: Option<&[crate::origin::Origin]>,
        limit: usize,
        believed_at_us: Option<i64>,
    ) -> Result<Vec<(String, f64)>, Error> {
        let where_clause = episodic_where_clause(group_ids, origins, believed_at_us);
        let cypher = format!(
            "CALL QUERY_FTS_INDEX('Episodic', 'episode_content', $q) \
             WITH node, score {where_clause} \
             RETURN node.uuid, score \
             ORDER BY score DESC LIMIT $limit"
        );
        let mut params = serde_json::json!({ "q": query, "limit": limit as i64 });
        add_episodic_filter_params(&mut params, group_ids, origins, believed_at_us);
        self.collect_uuid_score_pairs(&cypher, params)
    }

    /// Fetches passages by uuid (issue #789), with the same columns as the vector search
    /// (including `origin`). `score` is `0.0` and the rows come back in storage order; callers
    /// re-order them by their own ranking.
    pub fn get_passages_by_uuids(&self, uuids: &[String]) -> Result<Vec<PassageResult>, Error> {
        if uuids.is_empty() {
            return Ok(vec![]);
        }
        let result = self.query_params(
            "MATCH (node:Episodic) WHERE node.uuid IN $uuids \
             RETURN node.uuid, node.name, node.content, node.source_description, \
             node.group_id, node.created_at, node.valid_at, node.attributes, \
             coalesce(node.origin, ''), node.source_file, node.chunk_id",
            serde_json::json!({ "uuids": uuids }),
        )?;
        Ok(result
            .iter()
            .map(|row| passage_from_row(row, 0.0, 8))
            .collect())
    }

    /// Lists Entity nodes with optional group filter, ordered by uuid DESC.
    pub fn list_entities(
        &self,
        group_ids: Option<&[&str]>,
        limit: usize,
    ) -> Result<Vec<EntityRow>, Error> {
        self.list_entities_of_kind(group_ids, limit, None)
    }

    /// [`Self::list_entities`] with an optional `kind` filter (issue #615): `Some(kind)` lists
    /// only entities of that kind, `None` lists every kind. A NULL `kind` column is a
    /// not-yet-backfilled default-kind row.
    pub fn list_entities_of_kind(
        &self,
        group_ids: Option<&[&str]>,
        limit: usize,
        kind: Option<&str>,
    ) -> Result<Vec<EntityRow>, Error> {
        self.list_entities_page(group_ids, limit, kind, None, None)
    }

    /// Keyset-pageable entity read (issue #667), ordered by `uuid DESC` (unique, so the order is
    /// total). `name_prefix` is a case-insensitive literal `STARTS WITH` via Cypher `lower()`
    /// (ASCII-safe; non-ASCII folds only as far as lbug's `lower()` does). `after_uuid` is the
    /// last uuid already returned.
    pub fn list_entities_page(
        &self,
        group_ids: Option<&[&str]>,
        limit: usize,
        kind: Option<&str>,
        name_prefix: Option<&str>,
        after_uuid: Option<&str>,
    ) -> Result<Vec<EntityRow>, Error> {
        const KIND_PRED: &str = "(e.kind = $kind OR (e.kind IS NULL AND $kind = 'Entity'))";
        let group_pred = match group_ids {
            Some(gids) if !gids.is_empty() => Some("e.group_id IN $gids"),
            _ => None,
        };
        let mut preds: Vec<&str> = Vec::new();
        preds.extend(group_pred);
        if kind.is_some() {
            preds.push(KIND_PRED);
        }
        if name_prefix.is_some() {
            preds.push("lower(e.name) STARTS WITH lower($prefix)");
        }
        if after_uuid.is_some() {
            preds.push("e.uuid < $after_uuid");
        }
        let where_clause = if preds.is_empty() {
            String::new()
        } else {
            format!("WHERE {} ", preds.join(" AND "))
        };
        let cypher = format!(
            "MATCH (e:Entity) {where_clause}\
             RETURN e.uuid, e.name, e.group_id, e.labels, e.created_at, \
             e.summary, e.attributes, e.kind, e.ingested_at, e.aliases ORDER BY e.uuid DESC LIMIT $limit"
        );
        let mut params = serde_json::json!({ "limit": limit.min(i64::MAX as usize) as i64 });
        if group_pred.is_some() {
            params["gids"] = serde_json::json!(group_ids);
        }
        if let Some(k) = kind {
            params["kind"] = serde_json::json!(k);
        }
        if let Some(p) = name_prefix {
            params["prefix"] = serde_json::json!(p);
        }
        if let Some(u) = after_uuid {
            params["after_uuid"] = serde_json::json!(u);
        }
        let result = self.query_params(&cypher, params)?;
        let mut rows = Vec::new();
        for row in result {
            rows.push(EntityRow {
                uuid: value_as_string(&row[0]),
                name: value_as_string(&row[1]),
                group_id: value_as_string(&row[2]),
                labels: value_as_str_list(&row[3]),
                created_at: value_as_timestamp_str(&row[4]),
                summary: value_as_string(&row[5]),
                attributes: value_as_string(&row[6]),
                kind: value_as_kind(&row[7]),
                ingested_at: value_as_timestamp_str(&row[8]),
                aliases: value_as_str_list(&row[9]),
                ..Default::default()
            });
        }
        Ok(rows)
    }

    /// Lists RELATES_TO edges with optional group filter, ordered by uuid DESC.
    pub fn list_relationships(
        &self,
        group_ids: Option<&[&str]>,
        limit: usize,
    ) -> Result<Vec<RelatesToEdge>, Error> {
        let (cypher, params) = match group_ids {
            Some(gids) if !gids.is_empty() => (
                "MATCH (src:Entity)-[:RELATES_TO]->(rn:RelatesToNode_)-[:RELATES_TO]->(dst:Entity) \
                 WHERE rn.group_id IN $gids \
                 RETURN rn.uuid, rn.name, src.uuid, dst.uuid, rn.group_id, rn.fact, \
                 rn.valid_at, rn.invalid_at, rn.attributes, rn.relation_type, rn.ingested_at, rn.created_at ORDER BY rn.uuid DESC LIMIT $limit",
                serde_json::json!({ "gids": gids, "limit": limit as i64 }),
            ),
            _ => (
                "MATCH (src:Entity)-[:RELATES_TO]->(rn:RelatesToNode_)-[:RELATES_TO]->(dst:Entity) \
                 RETURN rn.uuid, rn.name, src.uuid, dst.uuid, rn.group_id, rn.fact, \
                 rn.valid_at, rn.invalid_at, rn.attributes, rn.relation_type, rn.ingested_at, rn.created_at ORDER BY rn.uuid DESC LIMIT $limit",
                serde_json::json!({ "limit": limit as i64 }),
            ),
        };
        self.collect_relates_to_edges(cypher, params)
    }

    /// One page of RELATES_TO edges for the #1034 paged reads: filters, order and keyset position
    /// are all pushed into the query, which fetches `limit` rows (callers ask for `page + 1` to
    /// learn whether more remain). Each row carries its `created_at` in microseconds (`None` for
    /// a NULL column) because the edge's own `created_at` string is second-precision.
    ///
    /// NULL `created_at` sorts last in [`EdgeOrder::CreatedAsc`], so a NULL-timestamp row is
    /// visited exactly once, after every dated row.
    pub fn list_relationships_page(
        &self,
        filter: &RelFilter<'_>,
        order: EdgeOrder,
        after: Option<&EdgeAfter>,
        limit: usize,
    ) -> Result<Vec<(RelatesToEdge, Option<i64>)>, Error> {
        let mut preds: Vec<String> = Vec::new();
        let mut params = serde_json::json!({ "limit": limit.min(i64::MAX as usize) as i64 });
        if let Some(gids) = filter.group_ids.filter(|g| !g.is_empty()) {
            preds.push("rn.group_id IN $gids".to_string());
            params["gids"] = serde_json::json!(gids);
        }
        if let Some(t) = filter.relation_types {
            preds.push("rn.relation_type IN $rtypes".to_string());
            params["rtypes"] = serde_json::json!(t);
        }
        if let Some(u) = filter.source_uuid {
            preds.push("src.uuid = $source_uuid".to_string());
            params["source_uuid"] = serde_json::json!(u);
        }
        if let Some(u) = filter.target_uuid {
            preds.push("dst.uuid = $target_uuid".to_string());
            params["target_uuid"] = serde_json::json!(u);
        }
        if let Some(u) = filter.endpoint_uuid {
            preds.push("(src.uuid = $endpoint_uuid OR dst.uuid = $endpoint_uuid)".to_string());
            params["endpoint_uuid"] = serde_json::json!(u);
        }
        if let Some(k) = filter.source_kind {
            preds.push(
                "(src.kind = $source_kind OR (src.kind IS NULL AND $source_kind = 'Entity'))"
                    .to_string(),
            );
            params["source_kind"] = serde_json::json!(k);
        }
        if let Some(k) = filter.target_kind {
            preds.push(
                "(dst.kind = $target_kind OR (dst.kind IS NULL AND $target_kind = 'Entity'))"
                    .to_string(),
            );
            params["target_kind"] = serde_json::json!(k);
        }
        // `valid_at` / `invalid_at` are TIMESTAMP_PARAM_NAMES, so these bind as typed Timestamps.
        if let Some(t) = filter.valid_at {
            preds.push(
                "((rn.valid_at IS NULL OR rn.valid_at <= $valid_at) \
                  AND (rn.invalid_at IS NULL OR rn.invalid_at > $valid_at))"
                    .to_string(),
            );
            params["valid_at"] = serde_json::json!(t);
        }
        if let Some(t) = filter.invalid_at {
            preds.push("(rn.invalid_at IS NOT NULL AND rn.invalid_at <= $invalid_at)".to_string());
            params["invalid_at"] = serde_json::json!(t);
        }
        match (order, after) {
            (EdgeOrder::CreatedAsc, Some(EdgeAfter::Created(c, u))) => {
                params["after_uuid"] = serde_json::json!(u);
                match c {
                    Some(us) => {
                        preds.push(
                            "(rn.created_at > $created_at \
                              OR (rn.created_at = $created_at AND rn.uuid > $after_uuid) \
                              OR rn.created_at IS NULL)"
                                .to_string(),
                        );
                        // `created_at` is a TIMESTAMP_PARAM_NAMES name: typed, µs-exact compare.
                        params["created_at"] = serde_json::json!(micros_to_rfc3339(*us)?);
                    }
                    None => {
                        preds.push("(rn.created_at IS NULL AND rn.uuid > $after_uuid)".to_string())
                    }
                }
            }
            (EdgeOrder::UuidDesc, Some(EdgeAfter::UuidDesc(u))) => {
                preds.push("rn.uuid < $after_uuid".to_string());
                params["after_uuid"] = serde_json::json!(u);
            }
            (_, None) => {}
            _ => {
                return Err(Error::InvalidCursor(
                    "cursor position does not match the read's order".to_string(),
                ))
            }
        }
        let where_clause = if preds.is_empty() {
            String::new()
        } else {
            format!("WHERE {} ", preds.join(" AND "))
        };
        let order_by = match order {
            EdgeOrder::CreatedAsc => "ORDER BY rn.created_at IS NULL, rn.created_at, rn.uuid",
            EdgeOrder::UuidDesc => "ORDER BY rn.uuid DESC",
            EdgeOrder::CreatedDesc => {
                "ORDER BY rn.created_at IS NULL, rn.created_at DESC, rn.uuid DESC"
            }
        };
        let cypher = format!(
            "MATCH (src:Entity)-[:RELATES_TO]->(rn:RelatesToNode_)-[:RELATES_TO]->(dst:Entity) \
             {where_clause}\
             RETURN rn.uuid, rn.name, src.uuid, dst.uuid, rn.group_id, rn.fact, \
             rn.valid_at, rn.invalid_at, rn.attributes, rn.relation_type, rn.ingested_at, \
             rn.created_at {order_by} LIMIT $limit"
        );
        let result = self.query_params(&cypher, params)?;
        let mut out = Vec::new();
        for row in result {
            let us = value_as_optional_timestamp_micros(&row[11]);
            out.push((relates_to_edge_from_row(&row), us));
        }
        Ok(out)
    }

    /// One page of Entity nodes ordered by `created_at` (NULL last) then `uuid`, for
    /// `knowledge_get_nodes_by_group` (#1034). `limit` rows are fetched; see
    /// [`Self::list_relationships_page`] for the NULL and µs conventions.
    pub fn get_entities_by_group_page(
        &self,
        group_ids: Option<&[&str]>,
        after: Option<&(Option<i64>, String)>,
        limit: usize,
    ) -> Result<Vec<(EntityRow, Option<i64>)>, Error> {
        let mut preds: Vec<String> = Vec::new();
        let mut params = serde_json::json!({ "limit": limit.min(i64::MAX as usize) as i64 });
        if let Some(gids) = group_ids {
            preds.push("e.group_id IN $gids".to_string());
            params["gids"] = serde_json::json!(gids);
        }
        if let Some((c, u)) = after {
            params["after_uuid"] = serde_json::json!(u);
            match c {
                Some(us) => {
                    preds.push(
                        "(e.created_at > $created_at \
                          OR (e.created_at = $created_at AND e.uuid > $after_uuid) \
                          OR e.created_at IS NULL)"
                            .to_string(),
                    );
                    params["created_at"] = serde_json::json!(micros_to_rfc3339(*us)?);
                }
                None => preds.push("(e.created_at IS NULL AND e.uuid > $after_uuid)".to_string()),
            }
        }
        let where_clause = if preds.is_empty() {
            String::new()
        } else {
            format!("WHERE {} ", preds.join(" AND "))
        };
        let cypher = format!(
            "MATCH (e:Entity) {where_clause}\
             RETURN e.uuid, e.name, e.group_id, e.labels, e.created_at, \
             e.summary, e.attributes, e.kind, e.ingested_at, e.aliases \
             ORDER BY e.created_at IS NULL, e.created_at, e.uuid LIMIT $limit"
        );
        let result = self.query_params(&cypher, params)?;
        let mut rows = Vec::new();
        for row in result {
            let us = value_as_optional_timestamp_micros(&row[4]);
            rows.push((
                EntityRow {
                    uuid: value_as_string(&row[0]),
                    name: value_as_string(&row[1]),
                    group_id: value_as_string(&row[2]),
                    labels: value_as_str_list(&row[3]),
                    created_at: value_as_timestamp_str(&row[4]),
                    summary: value_as_string(&row[5]),
                    attributes: value_as_string(&row[6]),
                    kind: value_as_kind(&row[7]),
                    ingested_at: value_as_timestamp_str(&row[8]),
                    aliases: value_as_str_list(&row[9]),
                    ..Default::default()
                },
                us,
            ));
        }
        Ok(rows)
    }

    /// Returns 1-hop neighbors via two directed queries (outgoing + incoming), merged in Rust.
    /// Returns `(edges, unique_neighbor_uuids)` truncated to `num_results` edges.
    pub fn get_entity_neighbors(
        &self,
        entity_uuid: &str,
        group_ids: Option<&[&str]>,
        num_results: usize,
    ) -> Result<(Vec<RelatesToEdge>, Vec<String>), Error> {
        let gid_filter = match group_ids {
            Some(gids) if !gids.is_empty() => "WHERE rn.group_id IN $gids",
            _ => "",
        };
        let mk_params = || {
            let mut p = serde_json::json!({ "uuid": entity_uuid, "limit": num_results as i64 });
            if let Some(gids) = group_ids {
                if !gids.is_empty() {
                    p["gids"] = serde_json::json!(gids);
                }
            }
            p
        };

        let out_sql = format!(
            "MATCH (c:Entity {{uuid: $uuid}})-[:RELATES_TO]->(rn:RelatesToNode_)-[:RELATES_TO]->(n:Entity) \
             {gid_filter} \
             RETURN rn.uuid, rn.name, c.uuid, n.uuid, rn.group_id, rn.fact, \
             rn.valid_at, rn.invalid_at, rn.attributes, rn.relation_type, rn.ingested_at, rn.created_at ORDER BY rn.uuid DESC LIMIT $limit"
        );
        let in_sql = format!(
            "MATCH (n:Entity)-[:RELATES_TO]->(rn:RelatesToNode_)-[:RELATES_TO]->(c:Entity {{uuid: $uuid}}) \
             {gid_filter} \
             RETURN rn.uuid, rn.name, n.uuid, c.uuid, rn.group_id, rn.fact, \
             rn.valid_at, rn.invalid_at, rn.attributes, rn.relation_type, rn.ingested_at, rn.created_at ORDER BY rn.uuid DESC LIMIT $limit"
        );

        let mut edges = self.collect_relates_to_edges(&out_sql, mk_params())?;
        edges.extend(self.collect_relates_to_edges(&in_sql, mk_params())?);
        edges.truncate(num_results);

        let mut seen = std::collections::HashSet::new();
        let mut neighbor_uuids: Vec<String> = Vec::new();
        for edge in &edges {
            let neighbor = if edge.source_node_uuid == entity_uuid {
                edge.target_node_uuid.clone()
            } else {
                edge.source_node_uuid.clone()
            };
            if seen.insert(neighbor.clone()) {
                neighbor_uuids.push(neighbor);
            }
        }

        Ok((edges, neighbor_uuids))
    }

    /// Edges incident to any entity in `frontier` (both directions), for `knowledge_walk`
    /// (issue #820). Unlike [`Self::get_entity_neighbors`] there is no `LIMIT` (a cap would
    /// silently drop walk candidates) and each edge carries its `fact_embedding`.
    /// `group_ids: None` or an empty slice means every group. Invalidated edges are returned only
    /// when `include_invalidated` is set. Results are ordered by edge uuid (deterministic).
    pub fn get_walk_edges(
        &self,
        frontier: &[String],
        group_ids: Option<&[&str]>,
        include_invalidated: bool,
    ) -> Result<Vec<RelatesToEdge>, Error> {
        if frontier.is_empty() {
            return Ok(vec![]);
        }
        let mut conds: Vec<&str> = Vec::new();
        if matches!(group_ids, Some(g) if !g.is_empty()) {
            conds.push("rn.group_id IN $gids");
        }
        if !include_invalidated {
            conds.push("rn.invalid_at IS NULL");
        }
        let mut params = serde_json::json!({ "uuids": frontier });
        if let Some(gids) = group_ids {
            if !gids.is_empty() {
                params["gids"] = serde_json::json!(gids);
            }
        }
        let extra = if conds.is_empty() {
            String::new()
        } else {
            format!(" AND {}", conds.join(" AND "))
        };
        let ret = "RETURN rn.uuid, rn.name, src.uuid, dst.uuid, rn.group_id, rn.fact, \
             rn.valid_at, rn.invalid_at, rn.attributes, rn.fact_embedding, rn.created_at, \
             rn.relation_type, rn.ingested_at, rn.episodes, rn.warrant, rn.valid_at_source";
        let out_sql = format!(
            "MATCH (src:Entity)-[:RELATES_TO]->(rn:RelatesToNode_)-[:RELATES_TO]->(dst:Entity) \
             WHERE src.uuid IN $uuids{extra} {ret}"
        );
        let in_sql = format!(
            "MATCH (src:Entity)-[:RELATES_TO]->(rn:RelatesToNode_)-[:RELATES_TO]->(dst:Entity) \
             WHERE dst.uuid IN $uuids{extra} {ret}"
        );
        let mut edges = self.collect_full_relates_to_edges(&out_sql, params.clone())?;
        edges.extend(self.collect_full_relates_to_edges(&in_sql, params)?);
        // An edge whose both endpoints are in the frontier matches both queries.
        edges.sort_by(|a, b| a.uuid.cmp(&b.uuid));
        edges.dedup_by(|a, b| a.uuid == b.uuid);
        Ok(edges)
    }

    /// Returns Entity nodes mentioned by the **live** episodes of `source` (issue #853,
    /// ADR-0853): episodes that belong to `source` under the exact source-identity rule
    /// ([`crate::source_identity`] — stored `source_file` equality, or the safe legacy rule for a
    /// row with none), and that are believed now. Never a substring match, so `https://a.com/p`
    /// does not return entities only `https://a.com/page` supports.
    ///
    /// "Live" is the chunk-lineage predicate ([`Self::live_episode_uuids_for_chunk`]: not
    /// superseded, or a document supersession not yet effective) plus the exclusion of a pending
    /// or abandoned document-mode revision (`revision_id` set, `revision_committed_at` NULL),
    /// which was never believed. An entity is returned when at least one live episode of the
    /// source mentions it. The optional group filter applies to the entity's `group_id`, and
    /// `LIMIT` applies after the source filter, so the result is never under-filled.
    pub fn get_entities_by_source(
        &self,
        source: &str,
        group_ids: Option<&[&str]>,
        limit: usize,
    ) -> Result<Vec<EntityRow>, Error> {
        let live_at = ingested_at_or_now("");
        let uuids = self.episode_uuids_for_source(source, None, Some(&live_at))?;
        if uuids.is_empty() {
            return Ok(Vec::new());
        }
        let (cypher, params): (&str, serde_json::Value) = match group_ids {
            Some(gids) if !gids.is_empty() => (
                "MATCH (ep:Episodic)-[:MENTIONS]->(e:Entity) \
                 WHERE ep.uuid IN $uuids AND e.group_id IN $gids \
                 RETURN DISTINCT e.uuid, e.name, e.group_id, e.labels, e.created_at, \
                 e.summary, e.attributes, e.kind, e.ingested_at, e.aliases LIMIT $limit",
                serde_json::json!({ "uuids": uuids, "gids": gids, "limit": limit as i64 }),
            ),
            _ => (
                "MATCH (ep:Episodic)-[:MENTIONS]->(e:Entity) \
                 WHERE ep.uuid IN $uuids \
                 RETURN DISTINCT e.uuid, e.name, e.group_id, e.labels, e.created_at, \
                 e.summary, e.attributes, e.kind, e.ingested_at, e.aliases LIMIT $limit",
                serde_json::json!({ "uuids": uuids, "limit": limit as i64 }),
            ),
        };
        let result = self.query_params(cypher, params)?;
        let mut rows = Vec::new();
        for row in result {
            rows.push(EntityRow {
                uuid: value_as_string(&row[0]),
                name: value_as_string(&row[1]),
                group_id: value_as_string(&row[2]),
                labels: value_as_str_list(&row[3]),
                created_at: value_as_timestamp_str(&row[4]),
                summary: value_as_string(&row[5]),
                attributes: value_as_string(&row[6]),
                kind: value_as_kind(&row[7]),
                ingested_at: value_as_timestamp_str(&row[8]),
                aliases: value_as_str_list(&row[9]),
                ..Default::default()
            });
        }
        Ok(rows)
    }

    /// UUIDs of the episodes that belong to `source` under the exact source-identity rule
    /// (issue #853, ADR-0853), optionally restricted to `group_ids` and to episodes live at
    /// `live_at`.
    ///
    /// Cypher returns a candidate superset — rows whose stored `source_file` equals `source`, and
    /// legacy rows (no stored `source_file`) whose `source_description` equals `source` or starts
    /// with `source + ":"` — and [`crate::source_identity::episode_matches_source`] decides each
    /// row exactly. Every legacy row the rule can attribute to `source` satisfies one of those two
    /// predicates, so the candidate set is complete; the Rust filter removes the over-matches
    /// (`https://a.com:8443/x:c1` for `https://a.com`). No Cypher string concatenation is needed.
    fn episode_uuids_for_source(
        &self,
        source: &str,
        group_ids: Option<&[&str]>,
        live_at: Option<&str>,
    ) -> Result<Vec<String>, Error> {
        let mut cypher = String::from(
            "MATCH (ep:Episodic) WHERE (ep.source_file = $src \
             OR ((ep.source_file IS NULL OR ep.source_file = '') \
                 AND (ep.source_description = $src \
                      OR ep.source_description STARTS WITH $prefix)))",
        );
        let mut params = serde_json::json!({ "src": source, "prefix": format!("{source}:") });
        if let Some(gids) = group_ids {
            cypher.push_str(" AND ep.group_id IN $gids");
            params["gids"] = serde_json::json!(gids);
        }
        if let Some(at) = live_at {
            cypher.push_str(" AND ");
            cypher.push_str(LIVE_EPISODE_PREDICATE);
            params["live_at"] = serde_json::json!(at);
        }
        cypher.push_str(
            " RETURN ep.uuid, ep.source_file, ep.source_description, ep.name, ep.write_path",
        );
        Ok(self
            .query_params(&cypher, params)?
            .into_iter()
            .filter(|row| {
                let source_file = value_as_optional_string(&row[1]);
                let write_path = value_as_optional_string(&row[4]);
                crate::source_identity::episode_matches_source(
                    source_file.as_deref(),
                    &value_as_string(&row[2]),
                    &value_as_string(&row[3]),
                    write_path.as_deref(),
                    source,
                )
            })
            .map(|row| value_as_string(&row[0]))
            .collect())
    }

    fn collect_uuid_score_pairs(
        &self,
        cypher: &str,
        params: serde_json::Value,
    ) -> Result<Vec<(String, f64)>, Error> {
        let result = self.query_params(cypher, params)?;
        let mut pairs = Vec::new();
        for row in result {
            let uuid = value_as_string(&row[0]);
            let score = value_as_f64(&row[1]);
            pairs.push((uuid, score));
        }
        Ok(pairs)
    }

    /// Brute-force cosine similarity to find the best-matching Entity in a group (AD-4),
    /// confined to the default kind (issue #615, FR-010).
    pub fn brute_force_similar_entity(
        &self,
        name_embedding: &[f32],
        group_id: &str,
        threshold: f32,
    ) -> Result<Option<EntityRow>, Error> {
        self.brute_force_similar_entity_kind(
            name_embedding,
            group_id,
            threshold,
            crate::types::DEFAULT_KIND,
        )
    }

    /// [`Self::brute_force_similar_entity`] confined to `kind` (issue #616): dedup never
    /// compares across kinds, so an identity-bearing kind only ever merges into its own kind.
    pub fn brute_force_similar_entity_kind(
        &self,
        name_embedding: &[f32],
        group_id: &str,
        threshold: f32,
        kind: &str,
    ) -> Result<Option<EntityRow>, Error> {
        Ok(self
            .brute_force_select(name_embedding, None, group_id, threshold, kind)?
            .candidate)
    }

    /// Name-aware [`Self::brute_force_similar_entity_kind`] for extraction-time dedup (issue
    /// #650, ADR-0650): above-threshold candidates are ranked (similarity descending, uuid
    /// ascending) and any whose name fails the identifier-mismatch veto against `incoming_name`
    /// is discarded *before* the best is picked, so a vetoed best match cannot hide a valid
    /// lower-ranked alias. The result is identical to
    /// [`Self::hybrid_dedup_similar_entity_kind_for_name`] on the same candidate set.
    pub fn brute_force_similar_entity_kind_for_name(
        &self,
        name_embedding: &[f32],
        incoming_name: &str,
        group_id: &str,
        threshold: f32,
        kind: &str,
    ) -> Result<DedupSelection, Error> {
        self.brute_force_select(
            name_embedding,
            Some(incoming_name),
            group_id,
            threshold,
            kind,
        )
    }

    fn brute_force_select(
        &self,
        name_embedding: &[f32],
        incoming_name: Option<&str>,
        group_id: &str,
        threshold: f32,
        kind: &str,
    ) -> Result<DedupSelection, Error> {
        let result = self.query_params(
            // Confined to one kind (issue #615, FR-010; #616) — see
            // `get_entity_embeddings_by_uuids_kind`. A NULL kind is a default-kind row.
            "MATCH (e:Entity) WHERE e.group_id = $gid AND (e.kind = $kind OR ((e.kind IS NULL OR e.kind = '') AND $kind = 'Entity')) \
             RETURN e.uuid, e.name, e.group_id, e.labels, e.created_at, \
             e.name_embedding, e.summary, e.attributes, e.kind, e.ingested_at, e.aliases",
            serde_json::json!({ "gid": group_id, "kind": kind }),
        )?;
        let mut ranked: Vec<(f32, EntityRow)> = Vec::new();

        for row in result {
            let stored_embedding = value_as_float_array(&row[5]);
            if stored_embedding.is_empty() {
                continue;
            }
            let sim = cosine_similarity(name_embedding, &stored_embedding);
            if sim >= threshold {
                ranked.push((
                    sim,
                    EntityRow {
                        uuid: value_as_string(&row[0]),
                        name: value_as_string(&row[1]),
                        group_id: value_as_string(&row[2]),
                        labels: value_as_str_list(&row[3]),
                        created_at: value_as_timestamp_str(&row[4]),
                        name_embedding: stored_embedding,
                        summary: value_as_string(&row[6]),
                        attributes: value_as_string(&row[7]),
                        kind: value_as_kind(&row[8]),
                        ingested_at: value_as_timestamp_str(&row[9]),
                        aliases: value_as_str_list(&row[10]),
                        episode_uuids: vec![],
                        source_descriptions: vec![],
                        ..Default::default()
                    },
                ));
            }
        }
        ranked.sort_by(|(sa, ra), (sb, rb)| {
            sb.partial_cmp(sa)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| ra.uuid.cmp(&rb.uuid))
        });
        let mut vetoed = 0;
        for (_, row) in ranked {
            if incoming_name
                .is_some_and(|n| crate::identifier_veto::identifier_mismatch(n, &row.name))
            {
                vetoed += 1;
                continue;
            }
            return Ok(DedupSelection {
                candidate: Some(row),
                vetoed,
            });
        }
        Ok(DedupSelection {
            candidate: None,
            vetoed,
        })
    }

    /// Returns the number of Entity nodes in the given group. Returns 0 when the group is empty.
    pub fn entity_count_in_group(&self, group_id: &str) -> Result<usize, Error> {
        let rows = self.query_params(
            "MATCH (e:Entity) WHERE e.group_id = $gid RETURN count(e)",
            serde_json::json!({ "gid": group_id }),
        )?;
        if let Some(row) = rows.into_iter().next() {
            Ok(value_as_usize(&row[0]))
        } else {
            Ok(0)
        }
    }

    /// Fetches (uuid, name_embedding) pairs for a slice of UUIDs.
    /// Excludes entities whose stored embedding is empty.
    pub fn get_entity_embeddings_by_uuids(
        &self,
        uuids: &[String],
    ) -> Result<Vec<(String, Vec<f32>)>, Error> {
        self.get_entity_embeddings_by_uuids_kind(uuids, crate::types::DEFAULT_KIND)
    }

    /// [`Self::get_entity_embeddings_by_uuids`] confined to `kind` (issue #616).
    pub fn get_entity_embeddings_by_uuids_kind(
        &self,
        uuids: &[String],
        kind: &str,
    ) -> Result<Vec<(String, Vec<f32>)>, Error> {
        if uuids.is_empty() {
            return Ok(vec![]);
        }
        let result = self.query_params(
            // Dedup candidates are confined to one kind (issue #615, FR-010; #616): a `Merge`
            // decision appends extracted text to the matched entity, which must never be a node
            // of another kind (e.g. an asserted non-`Entity`-kind node, or a differently-kinded
            // identity-bearing one). A NULL kind is a not-yet-backfilled default row.
            "MATCH (e:Entity) WHERE e.uuid IN $uuids \
             AND (e.kind = $kind OR ((e.kind IS NULL OR e.kind = '') AND $kind = 'Entity')) \
             RETURN e.uuid, e.name_embedding",
            serde_json::json!({ "uuids": uuids, "kind": kind }),
        )?;
        let mut pairs = Vec::new();
        for row in result {
            let emb = value_as_float_array(&row[1]);
            if !emb.is_empty() {
                pairs.push((value_as_string(&row[0]), emb));
            }
        }
        Ok(pairs)
    }

    /// Hybrid HNSW + BM25 dedup: retrieves CANDIDATE_K candidates per path, fuses with RRF,
    /// cosine-rechecks the full fused set against `threshold`, and returns the best match.
    ///
    /// Note: the `ef` search parameter is not configurable through lbug's Rust binding as of
    /// 0.21.0 (re-verified: `SystemConfig` has no ef/HNSW-search field); the lbug default is used.
    pub fn hybrid_dedup_similar_entity(
        &self,
        name_embedding: &[f32],
        entity_name: &str,
        group_id: &str,
        threshold: f32,
    ) -> Result<Option<EntityRow>, Error> {
        self.hybrid_dedup_similar_entity_kind(
            name_embedding,
            entity_name,
            group_id,
            threshold,
            crate::types::DEFAULT_KIND,
        )
    }

    /// [`Self::hybrid_dedup_similar_entity`] confined to `kind` (issue #616). For the default
    /// kind the candidate searches are unchanged (group-scoped, kind filtered afterwards in
    /// `get_entity_embeddings_by_uuids_kind`), so flagless groups behave exactly as before. For
    /// an identity-bearing kind the searches themselves are kind-filtered, so its entities are
    /// not crowded out of the 200-candidate window by the (usually far more numerous) default
    /// kind.
    pub fn hybrid_dedup_similar_entity_kind(
        &self,
        name_embedding: &[f32],
        entity_name: &str,
        group_id: &str,
        threshold: f32,
        kind: &str,
    ) -> Result<Option<EntityRow>, Error> {
        match self
            .hybrid_ranked(name_embedding, entity_name, group_id, threshold, kind)?
            .into_iter()
            .next()
        {
            Some((_, uuid)) => self.get_entity_by_uuid(&uuid),
            None => Ok(None),
        }
    }

    /// Name-aware [`Self::hybrid_dedup_similar_entity_kind`] for extraction-time dedup (issue
    /// #650, ADR-0650): the cosine-rechecked candidates are ranked (similarity descending, uuid
    /// ascending) and walked in order, discarding any whose name fails the identifier-mismatch
    /// veto against `entity_name`, so a vetoed best match cannot hide a valid lower-ranked alias.
    pub fn hybrid_dedup_similar_entity_kind_for_name(
        &self,
        name_embedding: &[f32],
        entity_name: &str,
        group_id: &str,
        threshold: f32,
        kind: &str,
    ) -> Result<DedupSelection, Error> {
        let mut vetoed = 0;
        for (_, uuid) in
            self.hybrid_ranked(name_embedding, entity_name, group_id, threshold, kind)?
        {
            let Some(row) = self.get_entity_by_uuid(&uuid)? else {
                continue;
            };
            if crate::identifier_veto::identifier_mismatch(entity_name, &row.name) {
                vetoed += 1;
                continue;
            }
            return Ok(DedupSelection {
                candidate: Some(row),
                vetoed,
            });
        }
        Ok(DedupSelection {
            candidate: None,
            vetoed,
        })
    }

    /// Hybrid candidate retrieval shared by the plain and name-aware variants: the cosine-rechecked
    /// `(similarity, uuid)` pairs at or above `threshold`, ordered similarity descending then uuid
    /// ascending.
    fn hybrid_ranked(
        &self,
        name_embedding: &[f32],
        entity_name: &str,
        group_id: &str,
        threshold: f32,
        kind: &str,
    ) -> Result<Vec<(f32, String)>, Error> {
        const CANDIDATE_K: usize = 200;

        let (vector_candidates, bm25_candidates) = if kind == crate::types::DEFAULT_KIND {
            (
                self.vector_search_entities(name_embedding, Some(&[group_id]), CANDIDATE_K)?,
                self.fts_search_entities(entity_name, Some(&[group_id]), CANDIDATE_K)?,
            )
        } else {
            (
                self.vector_search_entities_kind(
                    name_embedding,
                    Some(&[group_id]),
                    Some(kind),
                    CANDIDATE_K,
                )?,
                self.fts_search_entities_kind(
                    entity_name,
                    Some(&[group_id]),
                    Some(kind),
                    CANDIDATE_K,
                )?,
            )
        };
        let fused_uuids = crate::search::rrf_fuse(&[&bm25_candidates, &vector_candidates]);

        let candidate_embeddings = self.get_entity_embeddings_by_uuids_kind(&fused_uuids, kind)?;

        let mut ranked: Vec<(f32, String)> = candidate_embeddings
            .into_iter()
            .filter_map(|(uuid, emb)| {
                let sim = cosine_similarity(name_embedding, &emb);
                (sim >= threshold).then_some((sim, uuid))
            })
            .collect();
        ranked.sort_by(|(sa, ua), (sb, ub)| {
            sb.partial_cmp(sa)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| ua.cmp(ub))
        });
        Ok(ranked)
    }

    /// Returns an EntityRow by exact name match. Returns the first match if multiple exist.
    pub fn get_entity_by_name(
        &self,
        name: &str,
        group_id: &str,
    ) -> Result<Option<EntityRow>, Error> {
        let rows = self.query_params(
            "MATCH (e:Entity) WHERE e.name = $name AND e.group_id = $gid \
             RETURN e.uuid, e.name, e.group_id, e.labels, e.created_at, \
             e.summary, e.attributes, e.kind, e.ingested_at, e.aliases LIMIT 1",
            serde_json::json!({ "name": name, "gid": group_id }),
        )?;
        if let Some(row) = rows.into_iter().next() {
            Ok(Some(EntityRow {
                uuid: value_as_string(&row[0]),
                name: value_as_string(&row[1]),
                group_id: value_as_string(&row[2]),
                labels: value_as_str_list(&row[3]),
                created_at: value_as_timestamp_str(&row[4]),
                summary: value_as_string(&row[5]),
                attributes: value_as_string(&row[6]),
                kind: value_as_kind(&row[7]),
                ingested_at: value_as_timestamp_str(&row[8]),
                aliases: value_as_str_list(&row[9]),
                ..Default::default()
            }))
        } else {
            Ok(None)
        }
    }

    /// Returns an EntityRow by case-insensitive, whitespace-normalised name match.
    ///
    /// Answered by an equality lookup against the materialized `Entity.lookup_key` column
    /// (`group_id + '\x1f' + lower(name)`, computed host-side via `compute_lookup_key` —
    /// never via Cypher `lower()`, so the predicate stays index-pushdownable) and its
    /// secondary ART index `entity_lookup_key_idx` (issue #221, ADR-0221; supersedes
    /// ADR-0038's in-process `NameIndex`). Because the database is now the sole source of
    /// truth for this lookup, there is no separate in-process copy that can go stale for any
    /// row written through `insert_entity`/`update_entity_core` — a hit here is correct for
    /// any row whose `lookup_key` reflects its current `name`/`group_id`.
    ///
    /// A miss can still occur for a row whose `lookup_key` was never written — e.g. one
    /// created by raw Cypher via the `cypher` MCP scope, or by a second process writing the
    /// DB file directly (FR-011's documented, accepted limitation for this call site). The same
    /// class of out-of-band write can also leave a row with a *non-NULL but stale* `lookup_key`
    /// (e.g. a raw-Cypher rename that updates `name` without updating `lookup_key`) — a hit in
    /// that case returns the row under its *old* identity, not merely a miss. This, too, is
    /// FR-011's accepted limitation for this call site; `get_entity_by_name_ci_with_scan_fallback`
    /// re-verifies every hit against the requested `name`/`group_id` specifically because the
    /// authority site (FR-010) cannot tolerate either failure shape. There is deliberately no
    /// scan fallback or hit-verification here — see `get_entity_by_name_ci_with_scan_fallback`
    /// for the endpoint-authority call site that needs both, and ADR-0283 for why the two are
    /// kept separate.
    pub fn get_entity_by_name_ci(
        &self,
        name: &str,
        group_id: &str,
        kind: &str,
    ) -> Result<Option<EntityRow>, Error> {
        let key = compute_lookup_key(group_id, kind, name);
        let rows = self.query_params(
            "MATCH (e:Entity) WHERE e.lookup_key = $key \
             RETURN e.uuid, e.name, e.group_id, e.labels, e.created_at, \
             e.name_embedding, e.summary, e.attributes, e.kind, e.ingested_at, e.aliases \
             ORDER BY e.created_at ASC, e.uuid ASC LIMIT 1",
            serde_json::json!({ "key": key }),
        )?;
        Ok(rows.into_iter().next().map(|row| EntityRow {
            uuid: value_as_string(&row[0]),
            name: value_as_string(&row[1]),
            group_id: value_as_string(&row[2]),
            labels: value_as_str_list(&row[3]),
            created_at: value_as_timestamp_str(&row[4]),
            name_embedding: value_as_float_array(&row[5]),
            summary: value_as_string(&row[6]),
            attributes: value_as_string(&row[7]),
            kind: value_as_kind(&row[8]),
            ingested_at: value_as_timestamp_str(&row[9]),
            aliases: value_as_str_list(&row[10]),
            episode_uuids: vec![],
            source_descriptions: vec![],
            ..Default::default()
        }))
    }

    /// Every entity whose `lookup_key` is one of `keys` — **all** rows per key, ordered
    /// `ingested_at ASC, uuid ASC` (issue #1005, ADR-1005). The order is applied by the database,
    /// at its full timestamp precision: the `ingested_at` *string* on a row is truncated to whole
    /// seconds, so two rows committed in the same second are distinguishable only by this order. One indexed `IN` probe against
    /// `entity_lookup_key_idx`.
    ///
    /// This is the batched, multi-row sibling of [`Self::get_entity_by_name_ci`] (which is
    /// `LIMIT 1` and so cannot tell one holder from several). It backs the Phase C commit-time
    /// re-resolution (`commit_rebind`), where "exactly one live holder" and "several holders"
    /// must be told apart. Keys come from `compute_lookup_key`; like `get_entity_by_name_ci` it
    /// has no scan fallback and misses rows whose `lookup_key` was never written (ADR-0283).
    /// `Merged` tombstones are returned — the caller filters or follows them. Rows carry no
    /// `name_embedding`.
    pub(crate) fn entities_by_lookup_keys(&self, keys: &[String]) -> Result<Vec<EntityRow>, Error> {
        if keys.is_empty() {
            return Ok(vec![]);
        }
        let rows = self.query_params(
            "MATCH (e:Entity) WHERE e.lookup_key IN $keys \
             RETURN e.uuid, e.name, e.group_id, e.labels, e.created_at, \
             e.summary, e.attributes, e.kind, e.ingested_at, e.aliases \
             ORDER BY e.ingested_at ASC, e.uuid ASC",
            serde_json::json!({ "keys": keys }),
        )?;
        Ok(rows
            .into_iter()
            .map(|row| EntityRow {
                uuid: value_as_string(&row[0]),
                name: value_as_string(&row[1]),
                group_id: value_as_string(&row[2]),
                labels: value_as_str_list(&row[3]),
                created_at: value_as_timestamp_str(&row[4]),
                summary: value_as_string(&row[5]),
                attributes: value_as_string(&row[6]),
                kind: value_as_kind(&row[7]),
                ingested_at: value_as_timestamp_str(&row[8]),
                aliases: value_as_str_list(&row[9]),
                ..Default::default()
            })
            .collect())
    }

    /// Records `kind` in the known-kinds registry (issue #615). Superset-only: never removes.
    pub(crate) fn register_kind(&self, kind: &str) {
        let mut set = self
            .lookup_key_status
            .known_kinds
            .write()
            .unwrap_or_else(|p| p.into_inner());
        if !set.contains(kind) {
            set.insert(kind.to_string());
        }
    }

    /// Snapshot of the known-kinds registry (always contains the default kind).
    pub(crate) fn known_kinds(&self) -> Vec<String> {
        self.lookup_key_status
            .known_kinds
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// Re-seeds the known-kinds registry from the database (`SELECT DISTINCT kind`). Best-effort:
    /// on a fresh database with no `Entity` table (or before the `kind` column exists) the query
    /// fails and the registry keeps what it has. Called at open, and from the post-replay
    /// backfill funnel, so kinds arriving via WAL replay are visible to broad resolution.
    pub fn refresh_known_kinds(&self) {
        if let Ok(rows) = self.query_params(
            "MATCH (e:Entity) RETURN DISTINCT e.kind",
            serde_json::json!({}),
        ) {
            for row in rows {
                let k = value_as_kind(&row[0]);
                self.register_kind(&k);
            }
        }
    }

    /// Broad (kind-less) name resolution across **all** kinds (issue #615 D2's read rule): the
    /// per-kind winner (`created_at ASC, uuid ASC`, as `get_entity_by_name_ci`) for every kind
    /// holding an entity named `name` in `group_id` — at most one row per kind, ordered
    /// `created_at ASC, uuid ASC`. One indexed probe per known kind (see `known_kinds`); on a
    /// total miss it falls back to a group scan — like `get_entity_by_name_ci_with_scan_fallback`
    /// — which also self-heals rows whose `kind`/`lookup_key` were never written.
    ///
    /// `Merged` tombstones are **not** filtered here: a tombstone shares its canonical's key, so
    /// it can be a kind's winner, and the caller forwards it through `merged_into` exactly as it
    /// does on the exact-kind path (D5 keeps that chain inside one kind). Callers treat
    /// `len() > 1` as ambiguity (`Error::AmbiguousEntity`) — never pick one.
    pub fn resolve_entities_by_name_any_kind(
        &self,
        name: &str,
        group_id: &str,
    ) -> Result<Vec<EntityRow>, Error> {
        let mut out: Vec<EntityRow> = Vec::new();
        for kind in self.known_kinds() {
            if let Some(row) = self.get_entity_by_name_ci(name, group_id, &kind)? {
                if row.group_id == group_id
                    && row.kind == kind
                    && row.name.trim().to_lowercase() == name.trim().to_lowercase()
                {
                    out.push(row);
                }
            }
        }
        if out.is_empty() {
            // Total miss: a row may exist under an unregistered kind or with a stale/NULL key.
            self.record_lookup_key_fallback_scan();
            let mut seen_kinds = BTreeSet::new();
            for row in self.scan_entities_by_name_ci(name, group_id, None)? {
                self.self_heal_lookup_key(&row);
                self.register_kind(&row.kind);
                // The scan is ordered `created_at, uuid`: the first row per kind is its winner.
                if seen_kinds.insert(row.kind.clone()) {
                    out.push(row);
                }
            }
        }
        out.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.uuid.cmp(&b.uuid))
        });
        Ok(out)
    }

    /// Name resolution confined to `kinds` (issue #616): the per-kind winner (as
    /// `get_entity_by_name_ci`) for every listed kind holding an entity named `name` in
    /// `group_id`, ordered `created_at ASC, uuid ASC`. Used by extraction's cross-batch edge
    /// endpoint resolution, which must see the default kind plus the group's identity-bearing
    /// kinds but never asserted kinds it did not create (#615: extraction never touches them).
    ///
    /// One indexed probe per kind; whenever any listed kind's probe missed, a single group scan
    /// (which also self-heals rows whose `kind`/`lookup_key` were never written) is filtered to
    /// `kinds` and fills in only the kinds the probes did not resolve. Scanning on a partial
    /// miss, not just a total one, keeps a NULL-keyed row of one kind from being masked by an
    /// indexed row of another. Callers treat `len() > 1` as ambiguity.
    pub fn resolve_entities_by_name_in_kinds(
        &self,
        name: &str,
        group_id: &str,
        kinds: &[String],
    ) -> Result<Vec<EntityRow>, Error> {
        let wanted = name.trim().to_lowercase();
        let mut out: Vec<EntityRow> = Vec::new();
        for kind in kinds {
            if let Some(row) = self.get_entity_by_name_ci(name, group_id, kind)? {
                if row.group_id == group_id
                    && &row.kind == kind
                    && row.name.trim().to_lowercase() == wanted
                {
                    out.push(row);
                }
            }
        }
        // Scan whenever any requested kind missed its probe, not only on a total miss: a kind
        // whose same-named row has a NULL/stale `lookup_key` would otherwise be hidden by a
        // sibling kind's indexed hit, turning an ambiguous name into a silent `Found`.
        let mut seen_kinds: BTreeSet<String> = out.iter().map(|r| r.kind.clone()).collect();
        let distinct_kinds: BTreeSet<&String> = kinds.iter().collect();
        if seen_kinds.len() < distinct_kinds.len() {
            self.record_lookup_key_fallback_scan();
            for row in self.scan_entities_by_name_ci(name, group_id, None)? {
                if !kinds.contains(&row.kind) {
                    continue;
                }
                self.self_heal_lookup_key(&row);
                // The scan is ordered `created_at, uuid`: the first row per kind is its winner,
                // and kinds the probes already resolved keep the probe's row.
                if seen_kinds.insert(row.kind.clone()) {
                    out.push(row);
                }
            }
        }
        out.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.uuid.cmp(&b.uuid))
        });
        Ok(out)
    }

    /// Case-insensitive, whitespace-normalised name lookup for the endpoint-authority call
    /// site (issue #283 / #218 / #221 FR-010): unlike `get_entity_by_name_ci`, a miss here
    /// does not mean "the entity doesn't exist" — it may mean this row's `lookup_key` was
    /// never written (raw Cypher writes, a second writer process; see FR-011). That call site
    /// treats "does this entity exist anywhere in the group" as an authority question, so a
    /// miss falls back to a bounded, single-row database scan rather than trusting the index
    /// alone.
    ///
    /// On a scan hit, the row's `lookup_key` is self-healed with a `SET` so subsequent lookups
    /// hit the index directly — this is the mechanism that keeps FR-010's guarantee equivalent
    /// to ADR-0283's, now that `lookup_key` is a persisted column rather than a process-local
    /// structure that self-heals on restart. Every fallback scan is counted regardless of
    /// outcome (SC-004/FR-012), so staleness stays observable through `knowledge_status`.
    ///
    /// An indexed hit is also re-verified against the requested `name`/`group_id` before being
    /// trusted (unlike the plain `get_entity_by_name_ci`, which does not — FR-011's accepted
    /// limitation for the three non-authority sites). This guards a specific staleness shape a
    /// NULL/missing `lookup_key` alone doesn't cover: an out-of-band write (raw Cypher, a
    /// second process) can rename an `Entity` row without updating its `lookup_key`, leaving a
    /// *non-NULL but stale* key that still matches the row's *old* name. Without this check,
    /// a lookup for that old name would return the row under its new identity — the wrong
    /// entity for the query, not merely a miss — which would corrupt edge-endpoint resolution
    /// at this authority site. On a mismatch, this falls through to the scan (which reflects
    /// live data) exactly as a plain miss would.
    ///
    /// Callers MUST use this sparingly (FR-002): it is intended for a batch's deduplicated
    /// set of unresolved names (e.g. `episode.rs`'s `missing_names`), not per-edge/per-entity
    /// use, or it reintroduces the full-scan cost ADR-0038 removed.
    pub fn get_entity_by_name_ci_with_scan_fallback(
        &self,
        name: &str,
        group_id: &str,
        kind: &str,
    ) -> Result<Option<EntityRow>, Error> {
        if let Some(row) = self.get_entity_by_name_ci(name, group_id, kind)? {
            if row.group_id == group_id
                && row.kind == kind
                && row.name.trim().to_lowercase() == name.trim().to_lowercase()
            {
                return Ok(Some(row));
            }
            // The indexed hit's lookup_key matched, but the row's live name/group_id/kind no
            // longer does — a stale (non-NULL) key from an out-of-band rename. Treat this
            // exactly like a miss: fall through to the scan below, which reflects live data.
        }
        self.record_lookup_key_fallback_scan();
        let scanned = self
            .scan_entities_by_name_ci(name, group_id, Some(kind))?
            .into_iter()
            .next();
        if let Some(ref row) = scanned {
            self.self_heal_lookup_key(row);
        }
        Ok(scanned)
    }

    /// Repairs a row's `kind` and `lookup_key` after a fallback scan found it (non-fatal).
    ///
    /// The scan read and this SET are two independent statements, not one transaction — a
    /// concurrent update_entity_core rename between them would already have persisted its own
    /// correct lookup_key for the new name. Scoping the SET to the exact name/group_id this scan
    /// observed makes it a no-op in that case (0 rows matched) instead of clobbering the fresher
    /// value with one derived from stale data.
    fn self_heal_lookup_key(&self, row: &EntityRow) {
        let key = compute_lookup_key(&row.group_id, &row.kind, &row.name);
        if let Err(e) = self.exec_params(
            "MATCH (e:Entity {uuid: $uuid, name: $expected_name, group_id: $expected_group_id}) \
             SET e.kind = $kind, e.lookup_key = $key",
            serde_json::json!({
                "uuid": row.uuid,
                "expected_name": row.name,
                "expected_group_id": row.group_id,
                "kind": row.kind,
                "key": key,
            }),
        ) {
            eprintln!(
                "liminis-context-graph: lookup_key self-heal failed for uuid={} (non-fatal): {e}",
                row.uuid
            );
        }
    }

    /// Bounded (to one group), full scan backing `get_entity_by_name_ci_with_scan_fallback`'s
    /// miss path. Reproduces the index's own winner-selection rule (`ORDER BY created_at
    /// ASC, uuid ASC`, first match) and, per the resolved spec assumption, does not filter out
    /// `Merged`-labelled tombstones — the index itself resolves through them (see
    /// `corrections::merge_entities`), so a fallback that filtered them would disagree with
    /// the index on what "resolves" means for a merged-away alias.
    ///
    /// The name comparison is done in Rust via `.trim().to_lowercase()` — the exact same
    /// normalisation `compute_lookup_key` uses — rather than Cypher's `lower(e.name)`, for two
    /// reasons this fallback specifically cannot risk getting wrong: `lower(e.name)` alone
    /// doesn't trim, so a row whose `name` carries incidental whitespace would silently miss a
    /// query for its trimmed name; and there is no guarantee lbug's Cypher `lower()` folds
    /// non-ASCII names identically to Rust's `str::to_lowercase()` (`compute_lookup_key`'s own
    /// doc comment). Both gaps land precisely on the out-of-band/raw-Cypher-written rows this
    /// fallback exists to catch (FR-010).
    ///
    /// This is not a cold path — it fires for every name an extractor mentions but never
    /// resolves, which in `episode.rs`'s Phase C is routine LLM output. The `RETURN` list is
    /// therefore kept to the scalar columns needed to find candidates (`uuid`, `name`,
    /// `group_id`, `created_at`); it deliberately excludes `name_embedding`/`summary`/
    /// `attributes` so a full-group scan doesn't also transfer and sort every row's vector. Each
    /// candidate's full row is hydrated separately via `get_entity_by_uuid` — at most one extra
    /// point lookup on the common case, nothing at all on a miss.
    ///
    /// The scalar scan and a candidate's hydration are two independent statements, not one
    /// transaction, so a candidate that wins the scan can be concurrently deleted (e.g. by
    /// `corrections::merge_entities`'s `DETACH DELETE`, or a group purge) before hydration runs
    /// — `get_entity_by_uuid` then returns `None` for a candidate the scan just saw as live. A
    /// single hydration miss must not be reported as an overall "not found": that would let this
    /// endpoint-authority path (FR-010) tell `episode.rs` a live, matching entity doesn't exist,
    /// prompting it to create a duplicate. Instead, fall through to the next same-named candidate
    /// in scan order, exactly as `get_entity_by_name_ci_with_scan_fallback`'s sibling test
    /// (`deleting_the_winner_falls_through_to_the_next_same_named_row`) already establishes for
    /// the indexed path's single atomic `ORDER BY ... LIMIT 1` query — this loop reproduces that
    /// same "next surviving candidate" behavior across two statements instead of getting it for
    /// free from one.
    fn scan_entities_by_name_ci(
        &self,
        name: &str,
        group_id: &str,
        kind: Option<&str>,
    ) -> Result<Vec<EntityRow>, Error> {
        let lower_name = name.trim().to_lowercase();
        let rows = self.query_params(
            "MATCH (e:Entity) WHERE e.group_id = $gid \
             RETURN e.uuid, e.name, e.group_id, e.created_at, e.kind \
             ORDER BY e.created_at ASC, e.uuid ASC",
            serde_json::json!({ "gid": group_id }),
        )?;
        let mut out = Vec::new();
        for row in rows.into_iter().filter(|row| {
            value_as_string(&row[1]).trim().to_lowercase() == lower_name
                && kind.is_none_or(|k| value_as_kind(&row[4]) == k)
        }) {
            let uuid = value_as_string(&row[0]);
            if let Some(entity) = self.get_entity_by_uuid(&uuid)? {
                out.push(entity);
                if kind.is_some() {
                    // Exact-kind: the first surviving candidate wins (see doc above).
                    break;
                }
            }
        }
        Ok(out)
    }

    /// Whether the one-shot `lookup_key` backfill migration (`schema::migrate`) completed
    /// without error (issue #221 FR-012). `true` by default — a fresh DB has no migration to
    /// run. Surfaced through `knowledge_status`'s `name_index_trusted` field (kept on the wire
    /// for IPC/Python-side compatibility; see `LookupKeyStatus`).
    pub fn lookup_key_migrated(&self) -> bool {
        self.lookup_key_status.migrated.load(Ordering::Relaxed)
    }

    /// Total scan-fallback lookups performed by `get_entity_by_name_ci_with_scan_fallback`
    /// since this `Db` was opened (SC-004). Surfaced through `knowledge_status`'s
    /// `name_index_fallback_scans` field (kept on the wire; see `LookupKeyStatus`).
    pub fn lookup_key_fallback_scan_count(&self) -> u64 {
        self.lookup_key_status
            .fallback_scans
            .load(Ordering::Relaxed)
    }

    fn record_lookup_key_fallback_scan(&self) {
        self.lookup_key_status
            .fallback_scans
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Marks the one-shot `lookup_key` backfill migration as failed (issue #221 FR-012), e.g.
    /// when `schema::migrate`'s `ALTER TABLE Entity ADD lookup_key` or its backfill pass
    /// errors. Called from `schema::migrate`; exposed here (not `pub(crate)`) so tests can
    /// simulate the failure posture directly, matching the old `NameIndex` design's
    /// `mark_name_index_untrusted` test seam.
    pub fn mark_lookup_key_migration_failed(&self) {
        self.lookup_key_status
            .migrated
            .store(false, Ordering::Relaxed);
    }

    /// Marks the one-shot `lookup_key` backfill migration as healthy, e.g. when `schema::
    /// migrate`'s persisted `SchemaState` retry (see `schema::ensure_lookup_key_backfill`)
    /// succeeds after a prior failure. Without this, a `Db` that lived through a failed-then-
    /// retried-and-fixed backfill within a single process lifetime would report
    /// `name_index_trusted: false` forever after the first failure, even though the persisted
    /// `SchemaState` marker (and the data itself) is correct — `mark_lookup_key_migration_failed`
    /// is the only other writer of this flag, and it only ever sets it to `false`.
    pub(crate) fn mark_lookup_key_migration_succeeded(&self) {
        self.lookup_key_status
            .migrated
            .store(true, Ordering::Relaxed);
    }

    /// Counts Entity nodes whose lowercased name matches the given name (case-insensitive)
    /// within a group. Primarily used in tests for asserting dedup correctness.
    pub fn count_entities_by_name_ci(&self, name: &str, group_id: &str) -> Result<usize, Error> {
        let lower_name = name.trim().to_lowercase();
        let rows = self.query_params(
            "MATCH (e:Entity) WHERE lower(e.name) = $lower_name AND e.group_id = $gid \
             RETURN count(e)",
            serde_json::json!({ "lower_name": lower_name, "gid": group_id }),
        )?;
        Ok(rows
            .into_iter()
            .next()
            .map(|r| value_as_usize(&r[0]))
            .unwrap_or(0))
    }

    /// Case-insensitive count of *active* (non-`Merged`-tombstoned) entities matching `name`
    /// within `group_id` — filters in Rust after the fetch, mirroring how
    /// `corrections::merge_entities` itself excludes `Merged` rows (`corrections.rs:970`),
    /// rather than a Cypher-side label-list predicate. Unlike `count_entities_by_name_ci`
    /// (which counts every row regardless of tombstone status, used by dedup-regression tests
    /// to assert no *extra* row was created), this is what `cross_group::resolve_endpoint`
    /// needs for ambiguity detection: a name shared by a canonical and its own merged-away
    /// aliases must resolve `Bound` to the canonical, not `Ambiguous` (issue #369 User Story 2
    /// AC 4) — counting tombstones as distinct candidates would contradict that.
    ///
    /// `kind` (issue #615): `Some(k)` counts only kind `k` (an exact-kind ambiguity check, so
    /// same-kind duplicates still count as ambiguous), `None` counts across all kinds.
    pub fn count_active_entities_by_name_ci(
        &self,
        name: &str,
        group_id: &str,
        kind: Option<&str>,
    ) -> Result<usize, Error> {
        let lower_name = name.trim().to_lowercase();
        let rows = self.query_params(
            "MATCH (e:Entity) WHERE lower(e.name) = $lower_name AND e.group_id = $gid \
             RETURN e.labels, e.kind",
            serde_json::json!({ "lower_name": lower_name, "gid": group_id }),
        )?;
        Ok(rows
            .into_iter()
            .filter(|row| !value_as_str_list(&row[0]).contains(&"Merged".to_string()))
            .filter(|row| kind.is_none_or(|k| value_as_kind(&row[1]) == k))
            .count())
    }

    /// `(name, aliases)` of one entity (issue #959), or `None` when it does not exist; a NULL
    /// `aliases` column reads as empty. Read fresh by every alias writer so a union is computed
    /// against the stored set, never a stale in-memory copy.
    pub fn get_entity_alias_state(
        &self,
        uuid: &str,
    ) -> Result<Option<(String, Vec<String>)>, Error> {
        let rows = self.query_params(
            "MATCH (e:Entity {uuid: $uuid}) RETURN e.name, e.aliases",
            serde_json::json!({ "uuid": uuid }),
        )?;
        Ok(rows
            .into_iter()
            .next()
            .map(|r| (value_as_string(&r[0]), value_as_str_list(&r[1]))))
    }

    /// Replaces `aliases` on one entity with the given final list (issue #959). Logged as the
    /// final list, never a read-modify-write, so WAL replay in order reproduces the live set.
    /// Deliberately its own statement: `aliases` is not indexed, but the entity's embedding
    /// columns are, and lbug rejects a plain `SET` that mixes them.
    pub fn update_entity_aliases(&self, uuid: &str, aliases: &[String]) -> Result<(), Error> {
        self.exec_params(
            "MATCH (e:Entity {uuid: $uuid}) SET e.aliases = $aliases",
            serde_json::json!({ "uuid": uuid, "aliases": aliases }),
        )
    }

    /// Every alias-bearing entity in `group_id` (issue #959), full rows including `aliases`.
    /// Backs the Phase B alias lookup: lbug has no index over list elements and Cypher `lower()`
    /// is avoided for Unicode consistency, so matching happens Rust-side over this (small) set.
    /// Includes `Merged` tombstones — the caller filters them.
    pub fn entities_with_aliases(&self, group_id: &str) -> Result<Vec<EntityRow>, Error> {
        let result = self.query_params(
            "MATCH (e:Entity) WHERE e.group_id = $gid AND e.aliases IS NOT NULL \
             AND size(e.aliases) > 0 \
             RETURN e.uuid, e.name, e.group_id, e.labels, e.created_at, \
             e.summary, e.attributes, e.kind, e.ingested_at, e.aliases",
            serde_json::json!({ "gid": group_id }),
        )?;
        let mut rows = Vec::new();
        for row in result {
            rows.push(EntityRow {
                uuid: value_as_string(&row[0]),
                name: value_as_string(&row[1]),
                group_id: value_as_string(&row[2]),
                labels: value_as_str_list(&row[3]),
                created_at: value_as_timestamp_str(&row[4]),
                summary: value_as_string(&row[5]),
                attributes: value_as_string(&row[6]),
                kind: value_as_kind(&row[7]),
                ingested_at: value_as_timestamp_str(&row[8]),
                aliases: value_as_str_list(&row[9]),
                ..Default::default()
            });
        }
        Ok(rows)
    }

    /// The entities mentioned by `doc_id`'s live episodes in `group_id` (issue #973): the candidate
    /// set of document-scoped short-name resolution. "Live" is the predicate of
    /// [`Self::live_episode_uuids_for_doc`] (`superseded_at IS NULL`), so the current revision's
    /// pending episodes count — document mode writes units one at a time (ADR-0785 §4).
    ///
    /// One `(episode_uuid, entity)` pair per `MENTIONS` edge, so the caller can drop episodes a
    /// revision is retiring and then de-duplicate by entity uuid. Includes `Merged` tombstones —
    /// the caller filters them. Rows carry no `name_embedding`.
    pub fn document_mention_candidates(
        &self,
        group_id: &str,
        doc_id: &str,
    ) -> Result<Vec<(String, EntityRow)>, Error> {
        let result = self.query_params(
            "MATCH (ep:Episodic)-[:MENTIONS]->(n:Entity) \
             WHERE ep.group_id = $gid AND ep.doc_id = $doc_id AND ep.superseded_at IS NULL \
             AND n.group_id = $gid \
             RETURN ep.uuid, n.uuid, n.name, n.group_id, n.labels, n.created_at, \
             n.summary, n.attributes, n.kind, n.ingested_at, n.aliases",
            serde_json::json!({ "gid": group_id, "doc_id": doc_id }),
        )?;
        let mut rows = Vec::with_capacity(result.len());
        for row in result {
            rows.push((
                value_as_string(&row[0]),
                EntityRow {
                    uuid: value_as_string(&row[1]),
                    name: value_as_string(&row[2]),
                    group_id: value_as_string(&row[3]),
                    labels: value_as_str_list(&row[4]),
                    created_at: value_as_timestamp_str(&row[5]),
                    summary: value_as_string(&row[6]),
                    attributes: value_as_string(&row[7]),
                    kind: value_as_kind(&row[8]),
                    ingested_at: value_as_timestamp_str(&row[9]),
                    aliases: value_as_str_list(&row[10]),
                    ..Default::default()
                },
            ));
        }
        Ok(rows)
    }

    /// Returns a full EntityRow by UUID.
    pub fn get_entity_by_uuid(&self, uuid: &str) -> Result<Option<EntityRow>, Error> {
        let rows = self.query_params(
            "MATCH (e:Entity {uuid: $uuid}) \
             RETURN e.uuid, e.name, e.group_id, e.labels, e.created_at, \
             e.name_embedding, e.summary, e.attributes, e.kind, e.ingested_at, e.aliases",
            serde_json::json!({ "uuid": uuid }),
        )?;
        if let Some(row) = rows.into_iter().next() {
            Ok(Some(EntityRow {
                uuid: value_as_string(&row[0]),
                name: value_as_string(&row[1]),
                group_id: value_as_string(&row[2]),
                labels: value_as_str_list(&row[3]),
                created_at: value_as_timestamp_str(&row[4]),
                name_embedding: value_as_float_array(&row[5]),
                summary: value_as_string(&row[6]),
                attributes: value_as_string(&row[7]),
                kind: value_as_kind(&row[8]),
                ingested_at: value_as_timestamp_str(&row[9]),
                aliases: value_as_str_list(&row[10]),
                episode_uuids: vec![],
                source_descriptions: vec![],
                ..Default::default()
            }))
        } else {
            Ok(None)
        }
    }

    /// Stored `labels` of one entity, or `None` when it does not exist (#816 endpoint check).
    /// A thin read — unlike [`Self::get_entity_by_uuid`] it skips the embedding columns.
    pub fn get_entity_labels(&self, uuid: &str) -> Result<Option<Vec<String>>, Error> {
        let rows = self.query_params(
            "MATCH (e:Entity {uuid: $uuid}) RETURN e.labels",
            serde_json::json!({ "uuid": uuid }),
        )?;
        Ok(rows
            .into_iter()
            .next()
            .map(|row| value_as_str_list(&row[0])))
    }

    /// Fetches full EntityRows for a slice of UUIDs (for search result expansion).
    pub fn get_entities_by_uuids(&self, uuids: &[String]) -> Result<Vec<EntityRow>, Error> {
        if uuids.is_empty() {
            return Ok(vec![]);
        }
        let result = self.query_params(
            "MATCH (e:Entity) WHERE e.uuid IN $uuids \
             RETURN e.uuid, e.name, e.group_id, e.labels, e.created_at, \
             e.summary, e.attributes, e.kind, e.ingested_at, e.aliases",
            serde_json::json!({ "uuids": uuids }),
        )?;
        let mut rows = Vec::new();
        for row in result {
            rows.push(EntityRow {
                uuid: value_as_string(&row[0]),
                name: value_as_string(&row[1]),
                group_id: value_as_string(&row[2]),
                labels: value_as_str_list(&row[3]),
                created_at: value_as_timestamp_str(&row[4]),
                summary: value_as_string(&row[5]),
                attributes: value_as_string(&row[6]),
                kind: value_as_kind(&row[7]),
                ingested_at: value_as_timestamp_str(&row[8]),
                aliases: value_as_str_list(&row[9]),
                ..Default::default()
            });
        }
        Ok(rows)
    }

    /// Returns ALL entities with the given `name` in `group_id`, ordered by
    /// `created_at ASC, uuid ASC`. Unlike `get_entity_by_name`, this method has no `LIMIT 1`
    /// and returns every matching node — used by `merge_entities` for canonical selection
    /// and alias expansion.
    ///
    /// `kind` (issue #615): `Some(k)` restricts to kind `k`; `None` returns every kind — callers
    /// that must not cross kinds (merge, D5) inspect each row's `kind`.
    pub fn get_entities_by_name_all(
        &self,
        name: &str,
        group_id: &str,
        kind: Option<&str>,
    ) -> Result<Vec<EntityRow>, Error> {
        let rows = self.query_params(
            "MATCH (e:Entity) WHERE e.name = $name AND e.group_id = $gid \
             RETURN e.uuid, e.name, e.group_id, e.labels, e.created_at, \
             e.summary, e.attributes, e.kind, e.ingested_at, e.aliases \
             ORDER BY e.created_at ASC, e.uuid ASC",
            serde_json::json!({ "name": name, "gid": group_id }),
        )?;
        let mut result = Vec::new();
        for row in rows {
            let row_kind = value_as_kind(&row[7]);
            if kind.is_some_and(|k| row_kind != k) {
                continue;
            }
            result.push(EntityRow {
                uuid: value_as_string(&row[0]),
                name: value_as_string(&row[1]),
                group_id: value_as_string(&row[2]),
                labels: value_as_str_list(&row[3]),
                created_at: value_as_timestamp_str(&row[4]),
                summary: value_as_string(&row[5]),
                attributes: value_as_string(&row[6]),
                kind: row_kind,
                ingested_at: value_as_timestamp_str(&row[8]),
                aliases: value_as_str_list(&row[9]),
                ..Default::default()
            });
        }
        Ok(result)
    }

    /// Sets `created_at` on the Entity with `uuid` to `created_at`.
    /// Must use `timestamp($new_created_at)` in Cypher because lbug requires the `timestamp()`
    /// function when assigning a string value to a TIMESTAMP column in a SET clause (bare
    /// `SET col = $x` with a string binds fail; see ADR-0024).
    /// The param is named `new_created_at` (not `created_at`) to bypass TIMESTAMP_PARAM_NAMES
    /// auto-coercion: the input is always a space-format string ("YYYY-MM-DD HH:MM:SS") from
    /// the DB, and we want `timestamp()` to receive it as a string — the natural, unambiguous
    /// path. (`timestamp(Value::Timestamp)` is also accepted by lbug and is idempotent, as
    /// confirmed by dump-replay tests, but the rename keeps the intent explicit.)
    pub fn update_entity_created_at(&self, uuid: &str, created_at: &str) -> Result<(), Error> {
        self.exec_params(
            "MATCH (e:Entity {uuid: $uuid}) SET e.created_at = timestamp($new_created_at)",
            serde_json::json!({ "uuid": uuid, "new_created_at": created_at }),
        )
    }

    /// Batch-fetches episode info for a set of entity UUIDs via the MENTIONS relationship.
    ///
    /// Returns a map from entity UUID → (episode_uuids, source_descriptions), positionally
    /// aligned. Short-circuits to an empty map when `entity_uuids` is empty.
    /// Optional `group_ids` filter restricts which episodes are returned.
    pub fn get_episode_info_for_entities(
        &self,
        entity_uuids: &[&str],
        group_ids: Option<&[&str]>,
    ) -> Result<EpisodeInfoMap, Error> {
        if entity_uuids.is_empty() {
            return Ok(HashMap::new());
        }
        let gid_clause = match group_ids {
            Some(gids) if !gids.is_empty() => " AND ep.group_id IN $gids",
            _ => "",
        };
        let sql = format!(
            "MATCH (ep:Episodic)-[:MENTIONS]->(n:Entity) \
             WHERE n.uuid IN $uuids{gid_clause} \
             RETURN DISTINCT n.uuid, ep.uuid, ep.source_description"
        );
        let mut params = serde_json::json!({ "uuids": entity_uuids });
        if let Some(gids) = group_ids {
            if !gids.is_empty() {
                params["gids"] = serde_json::json!(gids);
            }
        }
        let result = self.query_params(&sql, params)?;
        let mut map: EpisodeInfoMap = HashMap::new();
        for row in result {
            let entity_uuid = value_as_string(&row[0]);
            let ep_uuid = value_as_string(&row[1]);
            let src_desc = value_as_string(&row[2]);
            let entry = map.entry(entity_uuid).or_default();
            entry.0.push(ep_uuid);
            entry.1.push(src_desc);
        }
        Ok(map)
    }

    /// Capped, newest-first mention lists for a set of entities (issue #1033, ADR-1033).
    ///
    /// Returns, per entity with at least one mention, a [`MentionPage`]: the newest `limit`
    /// mentions (`created_at DESC, uuid DESC`, index-aligned uuids and descriptions) plus the
    /// `total` number of distinct mentioning episodes. The cap is applied in the query:
    ///   1. one batched `count(DISTINCT ep.uuid)` aggregate for all entities;
    ///   2. entities with `total <= limit` share one batched row query (bounded by
    ///      `limit × entities` rows);
    ///   3. each entity with `total > limit` (a hub) gets its own `ORDER BY … LIMIT` query, so
    ///      a 10k-mention list is never materialised in Rust.
    ///
    /// `limit == 0` runs only the count. Entities with no mentions are absent from the map.
    pub fn entity_mentions_capped(
        &self,
        entity_uuids: &[&str],
        group_ids: Option<&[&str]>,
        limit: usize,
    ) -> Result<HashMap<String, MentionPage>, Error> {
        let mut out: HashMap<String, MentionPage> = HashMap::new();
        if entity_uuids.is_empty() {
            return Ok(out);
        }
        let gid_clause = match group_ids {
            Some(gids) if !gids.is_empty() => " AND ep.group_id IN $gids",
            _ => "",
        };
        let with_gids = |mut params: serde_json::Value| {
            if let Some(gids) = group_ids.filter(|g| !g.is_empty()) {
                params["gids"] = serde_json::json!(gids);
            }
            params
        };
        let counts = self.query_params(
            &format!(
                "MATCH (ep:Episodic)-[:MENTIONS]->(n:Entity) \
                 WHERE n.uuid IN $uuids{gid_clause} \
                 RETURN n.uuid, count(DISTINCT ep.uuid)"
            ),
            with_gids(serde_json::json!({ "uuids": entity_uuids })),
        )?;
        let mut small: Vec<&str> = Vec::new();
        let mut hubs: Vec<&str> = Vec::new();
        for row in counts {
            let uuid = value_as_string(&row[0]);
            let total = value_as_optional_i64(&row[1]).unwrap_or(0).max(0) as usize;
            if total == 0 {
                continue;
            }
            if let Some(u) = entity_uuids.iter().find(|u| **u == uuid) {
                if total <= limit {
                    small.push(u);
                } else if limit > 0 {
                    hubs.push(u);
                }
            }
            out.insert(
                uuid,
                MentionPage {
                    episode_uuids: Vec::new(),
                    source_descriptions: Vec::new(),
                    total,
                },
            );
        }
        // (created_at micros, episode uuid, source description) per entity.
        type Row = (i64, String, String);
        let sort_and_fill =
            |uuid: &str, mut rows: Vec<Row>, out: &mut HashMap<String, MentionPage>| {
                rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
                rows.dedup_by(|a, b| a.1 == b.1);
                if let Some(page) = out.get_mut(uuid) {
                    for (_, ep, desc) in rows.into_iter().take(limit) {
                        page.episode_uuids.push(ep);
                        page.source_descriptions.push(desc);
                    }
                }
            };
        if !small.is_empty() {
            let rows = self.query_params(
                &format!(
                    "MATCH (ep:Episodic)-[:MENTIONS]->(n:Entity) \
                     WHERE n.uuid IN $uuids{gid_clause} \
                     RETURN DISTINCT n.uuid, ep.uuid, ep.source_description, ep.created_at"
                ),
                with_gids(serde_json::json!({ "uuids": small })),
            )?;
            let mut by_entity: HashMap<String, Vec<Row>> = HashMap::new();
            for r in rows {
                by_entity.entry(value_as_string(&r[0])).or_default().push((
                    value_as_timestamp_micros(&r[3]),
                    value_as_string(&r[1]),
                    value_as_string(&r[2]),
                ));
            }
            for (uuid, rows) in by_entity {
                sort_and_fill(&uuid, rows, &mut out);
            }
        }
        for hub in hubs {
            let rows = self.query_params(
                &format!(
                    "MATCH (ep:Episodic)-[:MENTIONS]->(n:Entity) \
                     WHERE n.uuid = $uuid{gid_clause} \
                     RETURN DISTINCT ep.uuid, ep.source_description, ep.created_at \
                     ORDER BY ep.created_at DESC, ep.uuid DESC LIMIT $limit"
                ),
                with_gids(serde_json::json!({
                    "uuid": hub,
                    "limit": limit.min(i64::MAX as usize) as i64
                })),
            )?;
            let rows: Vec<Row> = rows
                .into_iter()
                .map(|r| {
                    (
                        value_as_timestamp_micros(&r[2]),
                        value_as_string(&r[0]),
                        value_as_string(&r[1]),
                    )
                })
                .collect();
            sort_and_fill(hub, rows, &mut out);
        }
        Ok(out)
    }

    /// Fetches full RelatesToEdge rows for a slice of UUIDs from RelatesToNode_.
    pub fn get_relates_to_by_uuids(&self, uuids: &[String]) -> Result<Vec<RelatesToEdge>, Error> {
        if uuids.is_empty() {
            return Ok(vec![]);
        }
        // Resolve src/dst via the two-hop links (Entity→RelatesToNode_→Entity).
        let result = self.query_params(
            "MATCH (rn:RelatesToNode_) WHERE rn.uuid IN $uuids \
             OPTIONAL MATCH (src:Entity)-[:RELATES_TO]->(rn) \
             OPTIONAL MATCH (rn)-[:RELATES_TO]->(dst:Entity) \
             RETURN rn.uuid, rn.name, coalesce(src.uuid, ''), coalesce(dst.uuid, ''), \
             rn.group_id, rn.fact, rn.valid_at, rn.invalid_at, rn.attributes, rn.relation_type, rn.ingested_at, rn.created_at",
            serde_json::json!({ "uuids": uuids }),
        )?;
        let mut rows = Vec::new();
        for row in result {
            rows.push(RelatesToEdge {
                uuid: value_as_string(&row[0]),
                name: value_as_string(&row[1]),
                source_node_uuid: value_as_string(&row[2]),
                target_node_uuid: value_as_string(&row[3]),
                group_id: value_as_string(&row[4]),
                fact: value_as_string(&row[5]),
                valid_at: value_as_optional_timestamp_str(&row[6]),
                invalid_at: value_as_optional_timestamp_str(&row[7]),
                attributes: value_as_string(&row[8]),
                relation_type: value_as_optional_string(&row[9]),
                ingested_at: value_as_timestamp_str(&row[10]),
                created_at: value_as_timestamp_str(&row[11]),
                ..Default::default()
            });
        }
        Ok(rows)
    }

    /// Returns the count of nodes with the given label.
    ///
    /// Returns `Err` if `label` contains characters that are not alphanumeric or `_`
    /// (labels cannot be parameterized in Cypher, so we validate before interpolation).
    pub fn count_nodes(&self, label: &str) -> Result<u64, Error> {
        if !label.chars().all(|c| c.is_alphanumeric() || c == '_') {
            return Err(Error::QueryFailed(format!(
                "invalid label identifier: {label}"
            )));
        }
        let sql = format!("MATCH (n:{label}) RETURN count(*)");
        let result = self.inner.query(&sql)?;
        for row in collect_rows(result)? {
            match &row[0] {
                lbug::Value::Int64(n) => return Ok(*n as u64),
                lbug::Value::UInt64(n) => return Ok(*n),
                lbug::Value::Int32(n) => return Ok(*n as u64),
                _ => {}
            }
        }
        Ok(0)
    }

    /// Returns the count of RELATES_TO relationship edges.
    ///
    /// Uses the RelatesToNode_ shadow node count (1:1 with RELATES_TO rels, always maintained
    /// by insert_relates_to_edge) to avoid relying on an unverified rel-table Cypher pattern.
    pub fn count_relates_to_edges(&self) -> Result<u64, Error> {
        self.count_nodes("RelatesToNode_")
    }

    /// Counts cross-group pointers by `binding_state` across every non-invalidated
    /// `RelatesToNode_` row (FR-012), so a refresh in progress is observable via
    /// `knowledge_status`. Excludes invalidated rows (`rn.invalid_at IS NOT NULL`) — matching
    /// `list_cross_group_pointer_candidates`'s candidate set — since an edge invalidated by
    /// `rebind_pointers`'s self-loop/duplicate handling is no longer a live assertion and
    /// counting it would inflate the reported state and mislead refresh observability. A
    /// `CONTAINS` pre-filter narrows the scan to nodes carrying the `cross_group_pointers` key at
    /// all, followed by a real JSON parse for per-pointer (not per-node) accuracy. This is a
    /// full-table scan, acceptable because it's admin/status-triggered, not on the hot
    /// read/write path — cross-group edges are expected to stay a small minority of total edges.
    pub fn count_cross_group_pointers(&self) -> Result<crate::pointer::PointerStateCounts, Error> {
        let rows = self.query_params(
            "MATCH (rn:RelatesToNode_) \
             WHERE rn.attributes CONTAINS '\"cross_group_pointers\"' AND rn.invalid_at IS NULL \
             RETURN rn.attributes",
            serde_json::json!({}),
        )?;
        let mut counts = crate::pointer::PointerStateCounts::default();
        for row in rows {
            let attrs = value_as_string(&row[0]);
            for (_, ptr) in crate::pointer::read_pointers(&attrs).iter() {
                counts.record(ptr.binding_state);
            }
        }
        Ok(counts)
    }

    pub fn count_mentions_edges(&self) -> Result<u64, Error> {
        let result = self
            .inner
            .query("MATCH ()-[r:MENTIONS]->() RETURN count(*)")?;
        for row in collect_rows(result)? {
            match &row[0] {
                lbug::Value::Int64(n) => return Ok(*n as u64),
                lbug::Value::UInt64(n) => return Ok(*n),
                lbug::Value::Int32(n) => return Ok(*n as u64),
                _ => {}
            }
        }
        Ok(0)
    }

    /// Returns the `created_at` of the most-recently created Episodic node, or `None` if there
    /// are no episodes yet.
    pub fn get_latest_episode_time(&self) -> Result<Option<String>, Error> {
        let result = self.inner.query(
            "MATCH (ep:Episodic) RETURN ep.created_at ORDER BY ep.created_at DESC LIMIT 1",
        )?;
        Ok(collect_rows(result)?
            .into_iter()
            .next()
            .and_then(|row| value_as_optional_timestamp_str(&row[0])))
    }

    /// Returns the uuid of the most-recently created Episodic node belonging to `group_id`, or
    /// `None` if that group has no episodes yet. Used by episode-cursor derivation during WAL
    /// recovery, scoped per group (issue #378 FR-010) so a backfill for one group can never pick
    /// up another group's most recent episode.
    pub fn get_latest_episode_uuid(&self, group_id: &str) -> Result<Option<String>, Error> {
        let rows = self.query_params(
            "MATCH (ep:Episodic {group_id: $group_id}) RETURN ep.uuid \
             ORDER BY ep.created_at DESC LIMIT 1",
            serde_json::json!({ "group_id": group_id }),
        )?;
        Ok(rows
            .into_iter()
            .next()
            .and_then(|row| value_as_optional_string(&row[0])))
    }

    /// Returns the persisted `(applied_seq, generation, embedding_model, embedding_dim)` position
    /// for `group_id`, or the default (all `None`) if no position has ever been recorded for that
    /// group. A `seq`/generation/embedding identity from one group's stream must never be
    /// compared against another group's row (FR-008 of #378) — this always reads exactly one
    /// group's `WalPosition` row, selected by its primary key.
    pub fn get_wal_position(&self, group_id: &str) -> Result<WalPositionRecord, Error> {
        const Q: &str =
            "MATCH (w:WalPosition {id: $group_id}) RETURN w.applied_seq, w.generation, \
             w.embedding_model, w.embedding_dim, w.embedding_doc_prefix";
        let params = serde_json::json!({ "group_id": group_id });
        let rows = match self.query_params(Q, params.clone()) {
            Ok(rows) => rows,
            // A database opened without `init_schema` (a legacy file reached by a path that
            // bypasses the open-time migration) lacks the #790 column: add it and retry once.
            Err(e) if e.to_string().contains("embedding_doc_prefix") => {
                self.ensure_wal_position_doc_prefix_column();
                self.query_params(Q, params)?
            }
            Err(e) => return Err(e),
        };
        Ok(rows
            .into_iter()
            .next()
            .map(|row| WalPositionRecord {
                applied_seq: value_as_optional_u64(&row[0]),
                generation: value_as_optional_string(&row[1]),
                embedding_model: value_as_optional_string(&row[2]),
                embedding_dim: value_as_optional_u64(&row[3]).map(|d| d as i64),
                embedding_doc_prefix: value_as_optional_string(&row[4]),
            })
            .unwrap_or_default())
    }

    /// Persists `seq`, `generation`, and `embedding_identity` as `group_id`'s WAL position (issue
    /// #353, made per-group by issue #378, generation-scoped by issue #387, embedding-identity-
    /// scoped by issue #440 FR-007). Uses `Connection::execute` via a prepared statement directly
    /// rather than `raw_query`/`exec_params`, so this write is never itself recorded into
    /// `executed_mutations` and re-logged to the WAL — that would make the position immediately
    /// stale by the write that just recorded it (a self-referential regress). Same non-recording
    /// bypass as `exec_transaction_control`/`count_nodes`. `group_id` is bound as a parameter, not
    /// interpolated, since it is caller-controlled (IPC-supplied).
    ///
    /// `generation: None` is a legitimate value (a legacy pre-#387 stream that has never had a
    /// generation recorded, per FR-009's Story 5) — it is written as an explicit SQL `NULL`, not
    /// skipped, so a later `set_wal_position` call for the same group correctly clears out any
    /// stale generation from a previous write rather than leaving it silently orphaned.
    /// `embedding_identity: None` is the same kind of legitimate, explicit-clear value — a caller
    /// that didn't run recompute (recompute disabled, or a legacy pre-#440 call site) records no
    /// embedding identity for this write, same "unknown" semantics as `generation: None`.
    pub fn set_wal_position(
        &self,
        group_id: &str,
        seq: u64,
        generation: Option<&str>,
        embedding_identity: Option<&crate::embedding_cache::EmbeddingIdentity>,
    ) -> Result<(), Error> {
        const SET_Q: &str = "MERGE (w:WalPosition {id: $group_id}) SET w.applied_seq = $seq, \
             w.generation = $generation, w.embedding_model = $embedding_model, \
             w.embedding_dim = $embedding_dim, w.embedding_doc_prefix = $embedding_doc_prefix";
        let mut prepared = match self.inner.prepare(SET_Q) {
            Ok(p) => p,
            // See `get_wal_position`: self-heal a pre-#790 schema, then retry once.
            Err(e) if e.to_string().contains("embedding_doc_prefix") => {
                self.ensure_wal_position_doc_prefix_column();
                self.inner.prepare(SET_Q)?
            }
            Err(e) => return Err(e.into()),
        };
        let (embedding_model, embedding_dim, embedding_doc_prefix) = match embedding_identity {
            Some(id) => (
                Value::String(id.model.clone()),
                Value::Int64(id.dim),
                Value::String(id.doc_prefix.clone()),
            ),
            None => (
                Value::Null(LogicalType::Any),
                Value::Null(LogicalType::Any),
                Value::Null(LogicalType::Any),
            ),
        };
        let bound: Vec<(&str, Value)> = vec![
            ("group_id", Value::String(group_id.to_string())),
            ("seq", Value::Int64(seq as i64)),
            (
                "generation",
                match generation {
                    Some(g) => Value::String(g.to_string()),
                    None => Value::Null(LogicalType::Any),
                },
            ),
            ("embedding_model", embedding_model),
            ("embedding_dim", embedding_dim),
            ("embedding_doc_prefix", embedding_doc_prefix),
        ];
        self.inner.execute(&mut prepared, bound)?;
        Ok(())
    }

    /// Adds `WalPosition.embedding_doc_prefix` if a legacy schema lacks it (issue #790). Goes
    /// through `inner.query` directly so the DDL is never recorded into `executed_mutations` and
    /// re-logged to the WAL. Best-effort: a failure surfaces on the retried statement.
    fn ensure_wal_position_doc_prefix_column(&self) {
        if self
            .inner
            .query("MATCH (n:WalPosition) WHERE n.id = '_probe_' RETURN n.embedding_doc_prefix LIMIT 0")
            .is_err()
        {
            let _ = self
                .inner
                .query("ALTER TABLE WalPosition ADD embedding_doc_prefix STRING");
        }
    }

    /// The live-write variant of [`Self::set_wal_position`] (issue #790, SC-004): stamps
    /// `running` like every other write, **except** that a *recorded, different* document prefix
    /// is preserved rather than overwritten.
    ///
    /// Why: after `none` → `nomic-v1.5` the workspace holds vectors computed under the old
    /// prefix. If the first live write re-stamped the new prefix, `embedding_model_status` would
    /// flip to `match` and old- and new-prefix vectors would be served as one consistent index
    /// with nothing surfacing it. Only a rebuild/replay (which recomputes every vector and calls
    /// [`Self::set_wal_position`] directly) is allowed to claim the new prefix. Model name and
    /// dimension keep their existing best-effort restamp behaviour.
    ///
    /// A row with no recorded model/dim and nothing applied (a fresh group, or one reset to
    /// `applied_seq = 0`) is stamped normally: there are no stored vectors to protect. A NULL
    /// recorded prefix on a row that does have a model/dim is a pre-#790 row and is read as the
    /// empty prefix.
    ///
    /// An *unknown* row that already has applied content (`applied_seq > 0` but no recorded
    /// model/dim — pre-#440, or its identity was cleared by a replay whose recompute failed)
    /// holds vectors of unknown provenance. Before #790 no document prefix existed, so they can
    /// only have been produced unprefixed: when the running document prefix is non-empty it is
    /// therefore *not* claimed, and the row records the empty prefix instead, so the status stays
    /// `mismatch` until a rebuild recomputes the vectors. With an empty running prefix nothing
    /// changes (NULL and `""` compare equal).
    pub fn set_wal_position_live(
        &self,
        group_id: &str,
        seq: u64,
        generation: Option<&str>,
        running: &crate::embedding_cache::EmbeddingIdentity,
    ) -> Result<(), Error> {
        let recorded = self.get_wal_position(group_id)?;
        let to_write = if recorded.embedding_model.is_some() && recorded.embedding_dim.is_some() {
            let recorded_prefix = recorded.embedding_doc_prefix.as_deref().unwrap_or("");
            crate::embedding_cache::EmbeddingIdentity {
                model: running.model.clone(),
                dim: running.dim,
                doc_prefix: if recorded_prefix == running.doc_prefix {
                    running.doc_prefix.clone()
                } else {
                    recorded_prefix.to_string()
                },
            }
        } else if matches!(recorded.applied_seq, Some(n) if n > 0) {
            crate::embedding_cache::EmbeddingIdentity {
                doc_prefix: String::new(),
                ..running.clone()
            }
        } else {
            running.clone()
        };
        self.set_wal_position(group_id, seq, generation, Some(&to_write))
    }

    /// One-time migration (issue #378 FR-001/FR-009): carries a pre-378 database's
    /// `WalPosition {id: 'singleton'}` row forward to `group_id`'s own row. Before this issue,
    /// `get_applied_seq`/`set_applied_seq` hardcoded `'singleton'` as the row's primary key;
    /// they now key on `group_id` instead, so an upgraded binary's `get_applied_seq(group_id)`
    /// would otherwise find no row at all for a deployment that had a durably-recorded position
    /// under the old key — silently degrading a known position to `None` ("unknown") and forcing
    /// a WAL re-scan (`backfill_applied_seq_if_absent`) to reconstruct it, contradicting FR-009's
    /// "behaves exactly as it does in 0.12.2" / "no operator action required" guarantee. Must run
    /// before `backfill_applied_seq_if_absent` is given the chance to decide a backfill is
    /// needed, or the legacy value is never consulted.
    ///
    /// No-op if no legacy row exists (fresh install, or a second boot after the first migration
    /// already ran — idempotent). Never overwrites an already-present `group_id` row: if one
    /// exists, the singleton row is stale leftover from before `group_id`'s own value was
    /// established and is simply removed, not blended with it — `group_id`'s existing row is by
    /// construction more recent than a not-yet-migrated legacy row could be.
    ///
    /// The legacy singleton row predates generation entirely (issue #387), so the carried-forward
    /// value has no generation to bring with it — it lands with `generation: None`, the same
    /// "unknown" state FR-009 already defines for any pre-#387 recorded position.
    pub fn migrate_legacy_singleton_wal_position(&self, group_id: &str) -> Result<(), Error> {
        let legacy = self
            .inner
            .query("MATCH (w:WalPosition {id: 'singleton'}) RETURN w.applied_seq")?;
        let Some(seq) = collect_rows(legacy)?
            .into_iter()
            .next()
            .and_then(|row| value_as_optional_u64(&row[0]))
        else {
            return Ok(());
        };
        if self.get_wal_position(group_id)?.applied_seq.is_none() {
            self.set_wal_position(group_id, seq, None, None)?;
        }
        let _ = self
            .inner
            .query("MATCH (w:WalPosition {id: 'singleton'}) DETACH DELETE w")?;
        Ok(())
    }

    /// Returns the earliest episode creation time as an ISO 8601 string, or None if empty.
    pub fn get_earliest_episode_time(&self) -> Result<Option<String>, Error> {
        let result = self
            .inner
            .query("MATCH (ep:Episodic) RETURN ep.created_at ORDER BY ep.created_at ASC LIMIT 1")
            .map_err(|e| Error::QueryFailed(format!("get_earliest_episode_time failed: {e}")))?;
        if let Some(row) = collect_rows(result)?.into_iter().next() {
            match &row[0] {
                lbug::Value::Null(_) => return Ok(None),
                lbug::Value::Timestamp(dt) => {
                    return Ok(Some(format_datetime_iso8601(*dt)));
                }
                _ => {}
            }
        }
        Ok(None)
    }

    /// Cheap health probe — runs `RETURN 1` to verify the DB is queryable.
    pub fn probe(&self) -> Result<(), Error> {
        self.inner
            .query("RETURN 1")
            .map_err(|e| Error::QueryFailed(format!("health probe failed: {e}")))?;
        Ok(())
    }

    // ── Corrections support ───────────────────────────────────────────────────

    /// Returns edges for an entity including fact_embedding from the RelatesToNode_ shadow node.
    /// Used by same_as corrections to copy edges from alias to canonical with intact embeddings.
    pub fn get_full_edges_for_entity(
        &self,
        entity_uuid: &str,
    ) -> Result<Vec<RelatesToEdge>, Error> {
        // Outgoing edges (entity is source)
        let mut edges = self.collect_full_relates_to_edges(
            "MATCH (src:Entity {uuid: $uuid})-[:RELATES_TO]->(rn:RelatesToNode_)-[:RELATES_TO]->(dst:Entity) \
             RETURN rn.uuid, rn.name, src.uuid, dst.uuid, rn.group_id, rn.fact, \
             rn.valid_at, rn.invalid_at, rn.attributes, rn.fact_embedding, rn.created_at, rn.relation_type, rn.ingested_at, \
             rn.episodes, rn.warrant, rn.valid_at_source",
            serde_json::json!({ "uuid": entity_uuid }),
        )?;
        // Incoming edges (entity is target). A self-loop (#823's literal-object edge) already
        // matched as outgoing, so it is excluded here: each edge is returned exactly once.
        edges.extend(self.collect_full_relates_to_edges(
            "MATCH (src:Entity)-[:RELATES_TO]->(rn:RelatesToNode_)-[:RELATES_TO]->(dst:Entity {uuid: $uuid}) \
             WHERE src.uuid <> $uuid \
             RETURN rn.uuid, rn.name, src.uuid, dst.uuid, rn.group_id, rn.fact, \
             rn.valid_at, rn.invalid_at, rn.attributes, rn.fact_embedding, rn.created_at, rn.relation_type, rn.ingested_at, \
             rn.episodes, rn.warrant, rn.valid_at_source",
            serde_json::json!({ "uuid": entity_uuid }),
        )?);
        Ok(edges)
    }

    fn collect_full_relates_to_edges(
        &self,
        cypher: &str,
        params: serde_json::Value,
    ) -> Result<Vec<RelatesToEdge>, Error> {
        let result = self.query_params(cypher, params)?;
        let mut rows = Vec::new();
        for row in result {
            rows.push(RelatesToEdge {
                uuid: value_as_string(&row[0]),
                name: value_as_string(&row[1]),
                source_node_uuid: value_as_string(&row[2]),
                target_node_uuid: value_as_string(&row[3]),
                group_id: value_as_string(&row[4]),
                fact: value_as_string(&row[5]),
                valid_at: value_as_optional_timestamp_str(&row[6]),
                invalid_at: value_as_optional_timestamp_str(&row[7]),
                attributes: value_as_string(&row[8]),
                fact_embedding: value_as_float_array(&row[9]),
                created_at: value_as_timestamp_str(&row[10]),
                relation_type: value_as_optional_string(&row[11]),
                ingested_at: value_as_timestamp_str(&row[12]),
                episode_uuids: vec![],
                source_descriptions: vec![],
                // Belief-time provenance (issue #705): carried so corrections copies keep an
                // extracted edge's producing episode instead of turning it into a legacy row.
                episodes: value_as_str_list(&row[13]),
                warrant: value_as_optional_string(&row[14]),
                valid_at_source: value_as_optional_string(&row[15]),
            });
        }
        Ok(rows)
    }

    /// Checks whether a directed RELATES_TO edge with the given `name` already exists from
    /// `source_uuid` to `target_uuid`, scoped to `group_id`. The name filter prevents
    /// over-deduplication when the canonical entity has semantically different relationships
    /// to the same target. The `group_id` filter prevents a different group's edge from being
    /// mistaken for a duplicate of the caller's own (see issue #368).
    pub fn has_directed_edge(
        &self,
        source_uuid: &str,
        target_uuid: &str,
        name: &str,
        group_id: &str,
    ) -> Result<bool, Error> {
        Ok(self
            .find_active_relates_to_uuid(source_uuid, target_uuid, name, group_id)?
            .is_some())
    }

    /// Returns the `RelatesToNode_.uuid` of the active (non-invalidated) directed `RELATES_TO`
    /// edge with the given `name` from `source_uuid` to `target_uuid`, scoped to `group_id` —
    /// the same match `has_directed_edge` checks for existence, but returning the matched edge's
    /// UUID rather than a boolean, so a caller can update that edge in place (issue #379
    /// FR-016/FR-017's edge-upsert path). `has_directed_edge` is defined in terms of this
    /// function so there is exactly one implementation of the group-scoped match (ADR-0368).
    pub fn find_active_relates_to_uuid(
        &self,
        source_uuid: &str,
        target_uuid: &str,
        name: &str,
        group_id: &str,
    ) -> Result<Option<String>, Error> {
        let rows = self.query_params(
            "MATCH (src:Entity {uuid: $src})-[:RELATES_TO]->(rn:RelatesToNode_ {name: $name})-[:RELATES_TO]->(dst:Entity {uuid: $dst}) \
             WHERE rn.invalid_at IS NULL AND rn.group_id = $group_id \
             RETURN rn.uuid ORDER BY rn.created_at ASC, rn.uuid ASC LIMIT 1",
            serde_json::json!({ "src": source_uuid, "name": name, "dst": target_uuid, "group_id": group_id }),
        )?;
        Ok(rows.into_iter().next().map(|row| value_as_string(&row[0])))
    }

    /// Whether `entity_uuid` already has an active self-loop in `group_id` that duplicates the
    /// edge `like_edge_uuid`: same fact text and same relation type, excluding that edge itself.
    ///
    /// The dedup key for #823's literal-object self-loops (ADR-0823), used by entity merge and
    /// cross-group rebind in place of [`Self::has_directed_edge`]. `(src, dst, name)` is the
    /// wrong key for value facts: several distinct ones (a budget, a headcount) legitimately
    /// share `(A, A, relation)`, and ingest names an edge after its endpoints, so an alias's
    /// self-loop never matches the canonical's by name. Two copies of the same value fact are a
    /// duplicate. Two different facts are not.
    pub fn has_duplicate_self_loop(
        &self,
        entity_uuid: &str,
        group_id: &str,
        like_edge_uuid: &str,
    ) -> Result<bool, Error> {
        let rows = self.query_params(
            "MATCH (like:RelatesToNode_ {uuid: $like}) \
             MATCH (a:Entity {uuid: $ent})-[:RELATES_TO]->(rn:RelatesToNode_)-[:RELATES_TO]->(b:Entity {uuid: $ent}) \
             WHERE rn.invalid_at IS NULL AND rn.group_id = $group_id AND rn.uuid <> like.uuid \
               AND rn.fact = like.fact \
               AND coalesce(rn.relation_type, '') = coalesce(like.relation_type, '') \
             RETURN rn.uuid LIMIT 1",
            serde_json::json!({ "like": like_edge_uuid, "ent": entity_uuid, "group_id": group_id }),
        )?;
        Ok(!rows.is_empty())
    }

    /// Returns a full RelatesToEdge by UUID, joining via the RelatesToNode_ shadow node.
    pub fn get_edge_by_uuid(&self, uuid: &str) -> Result<Option<RelatesToEdge>, Error> {
        let mut rows = self.collect_relates_to_edges(
            "MATCH (src:Entity)-[:RELATES_TO]->(rn:RelatesToNode_)-[:RELATES_TO]->(dst:Entity) \
             WHERE rn.uuid = $uuid \
             RETURN rn.uuid, rn.name, src.uuid, dst.uuid, rn.group_id, rn.fact, \
             rn.valid_at, rn.invalid_at, rn.attributes, rn.relation_type, rn.ingested_at, rn.created_at",
            serde_json::json!({ "uuid": uuid }),
        )?;
        Ok(rows.pop())
    }

    /// Returns all RELATES_TO edges where the entity with `entity_uuid` is either source or target.
    /// Each edge is returned exactly once — a self-loop (#823) only via the outgoing match.
    pub fn get_edges_for_entity(&self, entity_uuid: &str) -> Result<Vec<RelatesToEdge>, Error> {
        let mut edges = self.collect_relates_to_edges(
            "MATCH (src:Entity {uuid: $uuid})-[:RELATES_TO]->(rn:RelatesToNode_)-[:RELATES_TO]->(dst:Entity) \
             RETURN rn.uuid, rn.name, src.uuid, dst.uuid, rn.group_id, rn.fact, \
             rn.valid_at, rn.invalid_at, rn.attributes, rn.relation_type, rn.ingested_at, rn.created_at",
            serde_json::json!({ "uuid": entity_uuid }),
        )?;
        edges.extend(self.collect_relates_to_edges(
            "MATCH (src:Entity)-[:RELATES_TO]->(rn:RelatesToNode_)-[:RELATES_TO]->(dst:Entity {uuid: $uuid}) \
             WHERE src.uuid <> $uuid \
             RETURN rn.uuid, rn.name, src.uuid, dst.uuid, rn.group_id, rn.fact, \
             rn.valid_at, rn.invalid_at, rn.attributes, rn.relation_type, rn.ingested_at, rn.created_at",
            serde_json::json!({ "uuid": entity_uuid }),
        )?);
        Ok(edges)
    }

    /// The kind of the Entity with `uuid` (issue #615), or `None` if no such entity exists. A NULL
    /// column reads as the default kind. A single point lookup, for label rewriters that must
    /// preserve `kind ∈ labels` (FR-001) without loading the whole row.
    pub fn get_entity_kind(&self, uuid: &str) -> Result<Option<String>, Error> {
        let rows = self.query_params(
            "MATCH (e:Entity {uuid: $uuid}) RETURN e.kind",
            serde_json::json!({ "uuid": uuid }),
        )?;
        Ok(rows.into_iter().next().map(|r| value_as_kind(&r[0])))
    }

    /// Updates the labels array on the Entity with the given UUID.
    pub fn update_entity_labels(&self, uuid: &str, labels: &[String]) -> Result<(), Error> {
        self.exec_params(
            "MATCH (e:Entity {uuid: $uuid}) SET e.labels = $labels",
            serde_json::json!({ "uuid": uuid, "labels": labels }),
        )
    }

    /// Updates the `attributes` JSON column on the Entity with the given UUID (mirrors
    /// `update_relates_to_attributes` for the edge side). Used by `corrections::merge_entities`
    /// to record a `merged_into` forwarding reference on a tombstoned alias (issue #371).
    pub fn update_entity_attributes(&self, uuid: &str, attributes: &str) -> Result<(), Error> {
        self.exec_params(
            "MATCH (e:Entity {uuid: $uuid}) SET e.attributes = $attributes",
            serde_json::json!({ "uuid": uuid, "attributes": attributes }),
        )
    }

    /// Updates an existing Entity's mutable fields — `name`, `labels` (through
    /// `enforce_entity_first`, since this path doesn't go through `insert_entity`'s own
    /// invariant enforcement), `summary`, and `attributes` — plus `lookup_key`, recomputed for
    /// the (possibly changed) `new_name` (issue #221 FR-001) — in a single `SET` statement.
    /// Used by `knowledge_assert_entity`'s update-in-place path (issue #379
    /// FR-011): no existing narrow setter (`update_entity_labels`/`update_entity_attributes`)
    /// covers `name`/`summary` in one shot.
    ///
    /// Deliberately does **not** touch `name_embedding`, even though FR-012 asks for a fresh
    /// name embedding on every assert call. lbug's HNSW vector index (built over `Entity.
    /// name_embedding` by `create_vector_indexes`) rejects a plain `SET` on an indexed column
    /// outright: `Cannot set property name_embedding in table Entity because it is used in one
    /// or more indexes. Try delete and then insert.` This is the same reason
    /// `episode.rs`'s dedup `DedupDecision::Merge` path (which, since #651, `SET`s `summary` and
    /// `summary_embedding` together) never rewrites `name_embedding` on a re-matched entity
    /// either — it is this codebase's existing precedent, not a new decision invented for this
    /// feature. Since only the create path
    /// (`insert_entity`, before any index exists over the row) ever persists an embedding, the
    /// caller no longer computes one at all before calling this update path (issue #444) — the
    /// embedder-unavailable `embedding_warning` fallback is therefore unreachable here; an
    /// update always leaves the entity's previously-stored embedding untouched.
    pub fn update_entity_core(
        &self,
        existing: &EntityRow,
        new_name: &str,
        labels: &[String],
        summary: &str,
        attributes: &str,
    ) -> Result<(), Error> {
        // Kind is immutable (issue #615): the row's own kind is preserved in `labels` whatever
        // the caller passed, and `group_id`/`kind` are re-SET to their current values purely so
        // this record carries every input `lookup_key` derives from — replay recomputes the key
        // from the record (D3) rather than trusting a stored copy.
        let kind = normalize_row_kind(&existing.kind);
        let labels = labels_with_kind(labels, &kind);
        let lookup_key = compute_lookup_key(&existing.group_id, &kind, new_name);
        self.exec_params(
            "MATCH (e:Entity {uuid: $uuid}) SET e.name = $name, e.labels = $labels, \
             e.summary = $summary, e.attributes = $attributes, e.group_id = $group_id, \
             e.kind = $kind, e.lookup_key = $lookup_key",
            serde_json::json!({
                "uuid": existing.uuid,
                "name": new_name,
                "group_id": existing.group_id,
                "kind": kind,
                "labels": labels,
                "summary": summary,
                "attributes": attributes,
                "lookup_key": lookup_key,
            }),
        )
    }

    /// Marks the edge identified by `edge_uuid` as invalid by setting `invalid_at`
    /// on the RelatesToNode_ shadow node. Also attempts to set `invalid_at` on the
    /// RELATES_TO relationship property (lbug may not support SET on rels;
    /// if it fails the error is logged but not propagated).
    pub fn invalidate_edge(&self, edge_uuid: &str, invalid_at: &str) -> Result<(), Error> {
        // The `invalid_at` param name is timestamp-gated (see TIMESTAMP_PARAM_NAMES), so an
        // RFC-3339 value binds as a typed Timestamp — required for a `SET col = $x` assignment
        // into a TIMESTAMP column (lbug does not implicitly cast STRING→TIMESTAMP there).
        self.exec_params(
            "MATCH (rn:RelatesToNode_ {uuid: $uuid}) SET rn.invalid_at = $invalid_at",
            serde_json::json!({ "uuid": edge_uuid, "invalid_at": invalid_at }),
        )?;
        // Attempt SET on the RELATES_TO rel — non-fatal if unsupported.
        if let Err(e) = self.exec_params(
            "MATCH (src:Entity)-[r:RELATES_TO {uuid: $uuid}]->(dst:Entity) SET r.invalid_at = $invalid_at",
            serde_json::json!({ "uuid": edge_uuid, "invalid_at": invalid_at }),
        ) {
            eprintln!(
                "liminis-context-graph: SET invalid_at on RELATES_TO rel unsupported or failed (non-fatal): {e}"
            );
        }
        Ok(())
    }

    /// Returns a paged list of Entity nodes whose only label is the generic "Entity"
    /// (i.e., not yet classified into a specific type). Batch size 50 is `REPROCESS_BATCH_SIZE`.
    ///
    /// Uses `SKIP`/`LIMIT` for paging. `offset` is the number of rows to skip.
    pub fn list_generic_entities_page(
        &self,
        group_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<EntityRow>, Error> {
        let result = self.query_params(
            "MATCH (e:Entity) WHERE e.group_id = $gid AND size(e.labels) = 1 AND 'Entity' IN e.labels \
             RETURN e.uuid, e.name, e.group_id, e.labels, e.created_at, \
             e.summary, e.attributes, e.kind, e.ingested_at, e.aliases ORDER BY e.uuid SKIP $offset LIMIT $limit",
            serde_json::json!({ "gid": group_id, "offset": offset as i64, "limit": limit as i64 }),
        )?;
        let mut rows = Vec::new();
        for row in result {
            rows.push(EntityRow {
                uuid: value_as_string(&row[0]),
                name: value_as_string(&row[1]),
                group_id: value_as_string(&row[2]),
                labels: value_as_str_list(&row[3]),
                created_at: value_as_timestamp_str(&row[4]),
                summary: value_as_string(&row[5]),
                attributes: value_as_string(&row[6]),
                kind: value_as_kind(&row[7]),
                ingested_at: value_as_timestamp_str(&row[8]),
                aliases: value_as_str_list(&row[9]),
                ..Default::default()
            });
        }
        Ok(rows)
    }

    /// Returns a paged list of Entity nodes that carry at least one specific type label
    /// (i.e., `size(labels) >= 2`). Phase D inspects these to add missing ancestor labels,
    /// covering both nodes that never had hierarchy (`["Entity", "Rfc"]`) and nodes whose
    /// ancestor labels are stale after a hierarchy change (`["Entity", "Document", "Rfc"]`).
    pub fn list_typed_entities_page(
        &self,
        group_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<EntityRow>, Error> {
        let result = self.query_params(
            "MATCH (e:Entity) WHERE e.group_id = $gid AND size(e.labels) >= 2 AND 'Entity' IN e.labels \
             RETURN e.uuid, e.name, e.group_id, e.labels, e.created_at, \
             e.summary, e.attributes, e.kind, e.ingested_at, e.aliases ORDER BY e.uuid SKIP $offset LIMIT $limit",
            serde_json::json!({ "gid": group_id, "offset": offset as i64, "limit": limit as i64 }),
        )?;
        let mut rows = Vec::new();
        for row in result {
            rows.push(EntityRow {
                uuid: value_as_string(&row[0]),
                name: value_as_string(&row[1]),
                group_id: value_as_string(&row[2]),
                labels: value_as_str_list(&row[3]),
                created_at: value_as_timestamp_str(&row[4]),
                summary: value_as_string(&row[5]),
                attributes: value_as_string(&row[6]),
                kind: value_as_kind(&row[7]),
                ingested_at: value_as_timestamp_str(&row[8]),
                aliases: value_as_str_list(&row[9]),
                ..Default::default()
            });
        }
        Ok(rows)
    }

    // ── dump/compaction query methods ─────────────────────────────────────────
    // Used exclusively by dump.rs for `knowledge_dump_wal`. Return raw column vectors so
    // dump.rs can access embedding values without extra allocations.
    //
    // Column ordering is fixed; dump.rs uses named const indices to avoid magic numbers.

    /// Page of Entity rows for dump.
    /// Columns: [uuid, name, group_id, labels, created_at, name_embedding, summary, attributes,
    /// summary_embedding, kind, ingested_at, aliases] — `summary_embedding` (issue #470) is appended last so the two existing
    /// callers (`dump.rs`, `backfill_summary_embeddings.rs`) that index by position into the first
    /// 8 columns are unaffected.
    pub(crate) fn dump_entities_page(
        &self,
        group_id: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Vec<lbug::Value>>, Error> {
        if let Some(gid) = group_id {
            self.query_params(
                "MATCH (n:Entity) WHERE n.group_id = $gid \
                 RETURN n.uuid, n.name, n.group_id, n.labels, n.created_at, \
                 n.name_embedding, n.summary, n.attributes, n.summary_embedding, n.kind, n.ingested_at, n.aliases \
                 ORDER BY n.uuid SKIP $offset LIMIT $limit",
                serde_json::json!({ "gid": gid, "offset": offset as i64, "limit": limit as i64 }),
            )
        } else {
            self.query_params(
                "MATCH (n:Entity) \
                 RETURN n.uuid, n.name, n.group_id, n.labels, n.created_at, \
                 n.name_embedding, n.summary, n.attributes, n.summary_embedding, n.kind, n.ingested_at, n.aliases \
                 ORDER BY n.uuid SKIP $offset LIMIT $limit",
                serde_json::json!({ "offset": offset as i64, "limit": limit as i64 }),
            )
        }
    }

    /// Page of Episodic rows for dump.
    /// Columns: [uuid, name, group_id, created_at, source, source_description, content,
    ///            content_embedding, valid_at, entity_edges, attributes, ingested_at,
    ///            superseded_at, superseded_by, superseded_by_kind, supersession_reason, doc_id, origin,
    ///            write_path, revision_id, revision_committed_at, byte_start, byte_end,
    ///            heading_path, chunk_hash, source_file, chunk_id, extraction_fingerprint]
    pub(crate) fn dump_episodics_page(
        &self,
        group_id: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Vec<lbug::Value>>, Error> {
        if let Some(gid) = group_id {
            self.query_params(
                "MATCH (n:Episodic) WHERE n.group_id = $gid \
                 RETURN n.uuid, n.name, n.group_id, n.created_at, n.source, \
                 n.source_description, n.content, n.content_embedding, n.valid_at, n.entity_edges, \
                 n.attributes, n.ingested_at, n.superseded_at, n.superseded_by, \
                 n.superseded_by_kind, n.supersession_reason, n.doc_id, n.origin, n.write_path, \
                 n.revision_id, n.revision_committed_at, n.byte_start, n.byte_end, \
                 n.heading_path, n.chunk_hash, n.source_file, n.chunk_id, \
                 n.extraction_fingerprint \
                 ORDER BY n.uuid SKIP $offset LIMIT $limit",
                serde_json::json!({ "gid": gid, "offset": offset as i64, "limit": limit as i64 }),
            )
        } else {
            self.query_params(
                "MATCH (n:Episodic) \
                 RETURN n.uuid, n.name, n.group_id, n.created_at, n.source, \
                 n.source_description, n.content, n.content_embedding, n.valid_at, n.entity_edges, \
                 n.attributes, n.ingested_at, n.superseded_at, n.superseded_by, \
                 n.superseded_by_kind, n.supersession_reason, n.doc_id, n.origin, n.write_path, \
                 n.revision_id, n.revision_committed_at, n.byte_start, n.byte_end, \
                 n.heading_path, n.chunk_hash, n.source_file, n.chunk_id, \
                 n.extraction_fingerprint \
                 ORDER BY n.uuid SKIP $offset LIMIT $limit",
                serde_json::json!({ "offset": offset as i64, "limit": limit as i64 }),
            )
        }
    }

    /// Page of RelatesToNode_ rows for dump.
    /// Columns: [uuid, name, group_id, created_at, fact, fact_embedding, episodes,
    ///            expired_at, valid_at, invalid_at, attributes, relation_type, ingested_at,
    ///            warrant, valid_at_source]
    pub(crate) fn dump_relatos_page(
        &self,
        group_id: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Vec<lbug::Value>>, Error> {
        if let Some(gid) = group_id {
            self.query_params(
                "MATCH (n:RelatesToNode_) WHERE n.group_id = $gid \
                 RETURN n.uuid, n.name, n.group_id, n.created_at, n.fact, \
                 n.fact_embedding, n.episodes, n.expired_at, n.valid_at, n.invalid_at, \
                 n.attributes, n.relation_type, n.ingested_at, n.warrant, n.valid_at_source \
                 ORDER BY n.uuid SKIP $offset LIMIT $limit",
                serde_json::json!({ "gid": gid, "offset": offset as i64, "limit": limit as i64 }),
            )
        } else {
            self.query_params(
                "MATCH (n:RelatesToNode_) \
                 RETURN n.uuid, n.name, n.group_id, n.created_at, n.fact, \
                 n.fact_embedding, n.episodes, n.expired_at, n.valid_at, n.invalid_at, \
                 n.attributes, n.relation_type, n.ingested_at, n.warrant, n.valid_at_source \
                 ORDER BY n.uuid SKIP $offset LIMIT $limit",
                serde_json::json!({ "offset": offset as i64, "limit": limit as i64 }),
            )
        }
    }

    /// Page of a group's fully wired edges with both endpoints' identity and stored labels, for
    /// the direction repair pass (#816). Edges missing either hop (e.g. unbound cross-group
    /// pointers) simply do not appear.
    /// Columns: [rn.uuid, rn.name, rn.attributes, src.uuid, src.name, src.labels, dst.uuid,
    /// dst.name, dst.labels]
    pub(crate) fn dump_relatos_endpoints_page(
        &self,
        group_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Vec<lbug::Value>>, Error> {
        self.query_params(
            "MATCH (s:Entity)-[:RELATES_TO]->(rn:RelatesToNode_)-[:RELATES_TO]->(d:Entity) \
             WHERE rn.group_id = $gid \
             RETURN rn.uuid, rn.name, rn.attributes, s.uuid, s.name, s.labels, \
             d.uuid, d.name, d.labels \
             ORDER BY rn.uuid SKIP $offset LIMIT $limit",
            serde_json::json!({ "gid": group_id, "offset": offset as i64, "limit": limit as i64 }),
        )
    }

    /// Re-wires one edge to `new_src → new_dst` (#816 repair swap). An edge is three structures —
    /// the `RelatesToNode_` shadow node (all data, no endpoint columns), the direct
    /// `Entity→Entity` rel (its own copy of the data), and the two hop rels — so a swap deletes
    /// the old direct rel and hops and recreates them reversed, rebuilding the direct rel from
    /// the shadow node's own columns. `attributes` (already read-merged by the caller) and
    /// `new_name` are written to the shadow node first; the `name` write is non-fatal because
    /// `name` is FTS-indexed and lbug may refuse a plain `SET` on an indexed column — in that
    /// case the stored name keeps its old orientation. Every statement goes through
    /// `exec_params`, so it is WAL-logged and replays.
    pub fn swap_relates_to_endpoints(
        &self,
        rn_uuid: &str,
        new_src: &str,
        new_dst: &str,
        new_name: Option<&str>,
        attributes: Option<&str>,
    ) -> Result<(), Error> {
        if let Some(attrs) = attributes {
            self.update_relates_to_attributes(rn_uuid, attrs)?;
        }
        if let Some(name) = new_name {
            if let Err(e) = self.exec_params(
                "MATCH (rn:RelatesToNode_ {uuid: $uuid}) SET rn.name = $name",
                serde_json::json!({ "uuid": rn_uuid, "name": name }),
            ) {
                eprintln!(
                    "liminis-context-graph: SET name on RelatesToNode_ failed during endpoint swap (non-fatal): {e}"
                );
            }
        }
        self.delete_relates_to_direct(rn_uuid)?;
        self.delete_relates_to_hop(rn_uuid, EndpointSide::Src)?;
        self.delete_relates_to_hop(rn_uuid, EndpointSide::Dst)?;
        self.create_relates_to_hop(rn_uuid, EndpointSide::Src, new_src)?;
        self.create_relates_to_hop(rn_uuid, EndpointSide::Dst, new_dst)?;
        self.exec_params(
            "MATCH (rn:RelatesToNode_ {uuid: $rn}), (src:Entity {uuid: $src}), \
                   (dst:Entity {uuid: $dst}) \
             MERGE (src)-[:RELATES_TO {uuid: rn.uuid, name: rn.name, group_id: rn.group_id, \
             fact: rn.fact, valid_at: rn.valid_at, invalid_at: rn.invalid_at, \
             attributes: rn.attributes}]->(dst)",
            serde_json::json!({ "rn": rn_uuid, "src": new_src, "dst": new_dst }),
        )
    }

    /// Writes the (already read-merged) `attributes` JSON for an edge whose
    /// `signature_mismatch` mark changed (#816), and best-effort syncs the direct rel's copy —
    /// reusing `invalidate_edge`'s non-fatal `SET`-on-rel pattern, since lbug may not support
    /// `SET` on rel properties.
    pub fn set_relates_to_signature_mark(
        &self,
        rn_uuid: &str,
        attributes: &str,
    ) -> Result<(), Error> {
        self.update_relates_to_attributes(rn_uuid, attributes)?;
        if let Err(e) = self.exec_params(
            "MATCH (src:Entity)-[r:RELATES_TO {uuid: $uuid}]->(dst:Entity) \
             SET r.attributes = $attributes",
            serde_json::json!({ "uuid": rn_uuid, "attributes": attributes }),
        ) {
            eprintln!(
                "liminis-context-graph: SET attributes on RELATES_TO rel unsupported or failed (non-fatal): {e}"
            );
        }
        Ok(())
    }

    /// Page of Community rows for dump.
    /// Columns: [uuid, name, group_id, created_at, name_embedding, summary]
    pub(crate) fn dump_community_page(
        &self,
        group_id: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Vec<lbug::Value>>, Error> {
        if let Some(gid) = group_id {
            self.query_params(
                "MATCH (n:Community) WHERE n.group_id = $gid \
                 RETURN n.uuid, n.name, n.group_id, n.created_at, n.name_embedding, n.summary \
                 ORDER BY n.uuid SKIP $offset LIMIT $limit",
                serde_json::json!({ "gid": gid, "offset": offset as i64, "limit": limit as i64 }),
            )
        } else {
            self.query_params(
                "MATCH (n:Community) \
                 RETURN n.uuid, n.name, n.group_id, n.created_at, n.name_embedding, n.summary \
                 ORDER BY n.uuid SKIP $offset LIMIT $limit",
                serde_json::json!({ "offset": offset as i64, "limit": limit as i64 }),
            )
        }
    }

    /// Page of Saga rows for dump.
    /// Columns: [uuid, name, group_id, created_at]
    pub(crate) fn dump_saga_page(
        &self,
        group_id: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Vec<lbug::Value>>, Error> {
        if let Some(gid) = group_id {
            self.query_params(
                "MATCH (n:Saga) WHERE n.group_id = $gid \
                 RETURN n.uuid, n.name, n.group_id, n.created_at \
                 ORDER BY n.uuid SKIP $offset LIMIT $limit",
                serde_json::json!({ "gid": gid, "offset": offset as i64, "limit": limit as i64 }),
            )
        } else {
            self.query_params(
                "MATCH (n:Saga) \
                 RETURN n.uuid, n.name, n.group_id, n.created_at \
                 ORDER BY n.uuid SKIP $offset LIMIT $limit",
                serde_json::json!({ "offset": offset as i64, "limit": limit as i64 }),
            )
        }
    }

    /// Page of RELATES_TO two-hop links for dump (src→RelatesToNode_→dst pattern).
    /// Columns: [src_uuid, rn_uuid, dst_uuid]
    pub(crate) fn dump_relates_to_page(
        &self,
        group_id: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Vec<lbug::Value>>, Error> {
        if let Some(gid) = group_id {
            self.query_params(
                "MATCH (src:Entity)-[:RELATES_TO]->(rn:RelatesToNode_)-[:RELATES_TO]->(dst:Entity) \
                 WHERE rn.group_id = $gid \
                 RETURN src.uuid, rn.uuid, dst.uuid \
                 ORDER BY rn.uuid SKIP $offset LIMIT $limit",
                serde_json::json!({ "gid": gid, "offset": offset as i64, "limit": limit as i64 }),
            )
        } else {
            self.query_params(
                "MATCH (src:Entity)-[:RELATES_TO]->(rn:RelatesToNode_)-[:RELATES_TO]->(dst:Entity) \
                 RETURN src.uuid, rn.uuid, dst.uuid \
                 ORDER BY rn.uuid SKIP $offset LIMIT $limit",
                serde_json::json!({ "offset": offset as i64, "limit": limit as i64 }),
            )
        }
    }

    /// Page of MENTIONS edges for dump.
    /// Columns: [ep_uuid, en_uuid, r_uuid, r_group_id, r_created_at]
    /// `r_uuid` is NULL for edges written by native ingest (`insert_mentions_edge`); callers must
    /// dump those too (ADR-0882). Ordered by every returned column, `(ep.uuid, en.uuid, r.group_id,
    /// r.uuid, r.created_at)`: parallel duplicate edges tie on the endpoint keys, and SKIP/LIMIT
    /// paging over a tie group can drop one edge and repeat another (including the uuid-bearing
    /// one). lbug cannot `ORDER BY` the internal rel id, so the remaining columns are the
    /// tiebreaker; rows that still tie are identical in every dumped column, so which of them
    /// lands on which page cannot change the emitted set.
    pub(crate) fn dump_mentions_page(
        &self,
        group_id: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Vec<lbug::Value>>, Error> {
        if let Some(gid) = group_id {
            self.query_params(
                "MATCH (ep:Episodic)-[r:MENTIONS]->(en:Entity) WHERE r.group_id = $gid \
                 RETURN ep.uuid, en.uuid, r.uuid, r.group_id, r.created_at \
                 ORDER BY ep.uuid, en.uuid, r.group_id, r.uuid, r.created_at SKIP $offset LIMIT $limit",
                serde_json::json!({ "gid": gid, "offset": offset as i64, "limit": limit as i64 }),
            )
        } else {
            self.query_params(
                "MATCH (ep:Episodic)-[r:MENTIONS]->(en:Entity) \
                 RETURN ep.uuid, en.uuid, r.uuid, r.group_id, r.created_at \
                 ORDER BY ep.uuid, en.uuid, r.group_id, r.uuid, r.created_at SKIP $offset LIMIT $limit",
                serde_json::json!({ "offset": offset as i64, "limit": limit as i64 }),
            )
        }
    }

    /// Page of HAS_EPISODE edges (Saga→Episodic) for dump.
    /// Columns: [sg_uuid, ep_uuid, r_uuid, r_group_id, r_created_at]
    pub(crate) fn dump_has_episode_page(
        &self,
        group_id: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Vec<lbug::Value>>, Error> {
        if let Some(gid) = group_id {
            self.query_params(
                "MATCH (sg:Saga)-[r:HAS_EPISODE]->(ep:Episodic) WHERE r.group_id = $gid \
                 RETURN sg.uuid, ep.uuid, r.uuid, r.group_id, r.created_at \
                 ORDER BY sg.uuid, ep.uuid, r.uuid, r.group_id, r.created_at SKIP $offset LIMIT $limit",
                serde_json::json!({ "gid": gid, "offset": offset as i64, "limit": limit as i64 }),
            )
        } else {
            self.query_params(
                "MATCH (sg:Saga)-[r:HAS_EPISODE]->(ep:Episodic) \
                 RETURN sg.uuid, ep.uuid, r.uuid, r.group_id, r.created_at \
                 ORDER BY sg.uuid, ep.uuid, r.uuid, r.group_id, r.created_at SKIP $offset LIMIT $limit",
                serde_json::json!({ "offset": offset as i64, "limit": limit as i64 }),
            )
        }
    }

    /// Page of HAS_MEMBER edges (Community→Entity) for dump.
    /// Columns: [c_uuid, e_uuid, r_uuid, r_group_id, r_created_at]
    pub(crate) fn dump_has_member_entity_page(
        &self,
        group_id: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Vec<lbug::Value>>, Error> {
        if let Some(gid) = group_id {
            self.query_params(
                "MATCH (c:Community)-[r:HAS_MEMBER]->(e:Entity) WHERE r.group_id = $gid \
                 RETURN c.uuid, e.uuid, r.uuid, r.group_id, r.created_at \
                 ORDER BY c.uuid, e.uuid, r.uuid, r.group_id, r.created_at SKIP $offset LIMIT $limit",
                serde_json::json!({ "gid": gid, "offset": offset as i64, "limit": limit as i64 }),
            )
        } else {
            self.query_params(
                "MATCH (c:Community)-[r:HAS_MEMBER]->(e:Entity) \
                 RETURN c.uuid, e.uuid, r.uuid, r.group_id, r.created_at \
                 ORDER BY c.uuid, e.uuid, r.uuid, r.group_id, r.created_at SKIP $offset LIMIT $limit",
                serde_json::json!({ "offset": offset as i64, "limit": limit as i64 }),
            )
        }
    }

    /// Page of HAS_MEMBER edges (Community→Community) for dump.
    /// Columns: [c_uuid, m_uuid, r_uuid, r_group_id, r_created_at]
    pub(crate) fn dump_has_member_community_page(
        &self,
        group_id: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Vec<lbug::Value>>, Error> {
        if let Some(gid) = group_id {
            self.query_params(
                "MATCH (c:Community)-[r:HAS_MEMBER]->(m:Community) WHERE r.group_id = $gid \
                 RETURN c.uuid, m.uuid, r.uuid, r.group_id, r.created_at \
                 ORDER BY c.uuid, m.uuid, r.uuid, r.group_id, r.created_at SKIP $offset LIMIT $limit",
                serde_json::json!({ "gid": gid, "offset": offset as i64, "limit": limit as i64 }),
            )
        } else {
            self.query_params(
                "MATCH (c:Community)-[r:HAS_MEMBER]->(m:Community) \
                 RETURN c.uuid, m.uuid, r.uuid, r.group_id, r.created_at \
                 ORDER BY c.uuid, m.uuid, r.uuid, r.group_id, r.created_at SKIP $offset LIMIT $limit",
                serde_json::json!({ "offset": offset as i64, "limit": limit as i64 }),
            )
        }
    }

    /// Page of NEXT_EPISODE edges (Episodic→Episodic) for dump.
    /// Columns: [ep1_uuid, ep2_uuid, r_uuid, r_group_id, r_created_at]
    pub(crate) fn dump_next_episode_page(
        &self,
        group_id: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Vec<lbug::Value>>, Error> {
        if let Some(gid) = group_id {
            self.query_params(
                "MATCH (ep1:Episodic)-[r:NEXT_EPISODE]->(ep2:Episodic) WHERE r.group_id = $gid \
                 RETURN ep1.uuid, ep2.uuid, r.uuid, r.group_id, r.created_at \
                 ORDER BY ep1.uuid, ep2.uuid, r.uuid, r.group_id, r.created_at SKIP $offset LIMIT $limit",
                serde_json::json!({ "gid": gid, "offset": offset as i64, "limit": limit as i64 }),
            )
        } else {
            self.query_params(
                "MATCH (ep1:Episodic)-[r:NEXT_EPISODE]->(ep2:Episodic) \
                 RETURN ep1.uuid, ep2.uuid, r.uuid, r.group_id, r.created_at \
                 ORDER BY ep1.uuid, ep2.uuid, r.uuid, r.group_id, r.created_at SKIP $offset LIMIT $limit",
                serde_json::json!({ "offset": offset as i64, "limit": limit as i64 }),
            )
        }
    }

    /// Returns entities whose name starts with `name_prefix`.
    /// Pass `""` to return all entities.
    pub fn search_entities(&self, name_prefix: &str) -> Result<Vec<EntityRow>, Error> {
        let result = self.query_params(
            "MATCH (e:Entity) WHERE e.name STARTS WITH $prefix \
             RETURN e.uuid, e.name, e.group_id, e.summary, e.attributes, e.kind",
            serde_json::json!({ "prefix": name_prefix }),
        )?;
        let mut rows = Vec::new();
        for row in result {
            rows.push(EntityRow {
                uuid: value_as_string(&row[0]),
                name: value_as_string(&row[1]),
                group_id: value_as_string(&row[2]),
                summary: value_as_string(&row[3]),
                attributes: value_as_string(&row[4]),
                kind: value_as_kind(&row[5]),
                ..Default::default()
            });
        }
        Ok(rows)
    }
}

// ── bound-parameter mapping ─────────────────────────────────────────────────────

/// Materializes a raw lbug `QueryResult` into rows, surfacing per-row conversion failures as
/// errors (issue #930). lbug 0.23 changed `QueryResult`'s item from `Vec<Value>` to
/// `Result<Vec<Value>, ConversionError>`; a row that cannot be converted (decimal / interval /
/// type mismatch) used to panic inside the crate and is now an ordinary `Error::Lbug`.
pub(crate) fn collect_rows(result: lbug::QueryResult<'_>) -> Result<Vec<Vec<Value>>, Error> {
    result
        .map(|row| row.map_err(|e| Error::Lbug(lbug::Error::from(e))))
        .collect()
}

/// Maps a JSON params object to lbug bound `(name, Value)` pairs for prepared-statement
/// execution. Type-agnostic by design: lbug coerces each bound value to its destination
/// column type, so we never need to know the schema here. (Empirically verified against
/// lbug 0.17: an RFC-3339 `String` binds into a `TIMESTAMP` column; a numeric list binds
/// into a `FLOAT[N]` column; a string list binds into a `STRING[]` column.)
///
/// A non-object params value (e.g. `Null`, as recorded by `raw_query` for DDL) yields no
/// bound params.
fn json_params_to_values(params: &serde_json::Value) -> Vec<(String, Value)> {
    let serde_json::Value::Object(map) = params else {
        return Vec::new();
    };
    map.iter()
        .map(|(k, v)| (k.clone(), json_value_for_param(k, v)))
        .collect()
}

/// Maps a `document_baseline_episodes` result row (the nine baseline columns) to a
/// [`crate::document::diff::BaselineEpisode`].
fn baseline_episode_from_row(r: &[lbug::Value]) -> crate::document::diff::BaselineEpisode {
    crate::document::diff::BaselineEpisode {
        uuid: value_as_string(&r[0]),
        name: value_as_string(&r[1]),
        write_path: value_as_optional_string(&r[2]),
        revision_id: value_as_optional_string(&r[3]),
        revision_committed_at_us: match &r[4] {
            lbug::Value::Null(_) => None,
            other => Some(value_as_timestamp_micros(other)),
        },
        heading_path: value_as_str_list(&r[5]),
        chunk_hash: value_as_optional_string(&r[6]),
        byte_start: value_as_optional_i64(&r[7]),
        content: value_as_string(&r[8]),
    }
}

/// Maps a `DocRevision` row (columns: uuid, group_id, doc_id, title, source_path, origin,
/// effective_at, committed_at, reference_time, attributes, content_hash, byte_len,
/// chunker_version, chunk_names, previous_revision_id) to its record (issue #785). Timestamps
/// come back RFC 3339 with sub-second precision, so a re-bound value is the same instant.
pub(crate) fn doc_revision_from_row(r: &[lbug::Value]) -> crate::document::DocRevisionRecord {
    let ts = |v: &lbug::Value| match v {
        lbug::Value::Null(_) => None,
        other => Some(crate::belief::format_us(value_as_timestamp_micros(other))),
    };
    crate::document::DocRevisionRecord {
        revision_id: value_as_string(&r[0]),
        group_id: value_as_string(&r[1]),
        doc_id: value_as_string(&r[2]),
        title: value_as_optional_string(&r[3]),
        source_path: value_as_optional_string(&r[4]),
        origin: value_as_string(&r[5]),
        effective_at: ts(&r[6]),
        committed_at: ts(&r[7]).unwrap_or_default(),
        reference_time: value_as_string(&r[8]),
        attributes: value_as_string(&r[9]),
        content_hash: value_as_string(&r[10]),
        byte_len: value_as_optional_i64(&r[11]).unwrap_or(0),
        chunker_version: value_as_optional_i64(&r[12]).unwrap_or(0),
        chunk_names: value_as_str_list(&r[13]),
        previous_revision_id: value_as_optional_string(&r[14]),
    }
}

/// Key of a `DocSupersession` row: `group_id ␟ superseded_doc_id` (issue #707). Keying by the
/// superseded document makes "at most one superseding document per group" structural.
pub(crate) fn doc_supersession_key(group_id: &str, superseded_doc_id: &str) -> String {
    format!("{group_id}\u{1f}{superseded_doc_id}")
}

/// Parameter names that target `TIMESTAMP` columns. Only these bind an RFC-3339 or space-format
/// string as a typed `Value::Timestamp`; every other string binds verbatim as `Value::String`.
///
/// This gate prevents value-shape sniffing from rewriting user content in STRING columns
/// (`content`, `summary`, `fact`, `name`) into timestamps. Explicit coercion is required because
/// lbug does not implicitly cast `STRING`→`TIMESTAMP` in `SET col = $x` assignments (it does in
/// CREATE property maps); gating by param name makes coercion column-aware.
/// `timestamp($x)`-wrapped templates also accept a typed Timestamp (idempotent).
///
/// # Write-path inventory (Issue #170)
///
/// Every write path that sends data to lbug is listed below with its coercion status. When you
/// add a new write path or a new TIMESTAMP column to the schema:
///   - If the Cypher uses bare `SET col = $param` → add the param name to `TIMESTAMP_PARAM_NAMES`
///   - If the Cypher uses `timestamp($param)` or `CASE WHEN … THEN NULL ELSE timestamp($param) END`
///     → the Cypher wrapper handles coercion; no change to `TIMESTAMP_PARAM_NAMES` needed
///   - NEVER interpolate a timestamp string directly into a Cypher literal — always use bound params
///
/// | Write path                              | Method           | Status                      |
/// |-----------------------------------------|------------------|-----------------------------|
/// | `insert_entity`                         | `exec_params`    | ✓ exec_params gate          |
/// | `insert_episodic`                       | `exec_params`    | ✓ exec_params gate          |
/// | `insert_relates_to_edge`                | `exec_params`    | ✓ exec_params gate          |
/// | `insert_mentions_edge`                  | `exec_params`    | ✓ exec_params gate          |
/// | `invalidate_edge`                       | `exec_params`    | ✓ exec_params gate          |
/// | `update_entity_labels`                  | `exec_params`    | ✓ no timestamp fields       |
/// | `update_entity_created_at`              | `exec_params`    | ✓ Cypher wrapper (see note) |
/// | `corrections::apply_same_as`            | via insert/inval | ✓ exec_params gate          |
/// | `corrections::apply_retract`            | via invalidate   | ✓ exec_params gate          |
/// | `corrections::apply_entity_type_labels` | via update_labels| ✓ no timestamp fields       |
/// | `merge_entities`                        | via insert/inval | ✓ exec_params gate          |
/// | `insert_cross_group_edge` (#369)        | `exec_params`    | ✓ exec_params gate          |
/// | `create_relates_to_hop` (#369)          | `exec_params`    | ✓ no timestamp fields       |
/// | `delete_relates_to_hop` (#369)          | `exec_params`    | ✓ no timestamp fields       |
/// | `update_relates_to_attributes` (#369)   | `exec_params`    | ✓ no timestamp fields       |
/// | `create_relates_to_direct` (#369)       | `exec_params`    | ✓ exec_params gate          |
/// | `create_doc_supersession` (#707)        | `exec_params`    | ✓ exec_params gate          |
/// | `rekey_episode`/`rekey_doc_revision` (#903) | `exec_params` | ✓ no timestamp fields       |
/// | `delete_relates_to_direct` (#369)       | `exec_params`    | ✓ no timestamp fields       |
/// | `dump.rs` (all node/edge types)         | `WalWriter`      | ✓ RFC-3339+µs WAL; Cypher   |
/// |                                         |                  |   wrapper coerces on replay |
/// | `knowledge_query_cypher`                | `cypher_query`   | safe — raw Cypher, no param |
/// |                                         |                  | interpolation (FR-008)      |
/// | Relation canonicalization (#163)        | not yet impl.    | deferred — #163 pending     |
///
/// Note: `update_entity_created_at` uses param name `$new_created_at` (NOT in this list) plus a
/// `timestamp($new_created_at)` Cypher wrapper. This is intentional — the value arrives as a
/// space-format string from `value_as_timestamp_str` and the wrapper handles coercion. Do NOT add
/// `new_created_at` to this list; doing so would double-apply coercion and break the path.
const TIMESTAMP_PARAM_NAMES: &[&str] = &[
    "created_at",
    "valid_at",
    "invalid_at",
    "expired_at",
    "ingested_at",
    "superseded_at",
    "live_at",
    "believed_at",
    "effective_at",
    "recorded_at",
    // Document mode (issue #785): bound by bare `SET`/`CREATE` on TIMESTAMP columns.
    "revision_committed_at",
    "committed_at",
];

/// Maps a JSON param `(name, value)` to an lbug `Value`, applying timestamp typing only to
/// known timestamp-column param names (see `TIMESTAMP_PARAM_NAMES`).
///
/// Accepts two timestamp formats:
/// - RFC-3339 (e.g. `"2026-06-01T12:00:00Z"`) — produced by the WAL write path.
/// - Space format (e.g. `"2026-06-01 00:00:00"`) — produced by `value_as_timestamp_str` when
///   reading timestamps back from lbug. Parsed as UTC. This covers the merge round-trip path
///   where edges are read from the DB and re-inserted via `insert_relates_to_edge`.
fn json_value_for_param(key: &str, v: &serde_json::Value) -> Value {
    if TIMESTAMP_PARAM_NAMES.contains(&key) {
        if let serde_json::Value::String(s) = v {
            if let Some(odt) = parse_timestamp_str(s) {
                return Value::Timestamp(odt);
            }
        }
    }
    json_to_value(v)
}

/// Maps the 12-column `rn.uuid, rn.name, src.uuid, dst.uuid, rn.group_id, rn.fact, rn.valid_at,
/// rn.invalid_at, rn.attributes, rn.relation_type, rn.ingested_at, rn.created_at` row.
fn relates_to_edge_from_row(row: &[lbug::Value]) -> RelatesToEdge {
    RelatesToEdge {
        uuid: value_as_string(&row[0]),
        name: value_as_string(&row[1]),
        source_node_uuid: value_as_string(&row[2]),
        target_node_uuid: value_as_string(&row[3]),
        group_id: value_as_string(&row[4]),
        fact: value_as_string(&row[5]),
        valid_at: value_as_optional_timestamp_str(&row[6]),
        invalid_at: value_as_optional_timestamp_str(&row[7]),
        attributes: value_as_string(&row[8]),
        relation_type: value_as_optional_string(&row[9]),
        ingested_at: value_as_timestamp_str(&row[10]),
        created_at: value_as_timestamp_str(&row[11]),
        ..Default::default()
    }
}

/// Filters of [`Conn::list_relationships_page`] (issue #1034). Every set filter must hold.
#[derive(Debug, Default, Clone, Copy)]
pub struct RelFilter<'a> {
    /// `None` or an empty slice means every group.
    pub group_ids: Option<&'a [&'a str]>,
    /// Exact match on `relation_type`.
    pub relation_types: Option<&'a [String]>,
    pub source_uuid: Option<&'a str>,
    pub target_uuid: Option<&'a str>,
    /// Either endpoint.
    pub endpoint_uuid: Option<&'a str>,
    /// Normalised entity kinds of the endpoints.
    pub source_kind: Option<&'a str>,
    pub target_kind: Option<&'a str>,
    /// Point in time: edges valid at it. RFC-3339 or space format.
    pub valid_at: Option<&'a str>,
    /// Edges invalidated at or before it. RFC-3339 or space format.
    pub invalid_at: Option<&'a str>,
}

thread_local! {
    /// Parameterized read queries issued by this thread (issue #1041). Read by
    /// [`query_count`] so a test can show that a composite read issues a number of queries
    /// independent of the size of the data it reads. Thread-local so concurrently running tests
    /// do not add noise to each other's measurement.
    static QUERY_COUNT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The number of [`Conn::query_params`] calls this thread has made so far (monotonic; diff two
/// readings to measure a span).
pub fn query_count() -> u64 {
    QUERY_COUNT.with(|c| c.get())
}

/// Row order of [`Conn::list_relationships_page`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeOrder {
    /// `created_at` ascending (NULL last), then `uuid` ascending — the paged order.
    CreatedAsc,
    /// `uuid` descending — the legacy unpaged order of `knowledge_list_relationships`.
    UuidDesc,
    /// `created_at` descending (NULL last), then `uuid` descending — newest first. Used only by
    /// `knowledge_entity_context` (issue #1041) to take a bounded newest-edge window; it takes
    /// no keyset position and never appears in a cursor.
    CreatedDesc,
}

/// Keyset position (exclusive) of [`Conn::list_relationships_page`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EdgeAfter {
    /// After `(created_at µs | NULL, uuid)` in [`EdgeOrder::CreatedAsc`].
    Created(Option<i64>, String),
    /// After `uuid` in [`EdgeOrder::UuidDesc`].
    UuidDesc(String),
}

/// A keyset `created_at` bound as the RFC-3339 string a TIMESTAMP_PARAM_NAMES param is typed from.
fn micros_to_rfc3339(us: i64) -> Result<String, Error> {
    let dt = time::OffsetDateTime::from_unix_timestamp_nanos(us as i128 * 1_000)
        .map_err(|e| Error::InvalidCursor(format!("bad position: {e}")))?;
    Ok(format_datetime_rfc3339_subsecond(dt))
}

/// Parses a timestamp string in either format this codebase accepts on a `TIMESTAMP` column:
/// RFC-3339 (the WAL write-path format) or lbug's space-delimited `"YYYY-MM-DD HH:MM:SS"`
/// read-back format (assumed UTC). Shared by `json_value_for_param`'s column-write coercion and
/// [`validate_and_normalize_valid_at`]'s upfront call-time validation, so there is exactly one
/// definition of "which formats we accept" rather than a second copy that could drift.
pub(crate) fn parse_timestamp_str(s: &str) -> Option<time::OffsetDateTime> {
    if let Ok(odt) = time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
    {
        return Some(odt);
    }
    const SPACE_FMT: &[time::format_description::FormatItem<'static>] =
        time::macros::format_description!("[year]-[month]-[day] [hour]:[minute]:[second]");
    if let Ok(pdt) = time::PrimitiveDateTime::parse(s, SPACE_FMT) {
        return Some(pdt.assume_utc());
    }
    None
}

/// Stamps a record's ingest time (issue #673, ADR-0673): the service clock at the moment of the
/// first write, in the WAL `ts` format. A non-empty `existing` is kept as-is — that is only ever
/// a value the service itself produced earlier (a corrections edge copy carrying the original
/// edge's ingest time), never a request parameter: no handler maps a request key onto
/// `ingested_at`, so a caller cannot influence the stored value (FR-002).
pub(crate) fn ingested_at_or_now(existing: &str) -> String {
    if existing.is_empty() {
        chrono::Utc::now()
            .format("%Y-%m-%dT%H:%M:%S%.6f+00:00")
            .to_string()
    } else {
        existing.to_string()
    }
}

/// Validates and normalizes a caller-supplied `valid_at` timestamp (RFC-3339 or lbug's
/// space-delimited read-back format) to canonical RFC-3339 *before* any `exec_params` call —
/// closing a real lbug `Binder exception` hazard on unparseable input at the point the caller's
/// value is first seen, rather than inside a write closure after other statements in the same
/// handler may already have executed (issue #379 FR-022).
pub fn validate_and_normalize_valid_at(raw: &str) -> Result<String, Error> {
    parse_timestamp_str(raw)
        .map(|odt| {
            odt.format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_else(|_| raw.to_string())
        })
        .ok_or_else(|| {
            Error::Ipc(format!(
                "valid_at '{raw}' is not a valid RFC-3339 or 'YYYY-MM-DD HH:MM:SS' timestamp"
            ))
        })
}

/// Converts a single JSON value to an lbug `Value`. Numeric arrays are forced to `Double`
/// children (embeddings are floats; lbug coerces `Double`→`Float` into `FLOAT[N]`), which
/// also avoids a heterogeneous int/float list when an embedding contains an exact `0`.
fn json_to_value(v: &serde_json::Value) -> Value {
    match v {
        serde_json::Value::Null => Value::Null(LogicalType::Any),
        serde_json::Value::Bool(b) => Value::Bool(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Int64(i)
            } else {
                Value::Double(n.as_f64().unwrap_or(0.0))
            }
        }
        // Strings bind verbatim. Timestamp typing is applied upstream in `json_value_for_param`,
        // gated on the destination column's param name — never on value shape — so user content
        // that happens to look like a timestamp is never rewritten.
        serde_json::Value::String(s) => Value::String(s.clone()),
        serde_json::Value::Array(arr) => match arr.first() {
            Some(serde_json::Value::Number(_)) => Value::List(
                LogicalType::Double,
                arr.iter()
                    .map(|x| Value::Double(x.as_f64().unwrap_or(0.0)))
                    .collect(),
            ),
            Some(serde_json::Value::String(_)) => Value::List(
                LogicalType::String,
                arr.iter()
                    .map(|x| Value::String(x.as_str().unwrap_or_default().to_string()))
                    .collect(),
            ),
            Some(_) => {
                let child = logical_type_of(&arr[0]);
                Value::List(child, arr.iter().map(json_to_value).collect())
            }
            // Empty list: default to STRING[] — the only plausibly-empty array columns are
            // STRING[] (episodes, labels, entity_edges); embeddings are always populated.
            None => Value::List(LogicalType::String, Vec::new()),
        },
        // Nested objects are rare in our params; bind as JSON so lbug can store/coerce.
        serde_json::Value::Object(_) => Value::Json(v.clone()),
    }
}

fn logical_type_of(v: &serde_json::Value) -> LogicalType {
    match v {
        serde_json::Value::Bool(_) => LogicalType::Bool,
        serde_json::Value::Number(n) => {
            if n.as_i64().is_some() {
                LogicalType::Int64
            } else {
                LogicalType::Double
            }
        }
        _ => LogicalType::String,
    }
}

// ── helpers ───────────────────────────────────────────────────────────────────

/// Row shape: `uuid, name, group_id, ingested_at, superseded_at, superseded_by,
/// supersession_reason[, revision_id, revision_committed_at]` (issue #706; #785).
fn episode_record_from_row(r: &[lbug::Value]) -> crate::correction_reads::EpisodeRecord {
    let micros = |v: &lbug::Value| match v {
        lbug::Value::Null(_) => None,
        other => Some(value_as_timestamp_micros(other)),
    };
    crate::correction_reads::EpisodeRecord {
        uuid: value_as_string(&r[0]),
        name: value_as_string(&r[1]),
        group_id: value_as_string(&r[2]),
        ingested_at_us: micros(&r[3]),
        superseded_at_us: micros(&r[4]),
        superseded_by: value_as_optional_string(&r[5]),
        supersession_reason: value_as_optional_string(&r[6]),
        revision_id_present: r.get(7).and_then(value_as_optional_string).is_some(),
        revision_committed_at_us: r.get(8).and_then(micros),
    }
}

pub(crate) fn value_as_string(v: &lbug::Value) -> String {
    match v {
        lbug::Value::String(s) => s.clone(),
        lbug::Value::Null(_) => String::new(),
        _ => v.to_string(),
    }
}

pub(crate) fn value_as_timestamp_str(v: &lbug::Value) -> String {
    match v {
        lbug::Value::Timestamp(dt) => format_datetime(*dt),
        lbug::Value::String(s) => s.clone(),
        lbug::Value::Null(_) => String::new(),
        _ => v.to_string(),
    }
}

/// Microseconds since the Unix epoch for a TIMESTAMP value (0 for NULL / unparseable). Keyset
/// cursors need this because [`value_as_timestamp_str`] truncates to whole seconds.
pub(crate) fn value_as_timestamp_micros(v: &lbug::Value) -> i64 {
    value_as_optional_timestamp_micros(v).unwrap_or(0)
}

/// As [`value_as_timestamp_micros`], but `None` for NULL or an unparsable value rather than 0.
pub(crate) fn value_as_optional_timestamp_micros(v: &lbug::Value) -> Option<i64> {
    let dt = match v {
        lbug::Value::Timestamp(dt) => Some(*dt),
        lbug::Value::String(s) => parse_timestamp_str(s),
        _ => None,
    };
    dt.map(|dt| (dt.unix_timestamp_nanos() / 1_000) as i64)
}

pub(crate) fn value_as_optional_timestamp_str(v: &lbug::Value) -> Option<String> {
    match v {
        lbug::Value::Null(_) => None,
        other => Some(value_as_timestamp_str(other)),
    }
}

/// One `Episodic-[:MENTIONS]->Entity` row (issue #857): the origin info `support` is computed
/// from, plus the per-episode provenance `include_episodes` reports.
#[derive(Debug, Clone)]
pub struct MentionRow {
    pub entity_uuid: String,
    pub episode_uuid: String,
    pub info: crate::origin::EpisodeOriginInfo,
    pub source_description: String,
    /// The stored `source_file`; `None` when NULL or empty (legacy rows).
    pub source_file: Option<String>,
    pub created_at_us: i64,
}

/// One `RelatesToNode_` row with its endpoints, for the "same fact" sibling grouping (ADR-0752).
#[derive(Debug, Clone)]
pub struct SiblingEdgeRow {
    pub uuid: String,
    pub group_id: String,
    pub source_uuid: String,
    pub target_uuid: String,
    pub name: String,
    pub episodes: Vec<String>,
}

/// The identity columns of one live episode, as `knowledge_move_document` reads them (#903).
#[derive(Debug, Clone)]
pub struct MoveCandidate {
    pub uuid: String,
    /// Believed now (the `delete_by_source` live predicate); a superseded revision is history.
    pub live: bool,
    pub group_id: String,
    pub doc_id: Option<String>,
    pub source_file: Option<String>,
    pub source_description: String,
    pub name: String,
    pub chunk_id: Option<String>,
    pub write_path: Option<String>,
}

/// `EpisodeOriginInfo::is_live(t)` as Cypher over an `ep` `Episodic` row (binds `$live_at`):
/// not superseded by `t`, not part of a revision that was never committed or committed after
/// `t`, and already ingested at `t` (the episode analogue of an edge's `NotYetIngested`).
/// Every query that pushes this predicate must also bind `live_at` (as a typed timestamp, it is in
/// `TIMESTAMP_PARAM_NAMES`); the predicate and the binding travel together.
const EPISODE_LIVE_AT_PREDICATE: &str =
    "(ep.superseded_at IS NULL OR ep.superseded_at > $live_at) \
     AND (ep.revision_id IS NULL \
          OR (ep.revision_committed_at IS NOT NULL AND ep.revision_committed_at <= $live_at)) \
     AND (ep.ingested_at IS NULL OR ep.ingested_at <= $live_at)";

/// The canonical "believed now" test on an `ep` `Episodic` row (binds `$live_at`): never
/// superseded, or superseded only at a *future* instant by a document supersession (#707) or a
/// document retirement (#859, `document_removed`), and not part of an uncommitted document
/// revision. `delete_by_source` and `knowledge_move_document` share it, so a note that is between
/// `knowledge_retire_document(effective_at: future)` and that date is live to both.
pub(crate) const LIVE_EPISODE_PREDICATE: &str = "(ep.superseded_at IS NULL \
     OR ((ep.superseded_by_kind = 'document' OR ep.supersession_reason = 'document_removed') \
         AND ep.superseded_at > $live_at)) \
     AND (ep.revision_id IS NULL OR ep.revision_committed_at IS NOT NULL)";

/// What a `doc_id` carries outside `Episodic` (#903): see [`Conn::destination_doc_state`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DestDocState {
    /// `DocRevision` rows of the document.
    pub revisions: usize,
    /// It is the superseded side of a `DocSupersession` record.
    pub superseded_record: bool,
    /// `DocSupersession` records naming it as the superseding document.
    pub superseding_records: usize,
    /// Episodes (of other documents) whose `superseded_by` names it.
    pub superseded_by_episodes: usize,
}

/// The identity-bearing columns of a `DocRevision` row (#903).
#[derive(Debug, Clone)]
pub struct DocRevisionKeys {
    pub uuid: String,
    pub source_path: Option<String>,
    pub chunk_names: Vec<String>,
}

/// The final values of the identity columns one move changes on one episode (#903). A `None`
/// column is left untouched.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EpisodeRekey {
    pub doc_id: Option<String>,
    pub source_file: Option<String>,
    pub source_description: Option<String>,
    pub name: Option<String>,
    pub chunk_id: Option<String>,
}

/// The columns an origin-stamp rule selects on (issue #752).
#[derive(Debug, Clone)]
pub struct StampCandidate {
    pub uuid: String,
    pub doc_id: Option<String>,
    pub origin: crate::origin::Origin,
    pub source_description: String,
    pub attributes: String,
}

/// `EpisodeSupersession` from the eight-column projection
/// `superseded_at, superseded_by_kind, superseded_by, supersession_reason, group_id, doc_id,
/// revision_id, revision_committed_at` (`cols` is exactly those eight). The one mapping shared by
/// [`Conn::get_episode_supersession`] and the status-breakdown scan.
fn episode_supersession_from_cols(cols: &[lbug::Value]) -> crate::belief::EpisodeSupersession {
    crate::belief::EpisodeSupersession {
        superseded_at_us: match &cols[0] {
            lbug::Value::Null(_) => None,
            other => Some(value_as_timestamp_micros(other)),
        },
        kind: value_as_optional_string(&cols[1]),
        superseded_by: value_as_optional_string(&cols[2]),
        reason: value_as_optional_string(&cols[3]),
        group_id: value_as_string(&cols[4]),
        doc_id: value_as_optional_string(&cols[5]),
        // Document mode (issue #785): a pending episode is never believed.
        revision_id_present: value_as_optional_string(&cols[6]).is_some(),
        revision_committed_at_us: match &cols[7] {
            lbug::Value::Null(_) => None,
            other => Some(value_as_timestamp_micros(other)),
        },
    }
}

fn episode_origin_info_from_cols(
    origin: &lbug::Value,
    doc_id: &lbug::Value,
    superseded_at: &lbug::Value,
    group_id: &lbug::Value,
    revision_id: &lbug::Value,
    revision_committed_at: &lbug::Value,
) -> crate::origin::EpisodeOriginInfo {
    crate::origin::EpisodeOriginInfo {
        origin: crate::origin::Origin::from_stored(Some(&value_as_string(origin))),
        doc_id: value_as_optional_string(doc_id),
        superseded_at_us: match superseded_at {
            lbug::Value::Null(_) => None,
            other => Some(value_as_timestamp_micros(other)),
        },
        group_id: value_as_string(group_id),
        // Document mode (issue #785/#883): mirrors `get_episode_supersession`.
        revision_id_present: value_as_optional_string(revision_id).is_some(),
        revision_committed_at_us: match revision_committed_at {
            lbug::Value::Null(_) => None,
            other => Some(value_as_timestamp_micros(other)),
        },
    }
}

fn value_as_optional_i64(v: &lbug::Value) -> Option<i64> {
    match v {
        lbug::Value::Int64(i) => Some(*i),
        lbug::Value::Int32(i) => Some(i64::from(*i)),
        lbug::Value::UInt64(i) => i64::try_from(*i).ok(),
        _ => None,
    }
}

fn value_as_optional_string(v: &lbug::Value) -> Option<String> {
    match v {
        lbug::Value::Null(_) => None,
        lbug::Value::String(s) if s.is_empty() => None,
        other => Some(value_as_string(other)),
    }
}

fn value_as_f64(v: &lbug::Value) -> f64 {
    match v {
        lbug::Value::Double(f) => *f,
        lbug::Value::Float(f) => *f as f64,
        lbug::Value::Int64(i) => *i as f64,
        _ => 0.0,
    }
}

fn value_as_usize(v: &lbug::Value) -> usize {
    match v {
        lbug::Value::Int64(i) => *i as usize,
        lbug::Value::UInt64(i) => *i as usize,
        lbug::Value::Int32(i) => *i as usize,
        lbug::Value::Double(f) => *f as usize,
        _ => 0,
    }
}

/// Reads an `INT64` column as `Option<u64>`, treating `Null` as `None` rather than `0` — the
/// `applied_seq` "unknown" state (issue #353) must stay distinguishable from "nothing applied".
/// A negative value (never written by `set_wal_position`, but not excluded by the `INT64` column
/// type — e.g. a hand-edited or corrupted row) is also treated as `None` rather than wrapping to
/// a huge `u64` via `as` casting, which would otherwise report a nonsensical applied position.
fn value_as_optional_u64(v: &lbug::Value) -> Option<u64> {
    match v {
        lbug::Value::Int64(i) if *i >= 0 => Some(*i as u64),
        lbug::Value::UInt64(i) => Some(*i),
        lbug::Value::Int32(i) if *i >= 0 => Some(*i as u64),
        _ => None,
    }
}

/// Reads a `RETURN count(*)` probe result as `i64`. See
/// `Conn::execute_prepared_returning_count` for the "unexpected shape ⇒ treat as matched"
/// fallback rationale.
fn value_as_match_count(v: &lbug::Value) -> i64 {
    match v {
        lbug::Value::Int64(i) => *i,
        lbug::Value::UInt64(i) => *i as i64,
        lbug::Value::Int32(i) => *i as i64,
        lbug::Value::Double(f) => *f as i64,
        _ => 1,
    }
}

pub(crate) fn value_as_float_array(v: &lbug::Value) -> Vec<f32> {
    match v {
        lbug::Value::Array(_, elems) | lbug::Value::List(_, elems) => elems
            .iter()
            .map(|e| match e {
                lbug::Value::Float(f) => *f,
                lbug::Value::Double(f) => *f as f32,
                _ => 0.0,
            })
            .collect(),
        _ => vec![],
    }
}

pub(crate) fn value_as_str_list(v: &lbug::Value) -> Vec<String> {
    match v {
        lbug::Value::Array(_, elems) | lbug::Value::List(_, elems) => {
            elems.iter().map(value_as_string).collect()
        }
        _ => vec![],
    }
}

fn format_datetime(dt: time::OffsetDateTime) -> String {
    // Format as "YYYY-MM-DD HH:MM:SS" (matches Python graphiti-core wire format)
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        dt.year(),
        dt.month() as u8,
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    )
}

fn format_datetime_iso8601(dt: time::OffsetDateTime) -> String {
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        dt.year(),
        dt.month() as u8,
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    )
}

/// Formats an `OffsetDateTime` as RFC-3339 with exactly 6 fractional-second digits (microseconds).
///
/// Used by the WAL dump path to preserve sub-second precision through dump→wipe→replay cycles.
/// Always emits `YYYY-MM-DDTHH:MM:SS.ffffffZ` — exactly 6 digits — regardless of the
/// nanosecond remainder, so the format is stable and predictable for the replay-time parser.
///
/// Do NOT use this for IPC responses: the Python layer expects the space-format produced by
/// `format_datetime`. This function is dump-path-only.
pub(crate) fn format_datetime_rfc3339_subsecond(dt: time::OffsetDateTime) -> String {
    // Convert to UTC so the hardcoded 'Z' suffix is correct even if dt carries a non-UTC offset.
    let dt = dt.to_offset(time::UtcOffset::UTC);
    // Kuzu stores TIMESTAMP with microsecond precision; truncate nanoseconds.
    let microseconds = dt.microsecond();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}Z",
        dt.year(),
        dt.month() as u8,
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
        microseconds
    )
}

/// Normalizes a timestamp string (RFC-3339 or space-format) to RFC-3339 with microseconds.
///
/// Used by the WAL dump path to ensure that TIMESTAMP columns stored as strings (e.g., a
/// read-back from lbug via `Value::String`) are re-emitted with the same format and precision
/// as columns returned as `Value::Timestamp`. Falls through verbatim if neither format parses.
pub(crate) fn normalize_ts_str_for_dump(s: &str) -> String {
    if let Ok(odt) = time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
    {
        return format_datetime_rfc3339_subsecond(odt);
    }
    const SPACE_FMT: &[time::format_description::FormatItem<'static>] =
        time::macros::format_description!("[year]-[month]-[day] [hour]:[minute]:[second]");
    if let Ok(pdt) = time::PrimitiveDateTime::parse(s, SPACE_FMT) {
        return format_datetime_rfc3339_subsecond(pdt.assume_utc());
    }
    s.to_string()
}

/// Computes the composite key materialized in `Entity.lookup_key` and used by every
/// `get_entity_by_name_ci*` query and write path (issue #221 FR-001/FR-003, extended by issue
/// #615 FR-002): `group_id`, a `\x1f` (unit separator), `kind` verbatim (case-sensitive; a
/// validated kind never contains `\x1f`, see `types::normalize_kind`), a second `\x1f`, and
/// `name` trimmed and lowercased.
///
/// Always computed in Rust — including by `schema::backfill_entity_lookup_keys`'s one-shot
/// migration backfill and replay's `inject_derived_lookup_key` — never via Cypher `lower()`.
/// `str::to_lowercase()` does full Unicode case-folding; there's no guarantee lbug's Cypher
/// `lower()` folds identically for non-ASCII names, so computing the key in exactly one place for
/// every writer (create, update, backfill and replay alike) is what guarantees two equal
/// `(group_id, kind, name)` triples always produce the same key, regardless of which path wrote
/// the row.
///
/// `\x1f` is a non-printable control character vanishingly unlikely to appear in an
/// LLM-extracted entity name or an operator-supplied `group_id`, but this is a collision
/// assumption, not a mechanical guarantee — see ADR-0221. Kinds are the exception: FR-012
/// rejects a `kind` containing it.
pub(crate) fn compute_lookup_key(group_id: &str, kind: &str, name: &str) -> String {
    format!(
        "{group_id}{sep}{kind}{sep}{}",
        name.trim().to_lowercase(),
        sep = crate::types::KEY_SEPARATOR
    )
}

/// ANN-probe oversampling factor when a `kind` predicate is applied after the vector index probe
/// (issue #615): the probe returns its top-`k` nearest rows *before* the predicate runs, so a
/// rare kind would otherwise be crowded out of the candidate pool by nearer rows of other kinds.
const KIND_ANN_OVERSAMPLE: usize = 10;

/// `WHERE` clause shared by the two Episodic passage queries (vector and BM25, issue #789
/// FR-006): an optional group filter (an empty `group_ids` means no filter, as it always has for
/// passage search) and an optional origin filter.
fn episodic_where_clause(
    group_ids: Option<&[&str]>,
    origins: Option<&[crate::origin::Origin]>,
    believed_at_us: Option<i64>,
) -> String {
    let mut preds: Vec<&str> = Vec::new();
    if matches!(group_ids, Some(g) if !g.is_empty()) {
        preds.push("node.group_id IN $gids");
    }
    if origins.is_some() {
        preds.push("coalesce(node.origin, '') IN $origins");
    }
    if believed_at_us.is_some() {
        preds.push(BELIEVED_EPISODE_PREDICATE);
    }
    if preds.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", preds.join(" AND "))
    }
}

/// Believed-at-`$believed_at` test on a `node` `Episodic` row (issue #1054): the Cypher form of
/// [`crate::belief::EpisodeSupersession::live_at`]. Not superseded at or before the instant (a
/// future `superseded_at`, a pending document supersession, is still live — ADR-0707), and not
/// part of a document revision that had not committed by then (ADR-0785).
const BELIEVED_EPISODE_PREDICATE: &str = "(node.superseded_at IS NULL \
     OR node.superseded_at > $believed_at) \
     AND (node.revision_id IS NULL \
          OR (node.revision_committed_at IS NOT NULL \
              AND node.revision_committed_at <= $believed_at))";

/// Binds the `$gids` / `$origins` / `$believed_at` parameters [`episodic_where_clause`] refers to.
fn add_episodic_filter_params(
    params: &mut serde_json::Value,
    group_ids: Option<&[&str]>,
    origins: Option<&[crate::origin::Origin]>,
    believed_at_us: Option<i64>,
) {
    if let Some(gids) = group_ids {
        if !gids.is_empty() {
            params["gids"] = serde_json::json!(gids);
        }
    }
    if let Some(origins) = origins {
        let mut names: Vec<&str> = origins.iter().map(|o| o.as_str()).collect();
        // A never-stamped episode is stored as NULL (or "" after a dump round trip).
        if origins.contains(&crate::origin::Origin::Primary) {
            names.push("");
        }
        params["origins"] = serde_json::json!(names);
    }
    if let Some(us) = believed_at_us {
        params["believed_at"] = serde_json::json!(micros_to_rfc3339_lossy(us));
    }
}

/// `us` microseconds since the epoch as the RFC-3339 string a `TIMESTAMP_PARAM_NAMES` param is
/// typed from.
fn micros_to_rfc3339_lossy(us: i64) -> String {
    micros_to_rfc3339(us).unwrap_or_else(|_| "9999-12-31T23:59:59.000000+00:00".to_string())
}

/// Microseconds since the epoch as the zone-less UTC `YYYY-MM-DD HH:MM:SS` form every
/// passage/episode timestamp on the wire uses (issue #1054), `None` if out of range.
pub fn format_micros_zoneless(us: i64) -> Option<String> {
    time::OffsetDateTime::from_unix_timestamp_nanos(us as i128 * 1_000)
        .ok()
        .map(format_datetime)
}

/// Builds a [`PassageResult`] from a row of the columns
/// `uuid, name, content, source_description, group_id, created_at, valid_at, attributes` at
/// indices 0..=7, with the (coalesced) origin at `origin_idx` followed by `source_file` and
/// `chunk_id` (issue #853) at `origin_idx + 1` and `origin_idx + 2`.
fn passage_from_row(row: &[Value], score: f64, origin_idx: usize) -> PassageResult {
    let origin_col = &row[origin_idx];
    let valid_at = match value_as_optional_timestamp_str(&row[6]) {
        Some(s) if s.is_empty() => None,
        other => other,
    };
    PassageResult {
        uuid: value_as_string(&row[0]),
        name: value_as_string(&row[1]),
        content: value_as_string(&row[2]),
        source_description: value_as_string(&row[3]),
        group_id: value_as_string(&row[4]),
        created_at: value_as_timestamp_str(&row[5]),
        valid_at,
        attributes: value_as_string(&row[7]),
        score,
        origin: crate::origin::Origin::from_stored(Some(&value_as_string(origin_col)))
            .as_str()
            .to_string(),
        similarity: None,
        matched_queries: None,
        rerank_score: None,
        belief: None,
        superseded_at: None,
        superseded_by: None,
        supersession_reason: None,
        source_file: value_as_optional_string(&row[origin_idx + 1]),
        chunk_id: value_as_optional_string(&row[origin_idx + 2]),
        legs: None,
        lexical_score: None,
    }
}

/// `WHERE` clause for the Entity search queries: optional group filter and optional kind filter
/// (issue #615). A NULL `kind` column is the default kind, matching [`value_as_kind`]'s
/// read-side mapping.
fn entity_search_filter(has_groups: bool, has_kind: bool) -> String {
    let mut conds = Vec::new();
    if has_groups {
        conds.push("node.group_id IN $gids");
    }
    if has_kind {
        conds.push(
            "(node.kind = $kind OR ((node.kind IS NULL OR node.kind = '') AND $kind = 'Entity'))",
        );
    }
    if conds.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", conds.join(" AND "))
    }
}

/// Reads an `Entity.kind` column value, mapping NULL/empty (a row written before kinds existed,
/// or replayed from an old WAL, that the backfill has not reached yet) to the default kind so
/// readers never observe a missing kind (issue #615).
pub(crate) fn value_as_kind(v: &lbug::Value) -> String {
    let k = value_as_string(v);
    if k.trim().is_empty() {
        crate::types::DEFAULT_KIND.to_string()
    } else {
        k
    }
}

/// `labels` with `Entity` first (AD-8) and `kind` guaranteed present after it (issue #615
/// FR-001). Idempotent.
pub(crate) fn labels_with_kind(labels: &[String], kind: &str) -> Vec<String> {
    let mut out = enforce_entity_first(labels);
    if !out.iter().any(|l| l == kind) {
        out.push(kind.to_string());
    }
    out
}

/// A row's kind as stored: empty (a hand-built `EntityRow`) means the default kind.
pub(crate) fn normalize_row_kind(kind: &str) -> String {
    if kind.trim().is_empty() {
        crate::types::DEFAULT_KIND.to_string()
    } else {
        kind.trim().to_string()
    }
}

fn enforce_entity_first(labels: &[String]) -> Vec<String> {
    if labels.first().map(String::as_str) == Some("Entity") {
        return labels.to_vec();
    }
    let mut out = vec!["Entity".to_string()];
    for l in labels {
        if l != "Entity" {
            out.push(l.clone());
        }
    }
    out
}

pub(crate) fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let norm_a: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let norm_b: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }
    dot / (norm_a * norm_b)
}

#[cfg(test)]
mod relates_to_merge_repro {
    use super::*;
    use tempfile::TempDir;

    fn open_db() -> (TempDir, Db) {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        (dir, db)
    }

    /// Applies the replay-time legacy normalization (`strip_vecf32` + bulk-`SET` expansion) the
    /// way `WalReplayer` does before `prepare()`, so these tests feed `prepare()` the exact
    /// template the replay would.
    fn normalize(raw: &str) -> String {
        let n = crate::legacy_wal::strip_vecf32(raw);
        let (n, _p) = crate::legacy_wal::expand_bulk_property_set(&n, serde_json::json!({}));
        n
    }

    /// Regression for the MENTIONS schema gap. graphiti's MENTIONS edge carries `uuid` and
    /// `created_at` on the relationship, but liminis-graph's MENTIONS rel table previously
    /// declared only `group_id`. As a result this WAL statement failed to `prepare()` with
    /// `Binder exception: Cannot find property uuid for r`, and the batched replay then
    /// classified *every* MENTIONS mutation sharing the template as failed — silently dropping
    /// the entire episode→entity mention layer. With `uuid`/`created_at` added it must prepare.
    #[test]
    fn mentions_edge_merge_prepares_against_real_schema() {
        let (_dir, db) = open_db();
        let conn = db.connect().unwrap();
        conn.init_schema(768).unwrap();
        let cypher = "MATCH (src:Episodic {uuid: $src_uuid}) \
             MATCH (dst:Entity {uuid: $dst_uuid}) \
             MERGE (src)-[r:MENTIONS {uuid: $uuid}]->(dst) \
             SET r.group_id = $group_id, r.created_at = $created_at";
        let res = conn.prepare(&normalize(cypher));
        assert!(
            res.is_ok(),
            "MENTIONS edge MERGE must prepare after the schema fix; got: {:?}",
            res.err()
        );
    }

    /// Guard: the reified-edge (`RelatesToNode_`) two-hop MERGE — the dominant edge write —
    /// must `prepare()` against the real schema after `strip_vecf32` normalization. Uses the
    /// exact WAL shape (two `SET` clauses + a `vecf32(...)` embedding wrapper).
    #[test]
    fn relates_to_two_hop_merge_prepares_against_real_schema() {
        let (_dir, db) = open_db();
        let conn = db.connect().unwrap();
        conn.init_schema(768).unwrap();
        let cypher = "MATCH (src:Entity {uuid: $src_uuid}) \
             MATCH (dst:Entity {uuid: $dst_uuid}) \
             MERGE (src)-[:RELATES_TO]->(r:RelatesToNode_ {uuid: $uuid})-[:RELATES_TO]->(dst) \
             SET r.name = $name, r.fact = $fact, r.group_id = $group_id, r.episodes = $episodes, \
             r.created_at = $created_at, r.valid_at = $valid_at \
             SET r.fact_embedding = vecf32($fact_embedding)";
        let res = conn.prepare(&normalize(cypher));
        assert!(
            res.is_ok(),
            "reified-edge two-hop MERGE must prepare against the real schema; got: {:?}",
            res.err()
        );
    }

    /// Regression for the missing community/saga stub tables. graphiti's bulk edge-delete lists
    /// multiple rel types incl. HAS_MEMBER; before the stubs the missing HAS_MEMBER table made the
    /// whole multi-type pattern fail to prepare (`Table HAS_MEMBER does not exist`), silently
    /// skipping the MENTIONS/RELATES_TO deletes too. With the stub tables present it must prepare.
    #[test]
    fn multi_type_edge_delete_prepares_with_stub_tables() {
        let (_dir, db) = open_db();
        let conn = db.connect().unwrap();
        conn.init_schema(768).unwrap();
        let cypher =
            "MATCH (n)-[e:MENTIONS|RELATES_TO|HAS_MEMBER]->(m) WHERE e.uuid IN $uuids DELETE e";
        let res = conn.prepare(cypher);
        assert!(
            res.is_ok(),
            "multi-type edge DELETE must prepare with stub tables present; got: {:?}",
            res.err()
        );
    }
}

#[cfg(test)]
mod fts_missing_index_tests {
    use super::*;
    use tempfile::TempDir;

    /// Regression: lbug 0.17 returns a "Binder exception: ... doesn't have an index with name"
    /// error for both HNSW *and* FTS missing indexes. is_missing_index_error already matches
    /// both cases — this test guards against future lbug versions changing the error text for FTS.
    #[test]
    fn fts_missing_index_error_matches_binder_exception() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("fts_probe.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();
        crate::schema::drop_fts_indexes(&conn);
        conn.insert_entity(&crate::EntityRow {
            uuid: "fts-probe-1".to_string(),
            name: "FtsProbeEntity".to_string(),
            group_id: "g".to_string(),
            labels: vec![],
            created_at: "2026-01-01 00:00:00".to_string(),
            name_embedding: vec![0.0f32; 4],
            summary: "probe".to_string(),
            attributes: "{}".to_string(),
            ..Default::default()
        })
        .unwrap();
        let err = conn
            .fts_search_entities("probe", Some(&["g"]), 5)
            .expect_err("should fail with missing FTS index");
        let msg = err.to_string();
        assert!(
            msg.contains("Binder exception:") && msg.contains("doesn't have an index with name"),
            "FTS missing-index error must match the same pattern as HNSW — got: {msg}"
        );
    }
}

#[cfg(test)]
mod lookup_key_index_ddl_tests {
    use super::*;
    use tempfile::TempDir;

    /// Regression guard for issue #221: `create_entity_lookup_key_index` must be idempotent —
    /// a repeat `CREATE ART INDEX` on an already-indexed column must be caught by
    /// `is_already_exists_error`, not propagate as a genuine failure. This is the empirical
    /// verification the Plan stage flagged as unconfirmed (only `CREATE_VECTOR_INDEX`/
    /// `CREATE_FTS_INDEX`'s conflict wording had been checked against `is_already_exists_error`
    /// before this issue).
    #[test]
    fn double_create_is_idempotent() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();

        assert!(conn.create_entity_lookup_key_index().is_ok());
        assert!(
            conn.create_entity_lookup_key_index().is_ok(),
            "a second CREATE ART INDEX call must be swallowed as already-exists, not fail"
        );
    }

    /// Issue #291: `create_episodic_lookup_indexes` (two ART indexes) is idempotent too.
    #[test]
    fn episodic_lookup_indexes_double_create_is_idempotent() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();

        assert!(conn.create_episodic_lookup_indexes().is_ok());
        assert!(
            conn.create_episodic_lookup_indexes().is_ok(),
            "a second CREATE ART INDEX call must be swallowed as already-exists, not fail"
        );
    }

    /// A genuine failure (missing column) must still propagate, not be silently swallowed as
    /// already-exists — mirrors `create_fts_indexes_tests::missing_table_returns_genuine_error`.
    #[test]
    fn missing_column_returns_genuine_error() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        // No init_schema() — Entity doesn't exist at all, so lookup_key can't either.
        let err = conn
            .create_entity_lookup_key_index()
            .expect_err("must fail when Entity/lookup_key doesn't exist");
        assert!(
            !crate::error::is_already_exists_error(&err),
            "missing-column error must not be misclassified as already-exists: {err}"
        );
    }
}

#[cfg(test)]
mod missing_table_error_tests {
    use super::*;
    use tempfile::TempDir;

    /// Regression guard for issue #325: `count_nodes` against a label whose table doesn't exist
    /// (schema never initialized) must classify as `is_missing_table_error`, and must not be
    /// misclassified as either of the other two `Binder exception:` classifiers.
    #[test]
    fn missing_table_error_matches_binder_exception() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("missing_table_probe.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        // No init_schema() — the Entity table doesn't exist.
        let err = conn
            .count_nodes("Entity")
            .expect_err("should fail with missing table");
        let msg = err.to_string();
        assert!(
            msg.contains("Binder exception:") && msg.contains("does not exist"),
            "missing-table error must match the expected binder exception pattern — got: {msg}"
        );
        assert!(
            crate::error::is_missing_table_error(&err),
            "is_missing_table_error must classify a genuine missing-table error: {msg}"
        );
        assert!(
            !crate::error::is_missing_index_error(&err),
            "missing-table error must not be misclassified as missing-index: {msg}"
        );
        assert!(
            !crate::error::is_already_exists_error(&err),
            "missing-table error must not be misclassified as already-exists: {msg}"
        );
    }

    /// The other two `Binder exception:` classifiers must not misclassify their own errors as
    /// missing-table, keeping all three variants textually disjoint.
    #[test]
    fn missing_index_error_is_not_misclassified_as_missing_table() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("fts_vs_table_probe.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();
        crate::schema::drop_fts_indexes(&conn);
        conn.insert_entity(&crate::EntityRow {
            uuid: "missing-table-probe-1".to_string(),
            name: "MissingTableProbeEntity".to_string(),
            group_id: "g".to_string(),
            labels: vec![],
            created_at: "2026-01-01 00:00:00".to_string(),
            name_embedding: vec![0.0f32; 4],
            summary: "probe".to_string(),
            attributes: "{}".to_string(),
            ..Default::default()
        })
        .unwrap();
        let err = conn
            .fts_search_entities("probe", Some(&["g"]), 5)
            .expect_err("should fail with missing FTS index");
        assert!(
            !crate::error::is_missing_table_error(&err),
            "missing-index error must not be misclassified as missing-table: {err}"
        );
    }
}

#[cfg(test)]
mod create_vector_indexes_tests {
    use super::*;
    use tempfile::TempDir;

    /// Regression guard for issue #192: `create_vector_indexes` must stay idempotent — a second
    /// back-to-back call (e.g. a repeat `knowledge_build_indices`, or the post-reload build
    /// following `init_schema`'s own index creation) must swallow the "already exists" error
    /// and return `Ok(())`, not propagate it as a genuine failure.
    #[test]
    fn double_create_is_idempotent() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();

        // init_schema already created the indexes once; call again explicitly twice more.
        assert!(conn.create_vector_indexes().is_ok());
        assert!(conn.create_vector_indexes().is_ok());
    }

    /// Regression guard for issue #192: a genuine failure (target table missing) must propagate
    /// as `Err`, not be silently swallowed as "already exists". Before the fix,
    /// `create_vector_indexes` blanket-suppressed every error and always returned `Ok(())`.
    #[test]
    fn missing_table_returns_genuine_error() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        // No init_schema() — Entity/Episodic/RelatesToNode_ tables don't exist.
        let err = conn
            .create_vector_indexes()
            .expect_err("must fail when target tables don't exist");
        assert!(
            !crate::error::is_already_exists_error(&err),
            "missing-table error must not be misclassified as already-exists: {err}"
        );
    }
}

#[cfg(test)]
mod exec_transaction_control_tests {
    use super::*;
    use tempfile::TempDir;

    /// `exec_transaction_control` must not accumulate into `executed_mutations` — that buffer is
    /// drained for live-write WAL logging, and a replay connection's transaction-control calls
    /// (BEGIN/COMMIT/ROLLBACK, one pair per flushed batch) must not grow it unboundedly over a
    /// multi-hour replay (issue #240, User Story 4).
    #[test]
    fn does_not_accumulate_in_executed_mutations() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();
        conn.drain_mutations(); // discard init_schema's own recorded DDL

        for _ in 0..5 {
            conn.exec_transaction_control("BEGIN TRANSACTION").unwrap();
            conn.exec_transaction_control("COMMIT").unwrap();
        }

        assert!(
            conn.drain_mutations().is_empty(),
            "exec_transaction_control must never record into executed_mutations"
        );
    }

    /// A statement executed inside the open transaction still records normally via
    /// `exec_params`/`raw_query` — only the transaction-control calls themselves are exempt.
    #[test]
    fn does_not_suppress_recording_of_statements_inside_the_transaction() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();
        conn.drain_mutations(); // discard init_schema's own recorded DDL

        conn.exec_transaction_control("BEGIN TRANSACTION").unwrap();
        conn.raw_query("CREATE (:Episodic {uuid: 'txn-record-probe', name: 'n', group_id: 'g', created_at: timestamp('2026-01-01'), source: 'text', source_description: '', content: 'c', valid_at: timestamp('2026-01-01')})").unwrap();
        conn.exec_transaction_control("COMMIT").unwrap();

        assert_eq!(
            conn.drain_mutations().len(),
            1,
            "the one statement executed between BEGIN and COMMIT must still be recorded"
        );
    }
}

#[cfg(test)]
mod validate_and_normalize_valid_at_tests {
    use super::*;

    /// RFC-3339 input round-trips to RFC-3339 (issue #379 FR-022).
    #[test]
    fn accepts_rfc3339() {
        let out = validate_and_normalize_valid_at("2026-06-24T10:00:00Z").unwrap();
        assert!(out.starts_with("2026-06-24T10:00:00"));
    }

    /// lbug's space-delimited read-back format is also accepted and normalized to RFC-3339.
    #[test]
    fn accepts_space_format() {
        let out = validate_and_normalize_valid_at("2026-06-24 10:00:00").unwrap();
        assert!(
            out.starts_with("2026-06-24T10:00:00"),
            "expected RFC-3339 output, got {out}"
        );
    }

    /// An unparseable value must fail cleanly (issue #379 FR-022's Binder-exception hazard),
    /// not be passed through to `exec_params` unvalidated.
    #[test]
    fn rejects_unparseable_value() {
        let err = validate_and_normalize_valid_at("not-a-timestamp")
            .expect_err("must reject an unparseable valid_at");
        assert!(matches!(err, Error::Ipc(_)));
    }
}

#[cfg(test)]
mod applied_seq_tests {
    use super::*;
    use tempfile::TempDir;

    /// Absent row (fresh DB, never written) must read back as `None`, not `0` — the "unknown"
    /// state (issue #353, FR-008) must stay distinguishable from "nothing applied".
    #[test]
    fn get_applied_seq_is_none_when_row_absent() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();

        let pos = conn.get_wal_position("liminis").unwrap();
        assert_eq!(pos.applied_seq, None);
        assert_eq!(pos.generation, None);
    }

    /// Basic write/read round-trip.
    #[test]
    fn set_then_get_round_trips() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();

        conn.set_wal_position("liminis", 41, None, None).unwrap();

        assert_eq!(
            conn.get_wal_position("liminis").unwrap().applied_seq,
            Some(41)
        );
    }

    /// `set_wal_position` MERGEs onto that group's row rather than inserting a duplicate —
    /// repeated writes (the normal case, once per chunk) must overwrite, not accumulate.
    #[test]
    fn set_applied_seq_overwrites_existing_value() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();

        conn.set_wal_position("liminis", 5, None, None).unwrap();
        conn.set_wal_position("liminis", 12, None, None).unwrap();

        assert_eq!(
            conn.get_wal_position("liminis").unwrap().applied_seq,
            Some(12)
        );
        assert_eq!(
            conn.count_nodes("WalPosition").unwrap(),
            1,
            "MERGE must not create a second WalPosition row"
        );
    }

    fn ident(model: &str, dim: i64, prefix: &str) -> crate::embedding_cache::EmbeddingIdentity {
        crate::embedding_cache::EmbeddingIdentity {
            model: model.to_string(),
            dim,
            doc_prefix: prefix.to_string(),
        }
    }

    /// #790 FR-008: the document prefix round-trips through the WalPosition row.
    #[test]
    fn wal_position_round_trips_doc_prefix() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();

        conn.set_wal_position("g", 1, None, Some(&ident("m", 4, "search_document: ")))
            .unwrap();
        let rec = conn.get_wal_position("g").unwrap();
        assert_eq!(rec.embedding_model.as_deref(), Some("m"));
        assert_eq!(rec.embedding_dim, Some(4));
        assert_eq!(
            rec.embedding_doc_prefix.as_deref(),
            Some("search_document: ")
        );

        // Explicit-clear semantics: None identity clears the prefix too.
        conn.set_wal_position("g", 2, None, None).unwrap();
        assert_eq!(
            conn.get_wal_position("g").unwrap().embedding_doc_prefix,
            None
        );
    }

    /// A legacy `WalPosition` table without `embedding_doc_prefix` (reached by a path that bypasses
    /// the open-time migration) self-heals on first use instead of failing every position read.
    #[test]
    fn wal_position_self_heals_a_pre_790_schema() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.raw_query(
            "CREATE NODE TABLE WalPosition (id STRING PRIMARY KEY, applied_seq INT64, \
             generation STRING, embedding_model STRING, embedding_dim INT64)",
        )
        .unwrap();
        // Read on the legacy schema works (adds the column), and a write then round-trips.
        assert_eq!(
            conn.get_wal_position("g").unwrap(),
            WalPositionRecord::default()
        );
        conn.set_wal_position("g", 3, None, Some(&ident("m", 4, "p: ")))
            .unwrap();
        let rec = conn.get_wal_position("g").unwrap();
        assert_eq!(rec.applied_seq, Some(3));
        assert_eq!(rec.embedding_doc_prefix.as_deref(), Some("p: "));
    }

    /// #790 SC-004: a live write must not silently re-stamp a recorded, different document
    /// prefix; a rebuild (plain `set_wal_position`) is what claims the new prefix.
    #[test]
    fn live_stamp_preserves_a_differing_recorded_doc_prefix() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();

        // Recorded under profile `none` (empty prefix).
        conn.set_wal_position("g", 1, None, Some(&ident("m", 4, "")))
            .unwrap();
        // Process now runs nomic-v1.5; an ordinary write advances the position.
        let running = ident("m", 4, "search_document: ");
        conn.set_wal_position_live("g", 2, None, &running).unwrap();
        let rec = conn.get_wal_position("g").unwrap();
        assert_eq!(
            rec.applied_seq,
            Some(2),
            "the position itself still advances"
        );
        // (An empty string reads back as `None` via `value_as_optional_string`; both mean "".)
        assert_eq!(
            rec.embedding_doc_prefix.as_deref().unwrap_or(""),
            "",
            "recorded (old) prefix must survive a live write so the mismatch stays surfaced"
        );
        // A rebuild stamps the running identity and clears the mismatch.
        conn.set_wal_position("g", 3, None, Some(&running)).unwrap();
        assert_eq!(
            conn.get_wal_position("g")
                .unwrap()
                .embedding_doc_prefix
                .as_deref(),
            Some("search_document: ")
        );
    }

    /// #790 SC-004 (unknown-identity case): a row with applied content but no recorded identity
    /// (pre-#440, or cleared by a replay with a failed recompute) must not have a non-empty
    /// document prefix claimed by an ordinary write — its vectors were produced unprefixed.
    #[test]
    fn live_stamp_does_not_claim_a_prefix_over_unknown_applied_content() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();
        let running = ident("m", 4, "search_document: ");
        let prefix_of = |g: &str| {
            conn.get_wal_position(g)
                .unwrap()
                .embedding_doc_prefix
                .unwrap_or_default()
        };

        // Content applied, identity cleared (`None`): the stamp records the model/dim but keeps
        // the prefix empty, so status against the running prefix is a mismatch.
        conn.set_wal_position("cleared", 5, None, None).unwrap();
        conn.set_wal_position_live("cleared", 6, None, &running)
            .unwrap();
        let rec = conn.get_wal_position("cleared").unwrap();
        assert_eq!(rec.applied_seq, Some(6));
        assert_eq!(rec.embedding_model.as_deref(), Some("m"));
        assert_eq!(prefix_of("cleared"), "");

        // Nothing applied (reset to 0): no vectors to protect, so the prefix is claimed.
        conn.set_wal_position("reset", 0, None, None).unwrap();
        conn.set_wal_position_live("reset", 1, None, &running)
            .unwrap();
        assert_eq!(prefix_of("reset"), "search_document: ");

        // Empty running prefix over an unknown row: unchanged behaviour.
        conn.set_wal_position("cleared2", 5, None, None).unwrap();
        conn.set_wal_position_live("cleared2", 6, None, &ident("m", 4, ""))
            .unwrap();
        assert_eq!(prefix_of("cleared2"), "");
    }

    /// Live stamping is unchanged when nothing is recorded yet, when the prefix already matches,
    /// and treats a NULL (pre-#790) recorded prefix as empty.
    #[test]
    fn live_stamp_stamps_normally_when_no_conflict() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();

        // Fresh group: no recorded identity -> stamp the running one.
        let running = ident("m", 4, "search_document: ");
        conn.set_wal_position_live("fresh", 1, None, &running)
            .unwrap();
        assert_eq!(
            conn.get_wal_position("fresh")
                .unwrap()
                .embedding_doc_prefix
                .as_deref(),
            Some("search_document: ")
        );

        // Pre-#790 row: model/dim recorded, prefix NULL (simulated via raw SET), running `none`.
        conn.set_wal_position("legacy", 1, None, Some(&ident("m", 4, "")))
            .unwrap();
        conn.raw_query("MATCH (w:WalPosition {id: 'legacy'}) SET w.embedding_doc_prefix = NULL")
            .unwrap();
        conn.set_wal_position_live("legacy", 2, None, &ident("m", 4, ""))
            .unwrap();
        assert_eq!(
            conn.get_wal_position("legacy")
                .unwrap()
                .embedding_doc_prefix
                .as_deref()
                .unwrap_or(""),
            ""
        );
        // A model change still restamps (best-effort marker behaviour is unchanged).
        conn.set_wal_position_live("legacy", 3, None, &ident("other", 4, ""))
            .unwrap();
        assert_eq!(
            conn.get_wal_position("legacy")
                .unwrap()
                .embedding_model
                .as_deref(),
            Some("other")
        );
    }

    /// An explicit reset to `0` (FR-005: `knowledge_clear_all` / fresh rebuild) must read back
    /// as `Some(0)`, distinct from row-absence (`None`) — "known, nothing applied" vs. "unknown".
    #[test]
    fn set_applied_seq_zero_is_distinct_from_absent() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();

        conn.set_wal_position("liminis", 0, None, None).unwrap();

        assert_eq!(
            conn.get_wal_position("liminis").unwrap().applied_seq,
            Some(0)
        );
    }

    /// `get_wal_position`/`set_wal_position` must not themselves become a WAL line — using
    /// `raw_query`/`exec_params` here would make the position immediately stale by the write
    /// that just recorded it.
    #[test]
    fn set_applied_seq_does_not_record_into_executed_mutations() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();
        conn.drain_mutations(); // discard init_schema's own recorded DDL

        conn.set_wal_position("liminis", 7, None, None).unwrap();

        assert!(
            conn.drain_mutations().is_empty(),
            "set_wal_position must never record into executed_mutations"
        );
    }

    /// Two different `group_id`s must produce two independent `WalPosition` rows: writing one
    /// group's position must never be visible from, or overwrite, another group's row (issue
    /// #378 FR-002/FR-008 — SC-003 groundwork).
    #[test]
    fn different_groups_have_independent_applied_seq_rows() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();

        conn.set_wal_position("group-a", 10, None, None).unwrap();
        conn.set_wal_position("group-b", 0, None, None).unwrap();

        assert_eq!(
            conn.get_wal_position("group-a").unwrap().applied_seq,
            Some(10)
        );
        assert_eq!(
            conn.get_wal_position("group-b").unwrap().applied_seq,
            Some(0),
            "group-b's own Some(0) must not be shadowed by group-a's higher seq"
        );
        assert_eq!(
            conn.get_wal_position("group-c").unwrap().applied_seq,
            None,
            "a third, never-written group must still report unknown, not either sibling's value"
        );
        assert_eq!(
            conn.count_nodes("WalPosition").unwrap(),
            2,
            "each group must own exactly one WalPosition row"
        );

        // Advancing group-a must not disturb group-b's row (SC-002/SC-003 groundwork).
        conn.set_wal_position("group-a", 25, None, None).unwrap();
        assert_eq!(
            conn.get_wal_position("group-b").unwrap().applied_seq,
            Some(0)
        );
    }

    /// issue #387 (FR-004): the generation persisted alongside `applied_seq` must round-trip
    /// exactly, and a later write with a different generation must overwrite the prior one — the
    /// same single-row MERGE semantics `applied_seq` itself already has, extended to the new
    /// column.
    #[test]
    fn generation_round_trips_and_overwrites_with_applied_seq() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();

        conn.set_wal_position("liminis", 5, Some("gen-a"), None)
            .unwrap();
        let pos = conn.get_wal_position("liminis").unwrap();
        assert_eq!(pos.applied_seq, Some(5));
        assert_eq!(pos.generation.as_deref(), Some("gen-a"));

        conn.set_wal_position("liminis", 9, Some("gen-b"), None)
            .unwrap();
        let pos = conn.get_wal_position("liminis").unwrap();
        assert_eq!(pos.applied_seq, Some(9));
        assert_eq!(
            pos.generation.as_deref(),
            Some("gen-b"),
            "a later write must overwrite the prior generation, not accumulate or ignore it"
        );
    }

    /// Writing `generation: None` over a row that previously had `Some` must clear it, not leave
    /// the prior value orphaned — `set_wal_position` always writes both fields together.
    #[test]
    fn generation_none_write_clears_a_previously_recorded_value() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();

        conn.set_wal_position("liminis", 5, Some("gen-a"), None)
            .unwrap();
        conn.set_wal_position("liminis", 6, None, None).unwrap();

        let pos = conn.get_wal_position("liminis").unwrap();
        assert_eq!(pos.applied_seq, Some(6));
        assert_eq!(pos.generation, None);
    }

    /// Two different groups' generations must be independent, matching `applied_seq`'s existing
    /// per-group isolation (SC-008 groundwork).
    #[test]
    fn different_groups_have_independent_generations() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();

        conn.set_wal_position("group-a", 10, Some("gen-a"), None)
            .unwrap();
        conn.set_wal_position("group-b", 10, Some("gen-b"), None)
            .unwrap();

        assert_eq!(
            conn.get_wal_position("group-a")
                .unwrap()
                .generation
                .as_deref(),
            Some("gen-a")
        );
        assert_eq!(
            conn.get_wal_position("group-b")
                .unwrap()
                .generation
                .as_deref(),
            Some("gen-b")
        );
    }

    /// A genuine pre-378 database's `WalPosition {id: 'singleton'}` row (simulated here by
    /// writing under the literal "singleton" id, exactly as pre-378 `set_applied_seq` did) must
    /// be carried forward to the default group's own row, and the legacy row removed — otherwise
    /// an upgraded binary's `get_wal_position("liminis")` finds nothing and a known position
    /// silently degrades to "unknown" (issue #378 FR-001/FR-009).
    #[test]
    fn migrate_legacy_singleton_wal_position_carries_value_forward_and_removes_legacy_row() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();

        conn.set_wal_position("singleton", 41, None, None).unwrap();

        conn.migrate_legacy_singleton_wal_position("liminis")
            .unwrap();

        assert_eq!(
            conn.get_wal_position("liminis").unwrap().applied_seq,
            Some(41),
            "the legacy position must be visible under the default group's own id post-migration"
        );
        assert_eq!(
            conn.get_wal_position("singleton").unwrap().applied_seq,
            None,
            "the legacy row itself must be gone, not merely superseded"
        );
        assert_eq!(
            conn.count_nodes("WalPosition").unwrap(),
            1,
            "migration must not leave both the old and new rows behind"
        );
    }

    /// A fresh install (no legacy row) is a no-op — nothing to carry forward, and no spurious
    /// `liminis` row is created where none was requested.
    #[test]
    fn migrate_legacy_singleton_wal_position_is_noop_when_no_legacy_row() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();

        conn.migrate_legacy_singleton_wal_position("liminis")
            .unwrap();

        assert_eq!(conn.get_wal_position("liminis").unwrap().applied_seq, None);
        assert_eq!(conn.count_nodes("WalPosition").unwrap(), 0);
    }

    /// If the default group's own row already exists (e.g. a write already landed under the new
    /// key before migration ran), the legacy row must not overwrite it — it is simply discarded
    /// as stale leftover, never blended with or preferred over the current value.
    #[test]
    fn migrate_legacy_singleton_wal_position_does_not_overwrite_existing_group_row() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();

        conn.set_wal_position("singleton", 5, None, None).unwrap();
        conn.set_wal_position("liminis", 99, None, None).unwrap();

        conn.migrate_legacy_singleton_wal_position("liminis")
            .unwrap();

        assert_eq!(
            conn.get_wal_position("liminis").unwrap().applied_seq,
            Some(99),
            "an already-present group row must win over the stale legacy value"
        );
        assert_eq!(
            conn.get_wal_position("singleton").unwrap().applied_seq,
            None
        );
    }

    /// A second call (e.g. a subsequent boot) after the legacy row has already been migrated
    /// away must be a harmless no-op, not an error.
    #[test]
    fn migrate_legacy_singleton_wal_position_is_idempotent_on_second_call() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();

        conn.set_wal_position("singleton", 7, None, None).unwrap();
        conn.migrate_legacy_singleton_wal_position("liminis")
            .unwrap();
        conn.migrate_legacy_singleton_wal_position("liminis")
            .unwrap();

        assert_eq!(
            conn.get_wal_position("liminis").unwrap().applied_seq,
            Some(7)
        );
        assert_eq!(conn.count_nodes("WalPosition").unwrap(), 1);
    }
}

/// Pins lbug engine behavior (originally verified against 0.17.0's vendored C++ source, not
/// documented in the Rust crate's own API surface or exercised by its own test suite — see issue
/// #240's Research findings) that the replay transaction-boundary design in
/// `replay.rs::flush_batch` depends on. If a future lbug version changes either behavior pinned
/// here, these tests must fail loudly rather than let `flush_batch`'s assumptions silently go
/// stale. They did exactly their job as a no-op on the 0.17.0 → 0.19.1 bump (#398): both
/// behaviors still hold, which is why the assertions below are unchanged.
#[cfg(test)]
mod lbug_transaction_semantics_pinning_tests {
    use super::*;
    use tempfile::TempDir;

    fn open_db_with_schema() -> (TempDir, Db) {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        {
            let conn = db.connect().unwrap();
            conn.init_schema(4).unwrap();
        }
        (dir, db)
    }

    /// A statement that throws an execute-time exception inside an open explicit transaction
    /// rolls back EVERY statement already applied earlier in that same transaction — not just
    /// the failing one — and the engine has already cleared its transaction state by the time
    /// the exception is caught, so a subsequent explicit `ROLLBACK` then itself errors ("no
    /// active transaction"). This is the constraint `flush_batch` is built around: once `BEGIN`
    /// has been issued, a per-row execute failure must NOT be followed by an explicit `ROLLBACK`
    /// call.
    #[test]
    fn execute_exception_rolls_back_whole_transaction_and_leaves_no_active_transaction() {
        let (_dir, db) = open_db_with_schema();
        let conn = db.connect().unwrap();

        conn.insert_entity(&crate::EntityRow {
            uuid: "pin-rollback-target".to_string(),
            name: "N".to_string(),
            group_id: "g".to_string(),
            labels: vec![],
            created_at: "2026-01-01 00:00:00".to_string(),
            name_embedding: vec![0.0f32; 4],
            summary: "initial".to_string(),
            attributes: "{}".to_string(),
            ..Default::default()
        })
        .unwrap();

        conn.exec_transaction_control("BEGIN TRANSACTION").unwrap();

        // A statement that succeeds earlier in the transaction.
        conn.raw_query(
            "CREATE (:Episodic {uuid: 'pin-rollback-episode', name: 'n', group_id: 'g', \
             created_at: timestamp('2026-01-01'), source: 'text', source_description: '', \
             content: 'c', valid_at: timestamp('2026-01-01')})",
        )
        .unwrap();

        // "bad_val" is not in TIMESTAMP_PARAM_NAMES, so it binds as a plain string; assigning it
        // into the TIMESTAMP `created_at` column fails at execute() — a genuine exception, not a
        // zero-row no-op.
        let exec_err = conn
            .exec_params(
                "MATCH (n:Entity {uuid: $uuid}) SET n.created_at = $bad_val",
                serde_json::json!({"uuid": "pin-rollback-target", "bad_val": "not-a-real-timestamp"}),
            )
            .expect_err("type-mismatched SET must fail at execute time");
        eprintln!("(expected) execute exception: {exec_err}");

        // The engine has already rolled back and cleared its transaction state — an explicit
        // ROLLBACK at this point must itself error.
        let rollback_err = conn
            .exec_transaction_control("ROLLBACK")
            .expect_err("ROLLBACK after an engine auto-rollback must error");
        assert!(
            rollback_err
                .to_string()
                .to_lowercase()
                .contains("active transaction"),
            "expected a 'no active transaction' style error, got: {rollback_err}"
        );

        // The earlier-successful CREATE inside the same transaction must also have been rolled
        // back — not just the failing SET.
        let rows = conn
            .query_params(
                "MATCH (ep:Episodic {uuid: $uuid}) RETURN ep.uuid",
                serde_json::json!({"uuid": "pin-rollback-episode"}),
            )
            .unwrap();
        assert!(
            rows.is_empty(),
            "the earlier CREATE in the same transaction must have been rolled back too"
        );
    }

    /// A `PreparedStatement` prepared once outside any transaction continues to execute
    /// correctly when invoked inside two separate, later `BEGIN`/`COMMIT` transactions — this is
    /// what makes `flush_batch`'s cross-flush `PreparedCache` (issue #238/ADR-0045) safe to keep
    /// using unmodified once each flush wraps its row loop in an explicit transaction.
    #[test]
    fn prepared_statement_reused_safely_across_separate_transactions() {
        let (_dir, db) = open_db_with_schema();
        let conn = db.connect().unwrap();

        let mut prepared = conn
            .prepare(
                "CREATE (:Episodic {uuid: $uuid, name: 'n', group_id: 'g', \
                 created_at: timestamp('2026-01-01'), source: 'text', source_description: '', \
                 content: 'c', valid_at: timestamp('2026-01-01')})",
            )
            .unwrap();

        conn.exec_transaction_control("BEGIN TRANSACTION").unwrap();
        conn.execute_prepared(&mut prepared, &serde_json::json!({"uuid": "cross-txn-a"}))
            .unwrap();
        conn.exec_transaction_control("COMMIT").unwrap();

        conn.exec_transaction_control("BEGIN TRANSACTION").unwrap();
        conn.execute_prepared(&mut prepared, &serde_json::json!({"uuid": "cross-txn-b"}))
            .unwrap();
        conn.exec_transaction_control("COMMIT").unwrap();

        for uuid in ["cross-txn-a", "cross-txn-b"] {
            let rows = conn
                .query_params(
                    "MATCH (ep:Episodic {uuid: $uuid}) RETURN ep.uuid",
                    serde_json::json!({"uuid": uuid}),
                )
                .unwrap();
            assert_eq!(
                rows.len(),
                1,
                "node {uuid} must exist — the reused prepared statement must have executed \
                 correctly in both transactions"
            );
        }
    }
}

// ── FR-009: unit tests for json_value_for_param and json_to_value ─────────────
#[cfg(test)]
mod coerce_unit_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rfc3339_timestamp_param_coerced_to_value_timestamp() {
        let v = json_value_for_param("created_at", &json!("2024-01-15T10:30:00Z"));
        assert!(
            matches!(v, Value::Timestamp(_)),
            "RFC-3339 created_at must yield Value::Timestamp, got: {v:?}"
        );
    }

    #[test]
    fn space_format_timestamp_param_coerced_to_value_timestamp() {
        let v = json_value_for_param("created_at", &json!("2024-01-15 10:30:00"));
        assert!(
            matches!(v, Value::Timestamp(_)),
            "space-format created_at must yield Value::Timestamp, got: {v:?}"
        );
    }

    #[test]
    fn rfc3339_string_in_non_timestamp_column_stays_string() {
        let v = json_value_for_param("name", &json!("2024-01-15T10:30:00Z"));
        assert!(
            matches!(v, Value::String(_)),
            "datetime-looking string in 'name' column must stay Value::String, got: {v:?}"
        );
    }

    #[test]
    fn float_array_becomes_double_list() {
        let v = json_to_value(&json!([0.1, 0.2, 0.3]));
        match &v {
            Value::List(lt, elems) => {
                assert_eq!(
                    *lt,
                    LogicalType::Double,
                    "float array must use Double child type"
                );
                assert_eq!(elems.len(), 3, "element count must match");
                assert!(
                    matches!(elems[0], Value::Double(_)),
                    "elements must be Value::Double"
                );
            }
            other => panic!("expected Value::List, got: {other:?}"),
        }
    }

    #[test]
    fn null_becomes_value_null_any() {
        let v = json_to_value(&json!(null));
        assert!(
            matches!(v, Value::Null(LogicalType::Any)),
            "json null must yield Value::Null(Any), got: {v:?}"
        );
    }

    #[test]
    fn apostrophe_string_binds_verbatim() {
        let v = json_to_value(&json!("O'Brien"));
        match v {
            Value::String(s) => assert_eq!(s, "O'Brien", "apostrophe must be preserved verbatim"),
            other => panic!("expected Value::String, got: {other:?}"),
        }
    }

    #[test]
    fn integer_becomes_int64() {
        let v = json_to_value(&json!(42));
        assert!(
            matches!(v, Value::Int64(42)),
            "integer 42 must yield Value::Int64(42), got: {v:?}"
        );
    }

    #[test]
    fn bool_becomes_value_bool() {
        let v_true = json_to_value(&json!(true));
        let v_false = json_to_value(&json!(false));
        assert!(
            matches!(v_true, Value::Bool(true)),
            "true must yield Value::Bool(true), got: {v_true:?}"
        );
        assert!(
            matches!(v_false, Value::Bool(false)),
            "false must yield Value::Bool(false), got: {v_false:?}"
        );
    }
}

#[cfg(test)]
mod fts_backstop_tests {
    use super::*;
    use tempfile::TempDir;

    fn inconsistent() -> Error {
        Error::QueryFailed(
            "FTS index 'episode_content' is inconsistent: term '\u{2014}' is missing during \
             delete. Drop and recreate the FTS index."
                .to_string(),
        )
    }

    fn open() -> (TempDir, Db) {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        (dir, db)
    }

    #[test]
    fn in_txn_tracks_begin_commit_rollback() {
        let (_d, db) = open();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();
        assert!(!conn.in_txn.get());
        conn.exec_transaction_control("BEGIN TRANSACTION").unwrap();
        assert!(conn.in_txn.get());
        conn.exec_transaction_control("COMMIT").unwrap();
        assert!(!conn.in_txn.get());
        conn.exec_transaction_control("BEGIN TRANSACTION").unwrap();
        assert!(conn.in_txn.get());
        conn.exec_transaction_control("ROLLBACK").unwrap();
        assert!(!conn.in_txn.get());
    }

    #[test]
    fn unrecorded_helpers_leave_executed_mutations_empty() {
        let (_d, db) = open();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();
        let _ = conn.drain_mutations();
        conn.query_unrecorded("MATCH (e:Entity) RETURN count(*)")
            .unwrap();
        conn.exec_params_unrecorded(
            "MERGE (s:SchemaState {key: $key}) SET s.status = $status",
            serde_json::json!({ "key": "k", "status": "v" }),
        )
        .unwrap();
        assert!(conn.drain_mutations().is_empty());
    }

    #[test]
    fn backstop_rebuilds_and_counts_outside_a_transaction() {
        let (_d, db) = open();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();
        assert_eq!(conn.fts_repair_snapshot(), (0, None));
        let _ = conn.drain_mutations();
        assert!(conn.repair_fts_after(&inconsistent()));
        let (count, last) = conn.fts_repair_snapshot();
        assert_eq!(count, 1);
        assert!(last.is_some());
        assert!(
            conn.drain_mutations().is_empty(),
            "repair must not be WAL-recorded"
        );
    }

    #[test]
    fn backstop_does_not_fire_inside_a_transaction() {
        let (_d, db) = open();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();
        conn.exec_transaction_control("BEGIN TRANSACTION").unwrap();
        assert!(!conn.repair_fts_after(&inconsistent()));
        assert_eq!(conn.fts_repair_snapshot().0, 0);
        conn.exec_transaction_control("ROLLBACK").unwrap();
    }

    #[test]
    fn backstop_ignores_unrelated_errors() {
        let (_d, db) = open();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();
        assert!(!conn.repair_fts_after(&Error::QueryFailed("boom".to_string())));
        assert_eq!(conn.fts_repair_snapshot().0, 0);
    }
}

#[cfg(test)]
mod walk_edges_tests {
    use super::*;
    use tempfile::TempDir;

    fn ent(uuid: &str, name: &str, gid: &str, label: &str) -> EntityRow {
        EntityRow {
            uuid: uuid.into(),
            name: name.into(),
            group_id: gid.into(),
            labels: vec!["Entity".into(), label.into()],
            kind: label.into(),
            created_at: "2024-01-01 00:00:00".into(),
            name_embedding: vec![1.0, 0.0, 0.0, 0.0],
            ..Default::default()
        }
    }

    fn edge(
        uuid: &str,
        src: &str,
        dst: &str,
        gid: &str,
        rel: &str,
        invalid_at: Option<&str>,
    ) -> RelatesToEdge {
        RelatesToEdge {
            uuid: uuid.into(),
            name: rel.into(),
            source_node_uuid: src.into(),
            target_node_uuid: dst.into(),
            group_id: gid.into(),
            fact: format!("fact {uuid}"),
            fact_embedding: vec![0.0, 1.0, 0.0, 0.0],
            created_at: "2024-01-01 00:00:00".into(),
            invalid_at: invalid_at.map(String::from),
            attributes: "{}".into(),
            relation_type: Some(rel.into()),
            ..Default::default()
        }
    }

    #[test]
    fn walk_edges_both_directions_group_filter_and_validity() {
        let dir = TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.init_schema(4).unwrap();
        for (u, n) in [("a", "A"), ("b", "B"), ("c", "C")] {
            conn.insert_entity(&ent(u, n, "g", "Person")).unwrap();
        }
        conn.insert_entity(&ent("z", "Z", "other", "Person"))
            .unwrap();
        conn.insert_relates_to_edge(&edge("e1", "a", "b", "g", "R1", None))
            .unwrap();
        conn.insert_relates_to_edge(&edge("e2", "c", "a", "g", "R2", None))
            .unwrap();
        conn.insert_relates_to_edge(&edge(
            "e3",
            "a",
            "c",
            "g",
            "R3",
            Some("2024-06-01 00:00:00"),
        ))
        .unwrap();
        conn.insert_relates_to_edge(&edge("e4", "a", "z", "other", "R4", None))
            .unwrap();

        let fr = vec!["a".to_string()];
        let live = conn.get_walk_edges(&fr, Some(&["g"]), false).unwrap();
        let ids: Vec<&str> = live.iter().map(|e| e.uuid.as_str()).collect();
        assert_eq!(ids, vec!["e1", "e2"], "both directions, live only, group g");
        assert_eq!(live[0].fact_embedding, vec![0.0, 1.0, 0.0, 0.0]);
        assert_eq!(live[0].relation_type.as_deref(), Some("R1"));

        let hist = conn.get_walk_edges(&fr, Some(&["g"]), true).unwrap();
        assert_eq!(hist.len(), 3, "history includes the invalidated edge");
        assert!(hist
            .iter()
            .any(|e| e.uuid == "e3" && e.invalid_at.is_some()));

        let all_groups = conn.get_walk_edges(&fr, None, false).unwrap();
        assert_eq!(
            all_groups.len(),
            3,
            "no group filter includes group `other`"
        );

        // Both endpoints in the frontier: the edge is returned once.
        let both = vec!["a".to_string(), "b".to_string()];
        let e = conn.get_walk_edges(&both, Some(&["g"]), false).unwrap();
        assert_eq!(e.iter().filter(|e| e.uuid == "e1").count(), 1);
    }
}
