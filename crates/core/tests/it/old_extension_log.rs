// Issue #1087: opening a database whose lbug log names another extension version's binaries must
// not load them, and must lose nothing.
//
// The log is real 0.21.2 output (`crashed.tar.gz`, see storage_v47_migration.rs). Its recorded
// paths are from the container that built it, so each test repoints them into its own temp dir
// and puts stub files exactly there. lbug reports every `LOAD EXTENSION` it attempts and cannot
// complete on stderr, naming the path, so opens run in a child process whose stderr is captured:
// an open that merely succeeds proves nothing on macOS and Linux, where the old binary fails to
// load harmlessly. The end-to-end case with the real 0.25.0 release and its extension files is
// `crates/service/tests/upgrade_after_crash.rs`.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lcg_core::db::Db;
use lcg_core::error::is_recoverable_open_error;
use lcg_core::lbug_config::LbugTuning;
use lcg_core::lbug_log_guard::load_extension_paths;
use lcg_core::recovery::run_full_recovery_sequence;
use lcg_core::telemetry::{NoopSink, TelemetrySink};
use lcg_core::{EmbedderContext, EmbeddingCache, Error, MockEmbedder, DEFAULT_GROUP_ID};
use tempfile::TempDir;

use crate::storage_v47_migration::{assert_crash_tail_replayed, extract_fixture};

/// The fixture's embedding dimension.
const DIM: usize = 768;
/// Where the fixture's recorded extension paths start.
const FIXTURE_ROOT: &str = "/w2/old-ext";
const STUB: &[u8] = b"not a loadable extension";
const CHILD_MODE: &str = "LCG_TEST_OLD_EXTENSION_MODE";
const CHILD_DB: &str = "LCG_TEST_OLD_EXTENSION_DB";

// ── Child process ────────────────────────────────────────────────────────────

/// Not a test of its own: the body the other tests run in a child process. Does nothing unless
/// [`CHILD_MODE`] is set.
#[test]
fn child_process() {
    let Ok(mode) = std::env::var(CHILD_MODE) else {
        return;
    };
    let db_path = std::env::var(CHILD_DB).unwrap();
    match mode.as_str() {
        // lbug without LCG: the control showing what an unprepared log makes it do.
        "raw" => {
            lbug::Database::new(&db_path, LbugTuning::default().system_config()).unwrap();
        }
        "open" => {
            let db = Db::open(&db_path).expect("open");
            let conn = db.connect().unwrap();
            conn.init_schema(DIM).unwrap();
            assert_crash_tail_replayed(&conn);
        }
        "recovery" => {
            let db = recover(&db_path).expect("recovery");
            assert_crash_tail_replayed(&db.connect().unwrap());
        }
        // Holds lbug's lock on the database until stdin closes.
        "hold" => {
            let _db = lbug::Database::new(&db_path, LbugTuning::default().system_config()).unwrap();
            std::fs::write(format!("{db_path}.ready"), b"").unwrap();
            std::io::stdin().read_to_end(&mut Vec::new()).unwrap();
            std::process::exit(0);
        }
        // Creates and closes a database, then writes again and exits without closing, leaving an
        // lbug WAL that records the reopen's LOAD EXTENSION statements.
        "write" => {
            {
                let db = Db::open(&db_path).unwrap();
                db.connect().unwrap().init_schema(4).unwrap();
            }
            let db = Db::open(&db_path).unwrap();
            let conn = db.connect().unwrap();
            conn.run_cypher("CREATE (:Entity {uuid: 'u1', name: 'Alice', group_id: 'g'})")
                .unwrap();
            std::process::exit(0);
        }
        // A log naming only this build's extensions must come through an open untouched.
        "open-current" => {
            let wal = format!("{db_path}.wal");
            let before = std::fs::read(&wal).unwrap();
            let db = Db::open(&db_path).unwrap();
            // The open itself appends its own LOAD EXTENSION records.
            assert!(std::fs::read(&wal).unwrap().starts_with(&before));
            assert_eq!(db.connect().unwrap().count_nodes("Entity").unwrap(), 1);
        }
        other => panic!("unknown child mode {other}"),
    }
}

fn child(mode: &str, db: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["old_extension_log::child_process", "--exact", "--nocapture"])
        .env(CHILD_MODE, mode)
        .env(CHILD_DB, db);
    command
}

