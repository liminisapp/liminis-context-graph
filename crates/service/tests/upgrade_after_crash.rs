//! Issue #1087: upgrading over a killed 0.25.0, end to end. The published 0.25.0 binary (lbug
//! 0.21.2) writes a workspace and is killed, leaving an lbug log that records loading its own
//! 0.21.0 extension files, which stay where they are. The binary under test must open that
//! database with identical reads, without loading those files. On Windows loading them corrupts
//! the heap and kills the process.
//!
//! A control on every run opens a copy with lbug alone, to show that the database really does
//! make an unprotected engine load the old files.
//!
//! Needs the unpacked release in `LCG_OLD_RELEASE_DIR` (`scripts/fetch-previous-release.sh`) and
//! is skipped without it, unless `LCG_REQUIRE_UPGRADE_TEST=1`. `LCG_UPGRADE_ITERATIONS` repeats
//! the upgraded open, each time on a fresh copy.
//!
//! Standalone because CI names it (ADR-0945).

#[path = "common/mod.rs"]
mod common;
#[path = "common/socket.rs"]
mod socket;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use lcg_core::db::Db;
use lcg_core::lbug_config::LbugTuning;
use lcg_core::lbug_log_guard::load_extension_paths;
use serde_json::{json, Value};
use tempfile::TempDir;

use common::{binary_path, spawn_stub_embedder, ChildGuard};
use socket::Connection;

const CONTROL_DB: &str = "LCG_TEST_UPGRADE_CONTROL_DB";
const GROUP: &str = "liminis";
/// Generous: a first start loads extensions and rebuilds the full-text indexes.
const STARTUP: Duration = Duration::from_secs(120);
const CALL: Duration = Duration::from_secs(120);

/// Not a test of its own: lbug without LCG, in a child process because it may crash. Does
/// nothing unless [`CONTROL_DB`] is set.
#[test]
fn control_child() {
    if let Ok(db) = std::env::var(CONTROL_DB) {
        lbug::Database::new(&db, LbugTuning::default().system_config()).unwrap();
    }
}

struct Service {
    // Dropped first: killed before anything else touches its files.
    child: ChildGuard,
    conn: Connection,
    next_id: u64,
}

