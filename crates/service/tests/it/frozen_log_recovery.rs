//! Issue #1088: the service starts on a database that lbug 0.21.2 left with a frozen log and no
//! shadow file, with no user action and nothing deleted.
//!
//! Spawns the real binary on the fixtures in `crates/core/tests/fixtures/frozen_checkpoint_db/`
//! (written by the published 0.25.0 release; see its README).
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use lcg_core::db::Db;
use serde_json::{json, Value};
use tempfile::TempDir;

use crate::common;
use common::{binary_path, spawn_stub_embedder, ChildGuard, McpClient};

struct Workspace {
    dir: TempDir,
    embedder_url: String,
    /// Give the service `LCG_DB_PATH=~/t.db`, with the workspace as its home directory.
    db_path_under_home: bool,
}

impl Workspace {
    /// Unpacks `tests/fixtures/<fixture>` of the core crate.
    fn extract(fixture: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let archive = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures")
            .join(fixture);
        let status = Command::new("tar")
            .arg("-xzf")
            .arg(&archive)
            .arg("-C")
            .arg(dir.path())
            .status()
            .expect("failed to invoke tar");
        assert!(status.success(), "could not extract {}", archive.display());
        let port = spawn_stub_embedder();
        Self {
            dir,
            embedder_url: format!("http://127.0.0.1:{port}/v1/embeddings"),
            db_path_under_home: false,
        }
    }

    fn file(&self, suffix: &str) -> PathBuf {
        self.dir.path().join(format!("t.db{suffix}"))
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(binary_path());
        cmd.current_dir(self.dir.path())
            .env("LCG_DB_PATH", self.file(""))
            .env("LCG_SOCKET_PATH", self.dir.path().join("s.sock"))
            .env("LCG_WAL_DIR", self.dir.path().join("wal"))
            .env("LCG_SHUTDOWN_TIMEOUT_MS", "2000")
            .args(["--embedder-http", &self.embedder_url])
            // Never dialled: no test here calls an extraction tool.
            .args(["--extractor-http", "http://127.0.0.1:1/v1/chat/completions"]);
        if self.db_path_under_home {
            // lbug's extensions are cached under the real home; keep looking there.
            if std::env::var_os("LCG_LBUG_HOME").is_none() {
                if let Some(home) = std::env::var_os("HOME") {
                    cmd.env("LCG_LBUG_HOME", home);
                }
            }
            cmd.env("HOME", self.dir.path())
                .env("LCG_DB_PATH", "~/t.db");
        }
        cmd
    }

    /// Starts the service, reads `knowledge_status`, and stops it. Returns the status result and
    /// everything the service logged.
    fn start(&self) -> (Value, String) {
        let log_path = self.dir.path().join("stderr.log");
        let socket = self.dir.path().join("s.sock");
        let _ = std::fs::remove_file(&socket);
        let mut cmd = self.command();
        cmd.stderr(Stdio::from(std::fs::File::create(&log_path).unwrap()));
        let mut child = ChildGuard::spawn(cmd);

        let deadline = Instant::now() + Duration::from_secs(60);
        let mut stream = loop {
            if let Ok(stream) = UnixStream::connect(&socket) {
                break stream;
            }
            let log = || std::fs::read_to_string(&log_path).unwrap_or_default();
            assert!(
                child.try_wait().unwrap().is_none(),
                "service exited: {}",
                log()
            );
            assert!(Instant::now() < deadline, "service not ready: {}", log());
            std::thread::sleep(Duration::from_millis(50));
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        let request =
            json!({"jsonrpc": "2.0", "id": 1, "method": "knowledge_status", "params": {}});
        writeln!(stream, "{request}").unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        assert!(response.get("result").is_some(), "{response}");

        // SIGTERM, so the database is closed and checkpointed before it is read again.
        let _ = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status();
        child.wait().unwrap();
        (
            response["result"].clone(),
            std::fs::read_to_string(&log_path).unwrap(),
        )
    }

    fn set_aside(&self, infix: &str) -> Vec<PathBuf> {
        let prefix = format!("t.db{infix}");
        std::fs::read_dir(self.dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&prefix))
            })
            .collect()
    }

    /// Entity names, sorted, read from the database after the service has stopped.
    fn entity_names(&self) -> Vec<String> {
        let db = Db::open(self.file("").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        let mut names: Vec<String> = conn
            .cypher_query("MATCH (e:Entity) RETURN e.name")
            .unwrap()
            .into_iter()
            .map(|mut row| row.remove(0))
            .collect();
        names.sort();
        names
    }

    /// Rows of the `RELATES_TO` rel table, three per relationship. It has no key, so a line
    /// replayed twice shows up here and nowhere in the node counts.
    fn relates_to_rows(&self) -> String {
        let db = Db::open(self.file("").to_str().unwrap()).unwrap();
        let conn = db.connect().unwrap();
        conn.cypher_query("MATCH ()-[r:RELATES_TO]->() RETURN count(r)")
            .unwrap()
            .remove(0)
            .remove(0)
    }
}