/// Runs a child that must succeed and returns its stderr.
fn run_child(mode: &str, db: &Path) -> String {
    let output = child(mode, db).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "child {mode} failed ({}):\n{}\n{stderr}",
        output.status,
        String::from_utf8_lossy(&output.stdout)
    );
    stderr
}

fn recover(db_path: &str) -> Result<Db, Error> {
    let wal_root = Path::new(db_path).with_file_name("wal-root");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let db_path = db_path.to_string();
    let context = EmbedderContext {
        embedder: Arc::new(MockEmbedder::new(DIM)),
        model: "mock".to_string(),
        cache: Arc::new(EmbeddingCache::new()),
    };
    let sink: Arc<dyn TelemetrySink> = Arc::new(NoopSink);
    runtime.block_on(async move {
        tokio::task::spawn_blocking(move || {
            run_full_recovery_sequence(&db_path, DEFAULT_GROUP_ID, &wal_root, DIM, sink, context)
                .map(|(db, _)| db)
        })
        .await
        .unwrap()
    })
}

// ── Building the log ─────────────────────────────────────────────────────────

/// lbug's WAL checksum, written separately from the code under test.
fn checksum(buf: &[u8]) -> u64 {
    let mut result = 5381u64;
    let words = buf.len() / 8;
    for i in 0..words {
        let word = u64::from_le_bytes(buf[i * 8..i * 8 + 8].try_into().unwrap());
        result ^= word.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    }
    let tail = &buf[words * 8..];
    if !tail.is_empty() {
        const M: u64 = 0xc6a4_a793_5bd1_e995;
        let mut hash = 0xe17a_1465 ^ (tail.len() as u64).wrapping_mul(M);
        for i in (0..tail.len()).rev() {
            hash ^= u64::from(tail[i]) << (8 * i);
        }
        hash = hash.wrapping_mul(M);
        hash ^= hash >> 47;
        hash = hash.wrapping_mul(M);
        result ^= hash ^ (hash >> 47);
    }
    result
}

/// The `(start, payload length)` of every record after the 25-byte header.
fn records(log: &[u8]) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    let mut offset = 25;
    while offset < log.len() {
        let len = u64::from_le_bytes(log[offset..offset + 8].try_into().unwrap()) as usize;
        found.push((offset, len));
        offset += 8 + len + 8;
    }
    found
}

/// The log with each `LOAD EXTENSION` path replaced by `repoint(path)` and re-framed.
fn reframe(log: &[u8], repoint: impl Fn(&str) -> String) -> Vec<u8> {
    let mut out = log[..25].to_vec();
    for (start, len) in records(log) {
        let mut payload = log[start + 8..start + 8 + len].to_vec();
        if payload[0] == 100 {
            let path_len = u64::from_le_bytes(payload[1..9].try_into().unwrap()) as usize;
            let path = std::str::from_utf8(&payload[9..9 + path_len]).unwrap();
            let path = repoint(path);
            let rest = payload.split_off(9 + path_len);
            payload.truncate(1);
            payload.extend_from_slice(&(path.len() as u64).to_le_bytes());
            payload.extend_from_slice(path.as_bytes());
            payload.extend(rest);
        }
        let mut record = (payload.len() as u64).to_le_bytes().to_vec();
        record.extend(payload);
        record.extend_from_slice(&checksum(&record).to_le_bytes());
        out.extend(record);
    }
    out
}

pub(crate) struct Crashed {
    _dir: TempDir,
    pub(crate) db: PathBuf,
    /// The distinct extension paths the log records, all of them existing stub files.
    old: Vec<String>,
}

impl Crashed {
    /// The crashed fixture, its extension paths moved under `<temp dir>/<root>`.
    pub(crate) fn new(root: &str) -> Self {
        let (dir, db) = extract_fixture("crashed.tar.gz");
        let wal = sidecar(&db, ".wal");
        let root = dir.path().join(root);
        let log = reframe(&std::fs::read(&wal).unwrap(), |path| {
            path.replacen(FIXTURE_ROOT, root.to_str().unwrap(), 1)
        });
        std::fs::write(&wal, log).unwrap();

        let mut old = load_extension_paths(&wal).unwrap();
        old.sort();
        old.dedup();
        assert_eq!(
            old.len(),
            2,
            "vector and fts should both be recorded: {old:?}"
        );
        for path in &old {
            assert!(path.starts_with(root.to_str().unwrap()), "{path}");
            assert!(path.contains("/.lbdb/extension/0.21.0/"), "{path}");
            std::fs::create_dir_all(Path::new(path).parent().unwrap()).unwrap();
            std::fs::write(path, STUB).unwrap();
        }
        Self { _dir: dir, db, old }
    }