impl Service {
    /// Starts `binary` on `workspace`, with stderr to `stderr`, and waits for it to be healthy.
    fn start(binary: &Path, workspace: &Path, stderr: &Path, env: &[(&str, OsString)]) -> Self {
        fs::create_dir_all(workspace.join("db")).unwrap();
        let socket = workspace.join("s.sock");
        let embedder = format!("http://127.0.0.1:{}/v1/embeddings", spawn_stub_embedder());
        let mut command = Command::new(binary);
        command
            .current_dir(workspace)
            .env("LCG_DB_PATH", database(workspace))
            .env("LCG_SOCKET_PATH", &socket)
            .env("LCG_WAL_DIR", workspace.join("wal"))
            .args(["--embedder-http", &embedder])
            // Never called: nothing here extracts, but startup requires an extractor.
            .args(["--extractor-http", "http://127.0.0.1:1/v1/chat/completions"])
            .stdout(Stdio::null())
            .stderr(File::create(stderr).unwrap());
        for (key, value) in env {
            // An empty value stands for "unset".
            if value.is_empty() {
                command.env_remove(key);
            } else {
                command.env(key, value);
            }
        }
        let mut child = ChildGuard::spawn(command);

        let deadline = Instant::now() + STARTUP;
        loop {
            let log = || fs::read_to_string(stderr).unwrap_or_default();
            if let Some(status) = child.try_wait().unwrap() {
                panic!("{} exited with {status}:\n{}", binary.display(), log());
            }
            if let Ok(mut conn) = Connection::open(&socket) {
                if let Ok(reply) = conn.call(1, "health_check", json!({})) {
                    if reply.pointer("/result/healthy") == Some(&Value::Bool(true)) {
                        return Self {
                            child,
                            conn,
                            next_id: 2,
                        };
                    }
                }
            }
            assert!(Instant::now() < deadline, "not healthy:\n{}", log());
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let reply = self
            .conn
            .call_with_timeout(self.next_id, method, params, CALL)
            .unwrap_or_else(|e| {
                let status = self.child.try_wait();
                panic!("{method}: {e} (service: {status:?})")
            });
        assert!(reply.get("error").is_none(), "{method}: {reply}");
        reply["result"].clone()
    }

    fn rows(&mut self, query: &str) -> Vec<Value> {
        let result = self.call("knowledge_query_cypher", json!({ "query": query }));
        let rows = result["rows"].as_array().cloned().unwrap_or_default();
        assert!(!rows.is_empty(), "no rows for {query}: {result}");
        rows
    }

    fn entity(&mut self, name: &str, summary: &str) {
        self.call(
            "knowledge_assert_entity",
            json!({"name": name, "summary": summary, "group_id": GROUP}),
        );
    }

    fn relationship(&mut self, source: &str, target: &str, predicate: &str, fact: &str) {
        self.call(
            "knowledge_assert_relationship",
            json!({"source_name": source, "target_name": target, "predicate": predicate,
                   "fact": fact, "group_id": GROUP}),
        );
    }

    fn episode(&mut self, uuid: &str, content: &str) {
        let query = format!(
            "CREATE (:Episodic {{uuid: '{uuid}', name: '{uuid}', group_id: '{GROUP}', \
             created_at: timestamp('2026-01-01 00:00:00'), source: 'text', \
             source_description: 'fixture', content: '{content}', \
             valid_at: timestamp('2026-01-01 00:00:00'), entity_edges: [], attributes: '{{}}'}})"
        );
        self.call("knowledge_query_cypher", json!({ "query": query }));
    }

    /// Every row, plus full-text and vector searches over each indexed table.
    fn reads(&mut self) -> BTreeMap<&'static str, Vec<Value>> {
        let mut reads = BTreeMap::new();
        for (label, query) in [
            (
                "entities",
                "MATCH (e:Entity) RETURN e.name, e.summary ORDER BY e.name",
            ),
            (
                "facts",
                "MATCH (r:RelatesToNode_) RETURN r.name, r.fact ORDER BY r.fact",
            ),
            (
                "episodes",
                "MATCH (e:Episodic) RETURN e.uuid, e.content ORDER BY e.uuid",
            ),
            (
                "fts entities",
                "CALL QUERY_FTS_INDEX('Entity', 'node_name_and_summary', 'München') \
                 RETURN node.name ORDER BY node.name",
            ),
            (
                "fts facts",
                "CALL QUERY_FTS_INDEX('RelatesToNode_', 'edge_name_and_fact', 'München') \
                 RETURN node.fact ORDER BY node.fact",
            ),
            (
                "fts episodes",
                "CALL QUERY_FTS_INDEX('Episodic', 'episode_content', 'yesterday') \
                 RETURN node.uuid",
            ),
        ] {
            reads.insert(label, self.rows(query));
        }
        for (label, table, index, column, filter, returned) in [
            (
                "vector entities",
                "Entity",
                "entity_name_embedding_idx",
                "name_embedding",
                "n.name = 'Carol'",
                "node.name",
            ),
            (
                "vector facts",
                "RelatesToNode_",
                "edge_fact_embedding_idx",
                "fact_embedding",
                "n.fact = 'Carol moved to München'",
                "node.fact",
            ),
        ] {
            let stored = self.rows(&format!(
                "MATCH (n:{table}) WHERE {filter} RETURN n.{column}"
            ));
            let embedding = stored[0][0].as_str().expect("embedding").to_string();
            let hits = self.rows(&format!(
                "CALL QUERY_VECTOR_INDEX('{table}', '{index}', \
                 CAST({embedding} AS FLOAT[768]), 3) RETURN {returned} ORDER BY distance"
            ));
            reads.insert(label, hits);
        }
        reads
    }