fn names(extra: &[&str]) -> Vec<String> {
    let mut names: Vec<String> = ["Alice", "Bob", "Carol", "München", "Otto", "Zürich", "東京"]
        .iter()
        .chain(extra)
        .map(|s| s.to_string())
        .collect();
    names.sort();
    names
}

fn assert_counts(status: &Value, entities: u64, episodes: u64, log: &str) {
    assert_eq!(status["entity_count"], entities, "{status}\n{log}");
    assert_eq!(status["episode_count"], episodes, "{status}\n{log}");
    assert_eq!(status["indices_built"], true, "{status}\n{log}");
}

/// SC-001 / SC-005: healthy on the first start, every row present, the frozen log kept under a new
/// name, and one log line saying what moved where.
#[test]
fn startup_recovers_the_frozen_log_state_by_itself() {
    for (fixture, extra, episodes, rows) in [
        ("frozen_checkpoint_db/frozen.tar.gz", &[][..], 3, "9"),
        (
            "frozen_checkpoint_db/frozen_with_active.tar.gz",
            &["Berlin", "Dave"][..],
            4,
            "12",
        ),
    ] {
        let ws = Workspace::extract(fixture);
        let frozen = std::fs::read(ws.file(".wal.checkpoint")).unwrap();

        let (status, log) = ws.start();

        assert_counts(&status, names(extra).len() as u64, episodes, &log);
        let aside = ws.set_aside(".wal.checkpoint.set-aside-");
        assert_eq!(aside.len(), 1, "{log}");
        assert_eq!(std::fs::read(&aside[0]).unwrap(), frozen);
        assert!(!ws.file(".wal.checkpoint").exists());
        assert!(ws.set_aside(".set-aside-").is_empty(), "no rebuild: {log}");
        assert!(ws.set_aside(".wal.corrupt-").is_empty(), "{log}");
        let moved: Vec<&str> = log
            .lines()
            .filter(|l| l.contains("moved the frozen lbug log"))
            .collect();
        assert_eq!(moved.len(), 1, "{log}");
        assert!(moved[0].contains(aside[0].to_str().unwrap()), "{moved:?}");
        assert_eq!(ws.entity_names(), names(extra));
        assert_eq!(ws.relates_to_rows(), rows);
    }
}

/// lbug expands a leading `~` itself, so nothing expands it before the service sees it (a JSON
/// client config, say). Recovery has to look for the database and its logs where lbug does.
#[test]
fn a_database_path_under_the_home_directory_is_recovered_in_place() {
    let mut ws = Workspace::extract("frozen_checkpoint_db/frozen.tar.gz");
    ws.db_path_under_home = true;

    let (status, log) = ws.start();

    assert_counts(&status, names(&[]).len() as u64, 3, &log);
    assert_eq!(ws.set_aside(".wal.checkpoint.set-aside-").len(), 1, "{log}");
    assert!(ws.set_aside(".set-aside-").is_empty(), "rebuilt: {log}");
    assert_eq!(ws.relates_to_rows(), "9", "{log}");
    assert!(!ws.dir.path().join("~").exists(), "a literal `~`: {log}");
}