    /// Leaves the work in the frozen log, as an interrupted checkpoint does.
    fn freeze(&self) {
        std::fs::rename(
            sidecar(&self.db, ".wal"),
            sidecar(&self.db, ".wal.checkpoint"),
        )
        .unwrap();
    }

    fn assert_old_files_untouched(&self) {
        for path in &self.old {
            assert_eq!(std::fs::read(path).unwrap(), STUB, "{path}");
        }
    }

    /// Lbug, unaided, on a copy of the database tries to load every recorded path.
    fn assert_raw_lbug_attempts_the_old_paths(&self) {
        let copy = TempDir::new().unwrap();
        let db = copy.path().join("t.db");
        std::fs::copy(&self.db, &db).unwrap();
        for suffix in [".wal", ".wal.checkpoint"] {
            if sidecar(&self.db, suffix).exists() {
                std::fs::copy(sidecar(&self.db, suffix), sidecar(&db, suffix)).unwrap();
            }
        }
        let stderr = run_child("raw", &db);
        for path in &self.old {
            assert!(stderr.contains(&attempt_of(path)), "{path}:\n{stderr}");
        }
    }

    /// `stderr` is from an open that skipped every old path and said so once each.
    fn assert_skipped(&self, stderr: &str) {
        for path in &self.old {
            assert!(
                !stderr.contains(&attempt_of(path)),
                "lbug tried to load {path}:\n{stderr}"
            );
            // lbug still replayed the record, and skipped it.
            assert!(
                stderr.contains(&attempt_of(&neutralised(path))),
                "{path}:\n{stderr}"
            );
            let lines = stderr
                .lines()
                .filter(|line| line.starts_with("liminis-context-graph: not loading"))
                .filter(|line| line.ends_with(path.as_str()))
                .count();
            assert_eq!(lines, 1, "one line naming {path}:\n{stderr}");
        }
        self.assert_old_files_untouched();
        assert_no_leftovers(&self.db);
    }
}