    /// `knowledge_close`, then a clean exit: lbug checkpoints.
    fn close(mut self) {
        self.call("knowledge_close", json!({}));
        let status = wait_for_exit(&mut self.child);
        assert!(status.success(), "exited with {status}");
    }
}

fn wait_for_exit(child: &mut ChildGuard) -> ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "process did not exit");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn database(workspace: &Path) -> PathBuf {
    workspace.join("db").join("liminis.db")
}

fn sidecar(db: &Path, suffix: &str) -> PathBuf {
    let mut name = db.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// Copies the regular files of `from`, leaving out the socket and its discovery file.
fn copy_workspace(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            copy_workspace(&entry.path(), &target);
        } else if kind.is_file() && !entry.file_name().to_string_lossy().ends_with(".endpoint") {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// How lbug's stderr names a `LOAD EXTENSION` it attempted and could not complete.
fn attempt_of(path: &str) -> String {
    format!("skipping WAL replay of LOAD EXTENSION '{path}'")
}

#[test]
fn a_killed_0_25_0_database_opens_without_loading_its_extensions() {
    let Some(release) = std::env::var_os("LCG_OLD_RELEASE_DIR") else {
        assert!(
            std::env::var("LCG_REQUIRE_UPGRADE_TEST").as_deref() != Ok("1"),
            "LCG_REQUIRE_UPGRADE_TEST=1 but LCG_OLD_RELEASE_DIR is not set"
        );
        eprintln!("skipped: LCG_OLD_RELEASE_DIR is not set");
        return;
    };
    let release = PathBuf::from(release);
    let old_binary = release.join(format!(
        "liminis-context-graph{}",
        std::env::consts::EXE_SUFFIX
    ));
    assert!(old_binary.is_file(), "{}", old_binary.display());

    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let written = dir.path().join("ws");
    let stderr = dir.path().join("stderr.log");

    // ── 0.25.0 writes, is closed, writes again and is killed ─────────────────
    let old_env = [
        ("HOME", home.clone().into_os_string()),
        ("USERPROFILE", home.clone().into_os_string()),
        // So that it loads, and records, the bundle beside its own binary.
        ("LCG_LBUG_HOME", OsString::new()),
    ];
    let mut old = Service::start(&old_binary, &written, &stderr, &old_env);
    old.entity("Alice", "Alice lives in Zürich");
    old.entity("Bob", "Bob works with Alice");
    old.entity("Zürich", "A city in Switzerland");
    old.entity("東京", "Capital of Japan");
    old.relationship("Alice", "Zürich", "LIVES_IN", "Alice → Zürich");
    old.relationship("Alice", "Bob", "KNOWS", "Alice knows Bob");
    old.episode("ep-nonascii", "Alice — moved to Zürich, then visited 東京");
    old.episode("ep-ascii", "Bob met Alice at the office");
    old.call("knowledge_build_indices", json!({}));
    old.call("knowledge_prepare_checkpoint", json!({}));
    old.close();

    let mut old = Service::start(&old_binary, &written, &stderr, &old_env);
    old.entity("Carol", "Carol moved to München");
    old.entity("München", "A city in Bavaria");
    old.relationship("Carol", "München", "LIVES_IN", "Carol moved to München");
    old.episode("ep-wal", "Carol arrived in München yesterday");
    let expected = old.reads();
    assert_eq!(expected["entities"].len(), 6);
    assert_eq!(expected["facts"].len(), 3);
    assert_eq!(expected["episodes"].len(), 3);
    assert_eq!(expected["vector entities"][0][0], "Carol");
    old.child.kill().unwrap();
    wait_for_exit(&mut old.child);
    drop(old);

    // ── Preconditions: the log really points at files that exist ─────────────
    let mut paths = load_extension_paths(&sidecar(&database(&written), ".wal")).unwrap();
    paths.sort();
    paths.dedup();
    assert_eq!(paths.len(), 2, "vector and fts: {paths:?}");
    let release_root = fs::canonicalize(&release).unwrap();
    let old_files: Vec<(String, Vec<u8>)> = paths
        .iter()
        .map(|path| {
            assert!(path.contains("0.21.0"), "{path}");
            let real = fs::canonicalize(path).unwrap_or_else(|e| panic!("{path}: {e}"));
            assert!(real.starts_with(&release_root), "{path}");
            (path.clone(), fs::read(path).unwrap())
        })
        .collect();

    // Rows written after the restart are only in the log.
    {
        let copy = dir.path().join("checkpoint-only");
        copy_workspace(&written, &copy);
        fs::remove_file(sidecar(&database(&copy), ".wal")).unwrap();
        let db = Db::open(database(&copy).to_str().unwrap()).unwrap();
        assert_eq!(db.connect().unwrap().count_nodes("Entity").unwrap(), 4);
    }

    // The old Windows DLLs import OpenSSL DLLs shipped two levels above each of them. Without
    // those on PATH they would fail to load, and the test would pass without the fix.
    let platform_dir = Path::new(&paths[0])
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .to_path_buf();
    let search_path = std::env::join_paths(
        std::iter::once(platform_dir)
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    // ── Control: lbug alone loads the old files ──────────────────────────────
    let control = dir.path().join("control");
    copy_workspace(&written, &control);
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["control_child", "--exact", "--nocapture"])
        .env(CONTROL_DB, database(&control))
        .env("PATH", &search_path)
        .output()
        .unwrap();
    let control_stderr = String::from_utf8_lossy(&output.stderr);
    if cfg!(windows) {
        // A Windows exception status, such as 0xC0000374 (heap corruption) or 0xC0000005 (access
        // violation). A child that merely failed to open the copy panics and exits with 101.
        assert!(
            output
                .status
                .code()
                .is_some_and(|code| code as u32 >= 0xC000_0000),
            "the control should crash loading the 0.21.0 extensions, got {}:\n{control_stderr}",
            output.status
        );
    } else {
        assert!(output.status.success(), "{output:?}");
        for path in &paths {
            assert!(
                control_stderr.contains(&attempt_of(path)),
                "{control_stderr}"
            );
        }
    }
    eprintln!("control: lbug alone exited with {}", output.status);

    // ── The upgrade ──────────────────────────────────────────────────────────
    let iterations: usize = std::env::var("LCG_UPGRADE_ITERATIONS")
        .map(|n| n.parse().expect("LCG_UPGRADE_ITERATIONS"))
        .unwrap_or(1);
    assert!(iterations > 0);
    for iteration in 1..=iterations {
        let workspace = dir.path().join(format!("upgrade-{iteration}"));
        copy_workspace(&written, &workspace);
        let log = workspace.join("stderr.log");
        let env = [("PATH", search_path.clone())];
        let mut new = Service::start(Path::new(binary_path()), &workspace, &log, &env);
        assert_eq!(new.reads(), expected, "iteration {iteration}");
        new.close();

        let log = fs::read_to_string(&log).unwrap();
        assert!(!log.contains("self-recovery"), "{log}");
        for (path, bytes) in &old_files {
            assert!(!log.contains(&attempt_of(path)), "loaded {path}:\n{log}");
            let skipped = format!(
                "{}lcg_skipped___",
                path.strip_suffix("lbug_extension").unwrap()
            );
            assert!(log.contains(&attempt_of(&skipped)), "{log}");
            let lines = log
                .lines()
                .filter(|line| line.starts_with("liminis-context-graph: not loading"))
                .filter(|line| line.ends_with(path.as_str()))
                .count();
            assert_eq!(lines, 1, "one line naming {path}:\n{log}");
            assert!(&fs::read(path).unwrap() == bytes, "{path} changed");
        }
        let db = database(&workspace);
        for suffix in [".wal.lcg-orig", ".wal.lcg-tmp"] {
            assert!(!sidecar(&db, suffix).exists(), "{suffix} left behind");
        }
        eprintln!("iteration {iteration}/{iterations}: identical reads");
    }
}