/// FR-004: the catch-up replay from the workspace log still runs after the recovery.
#[test]
fn a_workspace_log_line_missing_from_the_database_is_replayed() {
    let ws = Workspace::extract("frozen_checkpoint_db/frozen.tar.gz");
    let group_dir = ws.dir.path().join("wal/liminis");
    let mut segments: Vec<PathBuf> = std::fs::read_dir(&group_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    segments.sort();
    // The first line creates an entity; write it again as a new one, after everything else.
    let first = std::fs::read_to_string(&segments[0]).unwrap();
    let mut line: Value = serde_json::from_str(first.lines().next().unwrap()).unwrap();
    line["seq"] = json!(1_000_000);
    line["params"]["uuid"] = json!("11111111-1111-4111-8111-111111111111");
    line["params"]["name"] = json!("Zoe");
    std::fs::write(
        group_dir.join("99999999_000000_000000_0000.jsonl"),
        format!("{line}\n"),
    )
    .unwrap();

    let (status, log) = ws.start();

    assert_counts(&status, names(&["Zoe"]).len() as u64, 3, &log);
    assert_eq!(ws.entity_names(), names(&["Zoe"]));
    assert_eq!(ws.relates_to_rows(), "9", "only the missing line: {log}");
}

/// SC-003: killed after the frozen log was moved and before the database was opened.
#[test]
fn a_start_after_an_interrupted_recovery_opens_normally() {
    let ws = Workspace::extract("frozen_checkpoint_db/frozen_with_active.tar.gz");
    let moved = ws.file(".wal.checkpoint.set-aside-20260101-000000");
    std::fs::rename(ws.file(".wal.checkpoint"), &moved).unwrap();

    let (status, log) = ws.start();

    assert_counts(&status, names(&["Berlin", "Dave"]).len() as u64, 4, &log);
    assert!(!log.contains("recovery:"), "{log}");
    assert!(moved.exists());
}

/// SC-004: a frozen log that does not end in a committed checkpoint is lbug's to replay. This one
/// is the uncheckpointed log of a killed 0.21.2 service, renamed.
#[test]
fn a_frozen_log_in_another_state_is_left_to_the_engine() {
    let ws = Workspace::extract("storage_v47_db/crashed.tar.gz");
    std::fs::rename(ws.file(".wal"), ws.file(".wal.checkpoint")).unwrap();

    let (status, log) = ws.start();

    assert_counts(&status, 6, 3, &log);
    assert!(!log.contains("recovery:"), "{log}");
    assert!(ws.set_aside(".wal.checkpoint.set-aside-").is_empty());
    assert!(ws.set_aside(".set-aside-").is_empty());
    assert!(ws.entity_names().contains(&"Carol".to_string()));
}

/// FR-010: no database file but leftover logs. An empty database must not be served.
#[test]
fn a_missing_database_file_is_rebuilt_from_the_workspace_log() {
    let ws = Workspace::extract("frozen_checkpoint_db/frozen.tar.gz");
    std::fs::remove_file(ws.file("")).unwrap();
    let frozen = std::fs::read(ws.file(".wal.checkpoint")).unwrap();

    let (status, log) = ws.start();

    assert_counts(&status, names(&[]).len() as u64, 3, &log);
    let aside = ws.set_aside(".set-aside-");
    assert_eq!(aside.len(), 1, "{log}");
    assert_eq!(
        std::fs::read(aside[0].join("t.db.wal.checkpoint")).unwrap(),
        frozen
    );
    assert_eq!(ws.entity_names(), names(&[]), "`Otto` is in `other`");
    assert_eq!(ws.relates_to_rows(), "9");
}

/// Standalone MCP mode starts the same way.
#[test]
fn standalone_mcp_startup_recovers_too() {
    let ws = Workspace::extract("frozen_checkpoint_db/frozen.tar.gz");
    let mut cmd = ws.command();
    cmd.args(["--mcp-stdio", "--scope=read"]);
    let mut client = McpClient::spawn(cmd);
    client.initialize();

    let status = client.call_tool("knowledge_status", json!({}));

    let status = &status["result"]["structuredContent"];
    assert_counts(status, names(&[]).len() as u64, 3, "standalone MCP");
    assert_eq!(ws.set_aside(".wal.checkpoint.set-aside-").len(), 1);
    client.shutdown();
}