pub(crate) fn sidecar(db: &Path, suffix: &str) -> PathBuf {
    let mut name = db.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// How lbug's stderr names a `LOAD EXTENSION` it attempted and could not complete.
fn attempt_of(path: &str) -> String {
    format!("skipping WAL replay of LOAD EXTENSION '{path}'")
}

fn neutralised(path: &str) -> String {
    format!(
        "{}lcg_skipped___",
        path.strip_suffix("lbug_extension").unwrap()
    )
}

fn assert_no_leftovers(db: &Path) {
    for suffix in [
        ".wal.lcg-orig",
        ".wal.lcg-tmp",
        ".wal.checkpoint.lcg-orig",
        ".wal.checkpoint.lcg-tmp",
    ] {
        assert!(!sidecar(db, suffix).exists(), "{suffix} left behind");
    }
}

// ── The protection ───────────────────────────────────────────────────────────

fn active_log_case(root: &str) {
    let crashed = Crashed::new(root);
    crashed.assert_raw_lbug_attempts_the_old_paths();
    crashed.assert_skipped(&run_child("open", &crashed.db));

    // A second open works too, and still does not attempt the old files.
    let again = run_child("open", &crashed.db);
    for path in &crashed.old {
        assert!(!again.contains(&attempt_of(path)), "{again}");
    }
}

/// A bundle beside the binary, or an `LCG_LBUG_HOME` directory.
#[test]
fn old_extensions_of_a_bundle_are_not_loaded() {
    active_log_case("opt/lcg");
}

/// The `~/.lbdb/extension/<version>` cache. The record holds an absolute path, so a directory
/// standing in for the home directory is equivalent.
#[test]
fn old_extensions_of_the_home_cache_are_not_loaded() {
    active_log_case("home/someone");
}

#[test]
fn old_extensions_named_by_the_frozen_log_are_not_loaded() {
    let crashed = Crashed::new("opt/lcg");
    crashed.freeze();
    crashed.assert_raw_lbug_attempts_the_old_paths();
    crashed.assert_skipped(&run_child("open", &crashed.db));
}

#[test]
fn old_extensions_are_not_loaded_through_recovery() {
    let crashed = Crashed::new("opt/lcg");
    crashed.freeze();
    crashed.assert_skipped(&run_child("recovery", &crashed.db));
}

#[test]
fn a_log_naming_only_current_extensions_is_not_touched() {
    // A throwaway open makes sure this build's extensions are installed somewhere.
    let scratch = TempDir::new().unwrap();
    drop(Db::open(scratch.path().join("t.db").to_str().unwrap()).unwrap());
    let root = std::env::var_os("LCG_LBUG_HOME")
        .or_else(|| std::env::var_os("HOME"))
        .or_else(|| std::env::var_os("USERPROFILE"))
        .unwrap();
    let version = include_str!("../../../../LBUG_EXTENSION_VERSION").trim();
    let installed = Path::new(&root).join(".lbdb/extension").join(version);
    assert!(installed.is_dir(), "{}", installed.display());

    let dir = TempDir::new().unwrap();
    let db = dir.path().join("t.db");
    let written = child("write", &db)
        .env("LCG_LBUG_HOME", &root)
        .output()
        .unwrap();
    assert!(written.status.success(), "{written:?}");

    let recorded = load_extension_paths(&sidecar(&db, ".wal")).unwrap();
    let marker = format!(".lbdb/extension/{version}/");
    assert!(
        recorded
            .iter()
            .any(|p| p.replace('\\', "/").contains(&marker)),
        "expected the engine's own records to name current extensions: {recorded:?}"
    );

    let output = child("open-current", &db)
        .env("LCG_LBUG_HOME", &root)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{output:?}");
    assert!(!stderr.contains("not loading"), "{stderr}");
    assert_no_leftovers(&db);
}

// ── Failure and interruption ─────────────────────────────────────────────────

#[test]
fn a_damaged_log_fails_the_open_as_before_and_is_put_back() {
    let crashed = Crashed::new("opt/lcg");
    let wal = sidecar(&crashed.db, ".wal");
    let mut log = std::fs::read(&wal).unwrap();
    // Damage the last record, which lies after the records that get rewritten.
    let (last, _) = *records(&log).last().unwrap();
    let last_load = records(&log)
        .into_iter()
        .filter(|(start, _)| log[start + 8] == 100)
        .map(|(start, _)| start)
        .max()
        .unwrap();
    assert!(last > last_load);
    log[last + 9] ^= 0xff;
    std::fs::write(&wal, &log).unwrap();

    let error = Db::open(crashed.db.to_str().unwrap())
        .err()
        .expect("a damaged log must fail the open");
    assert!(is_recoverable_open_error(&error.to_string()), "{error}");
    assert_eq!(std::fs::read(&wal).unwrap(), log);
    assert_no_leftovers(&crashed.db);
}

#[test]
fn a_start_killed_before_the_log_was_replaced_is_completed_by_the_next() {
    let crashed = Crashed::new("opt/lcg");
    let wal = sidecar(&crashed.db, ".wal");
    std::fs::copy(&wal, sidecar(&crashed.db, ".wal.lcg-orig")).unwrap();
    std::fs::write(sidecar(&crashed.db, ".wal.lcg-tmp"), b"half a log").unwrap();
    crashed.assert_skipped(&run_child("open", &crashed.db));
}

#[test]
fn a_start_killed_after_the_log_was_replaced_is_completed_by_the_next() {
    let crashed = Crashed::new("opt/lcg");
    let wal = sidecar(&crashed.db, ".wal");
    std::fs::copy(&wal, sidecar(&crashed.db, ".wal.lcg-orig")).unwrap();
    let log = std::fs::read(&wal).unwrap();
    std::fs::write(&wal, reframe(&log, neutralised)).unwrap();
    crashed.assert_skipped(&run_child("open", &crashed.db));
}

/// An open that fails after lbug has replayed keeps the original log beside the database, and the
/// next start loses nothing.
#[test]
fn a_failure_after_the_replay_keeps_the_original() {
    let crashed = Crashed::new("opt/lcg");
    let original = std::fs::read(sidecar(&crashed.db, ".wal")).unwrap();

    // A bundle with no fts extension: lcg rejects it only once lbug has opened the database.
    let bundle = TempDir::new().unwrap();
    let version = include_str!("../../../../LBUG_EXTENSION_VERSION").trim();
    for platform in ["osx_arm64", "linux_amd64", "linux_arm64", "win_amd64"] {
        let vector = bundle
            .path()
            .join(".lbdb/extension")
            .join(version)
            .join(platform)
            .join("vector");
        std::fs::create_dir_all(&vector).unwrap();
        std::fs::write(vector.join("libvector.lbug_extension"), STUB).unwrap();
    }
    let failed = child("open", &crashed.db)
        .env("LCG_LBUG_HOME", bundle.path())
        .output()
        .unwrap();
    assert!(!failed.status.success(), "{failed:?}");
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(stderr.contains("partial lbug extension bundle"), "{stderr}");
    assert_eq!(
        std::fs::read(sidecar(&crashed.db, ".wal.lcg-orig")).unwrap(),
        original
    );
    // lbug checkpointed as the failed open dropped the database, so the backup must not be renamed
    // back over a log: the operations guide says so.
    assert!(!sidecar(&crashed.db, ".wal").exists());

    run_child("open", &crashed.db);
    assert_no_leftovers(&crashed.db);
}

/// The log of a database another process has open is never replaced.
#[test]
fn a_locked_database_is_not_opened_and_its_log_is_left_alone() {
    let crashed = Crashed::new("opt/lcg");
    let log = std::fs::read(sidecar(&crashed.db, ".wal")).unwrap();
    std::fs::remove_file(sidecar(&crashed.db, ".wal")).unwrap();

    let ready = sidecar(&crashed.db, ".ready");
    let mut holder = child("hold", &crashed.db)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ready.exists() {
        assert!(Instant::now() < deadline, "the lock holder never started");
        assert!(holder.try_wait().unwrap().is_none(), "the lock holder died");
        std::thread::sleep(Duration::from_millis(20));
    }

    let frozen = sidecar(&crashed.db, ".wal.checkpoint");
    std::fs::write(&frozen, &log).unwrap();
    let result = Db::open(crashed.db.to_str().unwrap());
    let unchanged = std::fs::read(&frozen).unwrap();
    holder.stdin.take().unwrap().flush().unwrap();
    holder.wait().unwrap();

    let error = result.err().expect("the database is locked");
    assert!(matches!(error, Error::LogPreparation(_)), "{error}");
    let message = error.to_string();
    assert!(message.contains("Could not set lock on file"), "{message}");
    assert!(!is_recoverable_open_error(&message), "{message}");
    assert_eq!(unchanged, log);
    assert_no_leftovers(&crashed.db);

    // Once the holder has gone, the same database opens.
    crashed.assert_skipped(&run_child("open", &crashed.db));
}

/// A rewrite that cannot be written fails the open with the log unchanged.
#[test]
fn a_failed_rewrite_leaves_the_log_alone() {
    let crashed = Crashed::new("opt/lcg");
    let wal = sidecar(&crashed.db, ".wal");
    let log = std::fs::read(&wal).unwrap();
    std::fs::create_dir(sidecar(&crashed.db, ".wal.lcg-tmp")).unwrap();

    let error = Db::open(crashed.db.to_str().unwrap())
        .err()
        .expect("the log cannot be rewritten");
    assert!(matches!(error, Error::LogPreparation(_)), "{error}");
    assert!(!is_recoverable_open_error(&error.to_string()), "{error}");
    assert_eq!(std::fs::read(&wal).unwrap(), log);
    // The backup is staged in the temporary file, so it appears whole or not at all.
    assert!(!sidecar(&crashed.db, ".wal.lcg-orig").exists());
}

/// Recovery must neither keep the active log set aside nor delete the database when it is the
/// frozen log that cannot be prepared.
#[test]
fn recovery_keeps_the_database_and_logs_when_the_rewrite_fails() {
    let crashed = Crashed::new("opt/lcg");
    let wal = sidecar(&crashed.db, ".wal");
    let frozen = sidecar(&crashed.db, ".wal.checkpoint");
    std::fs::copy(&wal, &frozen).unwrap();
    std::fs::create_dir(sidecar(&crashed.db, ".wal.checkpoint.lcg-tmp")).unwrap();
    let database = std::fs::read(&crashed.db).unwrap();
    let log = std::fs::read(&wal).unwrap();

    let error = recover(crashed.db.to_str().unwrap())
        .err()
        .expect("the frozen log cannot be rewritten");
    assert!(matches!(error, Error::LogPreparation(_)), "{error}");
    assert_eq!(std::fs::read(&crashed.db).unwrap(), database);
    assert_eq!(std::fs::read(&wal).unwrap(), log);
    assert_eq!(std::fs::read(&frozen).unwrap(), log);
    let set_aside: Vec<_> = std::fs::read_dir(crashed.db.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name.to_string_lossy().contains("corrupt"))
        .collect();
    assert!(set_aside.is_empty(), "{set_aside:?}");
}
