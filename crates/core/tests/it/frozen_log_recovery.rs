// Issue #1088: a database left by lbug 0.21.2 with a frozen log (`<db>.wal.checkpoint`) that ends
// in a committed checkpoint and no shadow file must recover without anything being deleted, and no
// recovery or rebuild path may destroy the only copy of a database.
//
// Fixtures: `tests/fixtures/frozen_checkpoint_db/`, written by the published 0.25.0 release (see its
// README). Startup behaviour is covered in crates/service/tests/it/frozen_log_recovery.rs.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwapOption;
use lcg_core::{
    app_state::{AppState, OntologyDriftState},
    db::Db,
    dedup_adapter::PassthroughDedupAdapter,
    embedder::MockEmbedder,
    error::{is_missing_shadow_checkpoint_error, is_recoverable_open_error},
    extractor::MockExtractor,
    handlers,
    ipc::IpcRequest,
    telemetry::{CaptureSink, TelemetrySink},
    TelemetryEvent,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

/// The fixtures' embedding dimension.
const DIM: usize = 768;

// ── Fixtures ─────────────────────────────────────────────────────────────────

struct Fixture {
    dir: TempDir,
    db_path: String,
    wal_root: PathBuf,
}

impl Fixture {
    fn extract(name: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let archive = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/frozen_checkpoint_db")
            .join(name);
        let status = std::process::Command::new("tar")
            .arg("-xzf")
            .arg(&archive)
            .arg("-C")
            .arg(dir.path())
            .status()
            .expect("failed to invoke tar");
        assert!(status.success(), "could not extract {}", archive.display());
        let db_path = dir.path().join("t.db").to_str().unwrap().to_string();
        let wal_root = dir.path().join("wal");
        Self {
            dir,
            db_path,
            wal_root,
        }
    }

    fn file(&self, suffix: &str) -> PathBuf {
        PathBuf::from(format!("{}{suffix}", self.db_path))
    }

    fn bytes(&self, suffix: &str) -> Vec<u8> {
        std::fs::read(self.file(suffix)).unwrap()
    }

    /// Entries beside the database whose name starts with `t.db` followed by `infix`.
    fn set_aside(&self, infix: &str) -> Vec<PathBuf> {
        let prefix = format!("t.db{infix}");
        let mut found: Vec<PathBuf> = std::fs::read_dir(self.dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&prefix))
            })
            .collect();
        found.sort();
        found
    }

    /// The single set-aside frozen log.
    fn set_aside_frozen_log(&self) -> PathBuf {
        let found = self.set_aside(".wal.checkpoint.set-aside-");
        assert_eq!(found.len(), 1, "{found:?}");
        found[0].clone()
    }

    /// The single set-aside database directory.
    fn set_aside_database(&self) -> PathBuf {
        let found = self.set_aside(".set-aside-");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].is_dir());
        found[0].clone()
    }

    fn state(&self, db: Option<Db>, wal_root: PathBuf) -> (Arc<AppState>, Arc<CaptureSink>) {
        let sink = Arc::new(CaptureSink::new());
        let reason = db.is_none().then(|| "lbug_wal_corrupt".to_string());
        let indices_built = db.is_some();
        let state = Arc::new(AppState {
            db: ArcSwapOption::from(db.map(Arc::new)),
            degraded_reason: Arc::new(Mutex::new(reason)),
            embedder: Arc::new(MockEmbedder::new(DIM)),
            extractor: Arc::new(MockExtractor),
            dedup: Arc::new(PassthroughDedupAdapter),
            write_lock: Arc::new(RwLock::new(())),
            sink: Arc::clone(&sink) as Arc<dyn TelemetrySink>,
            db_path: self.db_path.clone(),
            wal_root: Some(wal_root),
            wal_max_events_per_file: 10_000,
            wal_max_bytes_per_file: 5 * 1024 * 1024,
            embedding_model: "mock".to_string(),
            wal_writers: Arc::new(Mutex::new(HashMap::new())),
            active_writes: Arc::new(AtomicUsize::new(0)),
            rebuild_jobs: Arc::new(Mutex::new(HashMap::new())),
            ingest_jobs: Default::default(),
            workspace_root: None,
            indices_built: Arc::new(AtomicBool::new(indices_built)),
            cancel_token: CancellationToken::new(),
            cancelled_chunks: Arc::new(AtomicUsize::new(0)),
            ontology: None,
            ontology_drift: Arc::new(Mutex::new(OntologyDriftState::default())),
            group_ontologies: Arc::new(Mutex::new(HashMap::new())),
            search_stages: Default::default(),
            chunk_inflight: Default::default(),
            embedding_cache: Arc::new(lcg_core::EmbeddingCache::new()),
        });
        (state, sink)
    }

    fn degraded(&self) -> (Arc<AppState>, Arc<CaptureSink>) {
        self.state(None, self.wal_root.clone())
    }

    /// A healthy engine over this fixture: the frozen log is taken out of the way by hand first.
    fn healthy(&self, wal_root: PathBuf) -> (Arc<AppState>, Arc<CaptureSink>) {
        std::fs::remove_file(self.file(".wal.checkpoint")).unwrap();
        let db = Db::open(&self.db_path).unwrap();
        {
            let conn = db.connect().unwrap();
            conn.init_schema(DIM).unwrap();
            conn.build_indices_and_constraints().unwrap();
        }
        self.state(Some(db), wal_root)
    }
}

// ── Contents ─────────────────────────────────────────────────────────────────

const CHECKPOINTED: &[&str] = &["Alice", "Bob", "Carol", "München", "Otto", "Zürich", "東京"];
const ACTIVE_LOG_ONLY: &[&str] = &["Berlin", "Dave"];

#[derive(Debug, PartialEq)]
struct Contents {
    entities: BTreeSet<String>,
    episodes: BTreeSet<String>,
    relationships: u64,
    /// `RELATES_TO` rows: lbug's rel tables have no key that would refuse a second copy.
    relates_to_rows: u64,
}

fn expected(with_active: bool) -> Contents {
    let mut entities: BTreeSet<String> = CHECKPOINTED.iter().map(|s| s.to_string()).collect();
    let mut episodes: BTreeSet<String> = ["ep-ascii", "ep-nonascii", "ep-wal"]
        .into_iter()
        .map(String::from)
        .collect();
    let mut relationships = 3;
    if with_active {
        entities.extend(ACTIVE_LOG_ONLY.iter().map(|s| s.to_string()));
        episodes.insert("ep-active".to_string());
        relationships = 4;
    }
    Contents {
        entities,
        episodes,
        relationships,
        // Per relationship: the direct edge and the two hops through its node.
        relates_to_rows: relationships * 3,
    }
}

fn contents_of(db: &Db) -> Contents {
    let conn = db.connect().unwrap();
    let column = |cypher: &str| -> Vec<String> {
        conn.cypher_query(cypher)
            .unwrap()
            .into_iter()
            .map(|mut r| r.remove(0))
            .collect()
    };
    let names = column("MATCH (e:Entity) RETURN e.name");
    let uuids = column("MATCH (e:Episodic) RETURN e.uuid");
    // No duplicates from the catch-up replay.
    let contents = Contents {
        entities: names.iter().cloned().collect(),
        episodes: uuids.iter().cloned().collect(),
        relationships: conn.count_relates_to_edges().unwrap(),
        relates_to_rows: column("MATCH ()-[r:RELATES_TO]->() RETURN count(r)")[0]
            .parse()
            .unwrap(),
    };
    assert_eq!(contents.entities.len(), names.len(), "{names:?}");
    assert_eq!(contents.episodes.len(), uuids.len(), "{uuids:?}");
    contents
}

fn contents(state: &AppState) -> Contents {
    contents_of(&state.db.load_full().expect("engine should be healthy"))
}

async fn dispatch(state: &Arc<AppState>, method: &str, params: Value) -> Value {
    let request = IpcRequest {
        jsonrpc: "2.0".to_string(),
        id: json!(1),
        method: method.to_string(),
        params,
    };
    let response = handlers::dispatch(request, Arc::clone(state), None).await;
    let response = serde_json::to_value(response).unwrap();
    assert!(response.get("result").is_some(), "{response}");
    response["result"].clone()
}

async fn recover(state: &Arc<AppState>, strategy: &str) -> Value {
    dispatch(state, "knowledge_recover", json!({ "strategy": strategy })).await
}

fn phases(sink: &CaptureSink) -> Vec<String> {
    sink.events()
        .into_iter()
        .filter_map(|e| match e {
            TelemetryEvent::WalAutoRecovery { phase, .. } => Some(phase),
            _ => None,
        })
        .collect()
}

// ── The state itself ─────────────────────────────────────────────────────────

/// Guards the fixtures and the wording the recovery matches: a lbug bump that changes either shows
/// up here.
#[test]
fn the_engine_refuses_the_fixtures_with_the_matched_wording() {
    for name in ["frozen.tar.gz", "frozen_with_active.tar.gz"] {
        let fixture = Fixture::extract(name);
        assert!(!fixture.file(".shadow").exists());
        let frozen = fixture.bytes(".wal.checkpoint");

        let err = match Db::open(&fixture.db_path) {
            Ok(_) => panic!("{name}: the engine should refuse this state"),
            Err(e) => e.to_string(),
        };

        assert!(is_missing_shadow_checkpoint_error(&err), "{name}: {err}");
        assert!(is_recoverable_open_error(&err), "{name}: {err}");
        assert_eq!(
            fixture.bytes(".wal.checkpoint"),
            frozen,
            "the failed open left it alone"
        );
    }
}

// ── Each recovery method on the state ────────────────────────────────────────

/// `drop_lbug_wal` sets aside the frozen log only; an active log is kept and replayed.
#[tokio::test(flavor = "multi_thread")]
async fn drop_lbug_wal_sets_aside_only_the_frozen_log() {
    for (name, with_active) in [
        ("frozen.tar.gz", false),
        ("frozen_with_active.tar.gz", true),
    ] {
        let fixture = Fixture::extract(name);
        let frozen = fixture.bytes(".wal.checkpoint");
        let (state, sink) = fixture.degraded();

        let result = recover(&state, "drop_lbug_wal").await;

        assert_eq!(result["success"], true, "{name}: {result}");
        assert_eq!(result["restart_required"], false);
        assert_eq!(contents(&state), expected(with_active), "{name}");
        assert_eq!(
            std::fs::read(fixture.set_aside_frozen_log()).unwrap(),
            frozen
        );
        assert!(!fixture.file(".wal.checkpoint").exists());
        assert!(fixture.set_aside(".wal.corrupt-").is_empty(), "{name}");
        assert_eq!(phases(&sink), ["files_set_aside"], "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn knowledge_recover_full_recovers_without_a_rebuild() {
    for (name, with_active) in [
        ("frozen.tar.gz", false),
        ("frozen_with_active.tar.gz", true),
    ] {
        let fixture = Fixture::extract(name);
        let frozen = fixture.bytes(".wal.checkpoint");
        let (state, sink) = fixture.degraded();

        let result = dispatch(&state, "knowledge_recover_full", json!({})).await;

        assert_eq!(result["success"], true, "{name}: {result}");
        assert_eq!(contents(&state), expected(with_active), "{name}");
        assert_eq!(
            std::fs::read(fixture.set_aside_frozen_log()).unwrap(),
            frozen
        );
        assert!(fixture.set_aside(".set-aside-").is_empty(), "no rebuild");
        let phases = phases(&sink);
        assert!(
            phases.contains(&"files_set_aside".to_string()),
            "{phases:?}"
        );
        assert!(
            phases.contains(&"checkpoint_drop_complete".to_string()),
            "{phases:?}"
        );
        assert!(
            !phases.contains(&"fallback_triggered".to_string()),
            "{phases:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rebuild_from_workspace_wal_keeps_the_old_files() {
    for (name, with_active) in [
        ("frozen.tar.gz", false),
        ("frozen_with_active.tar.gz", true),
    ] {
        let fixture = Fixture::extract(name);
        let db = fixture.bytes("");
        let frozen = fixture.bytes(".wal.checkpoint");
        let (state, _sink) = fixture.degraded();

        let result = recover(&state, "rebuild_from_workspace_wal").await;

        assert_eq!(result["success"], true, "{name}: {result}");
        // Every row held in the workspace log, in every group.
        assert_eq!(contents(&state), expected(with_active), "{name}");
        let aside = fixture.set_aside_database();
        assert_eq!(std::fs::read(aside.join("t.db")).unwrap(), db);
        assert_eq!(
            std::fs::read(aside.join("t.db.wal.checkpoint")).unwrap(),
            frozen
        );
        assert_eq!(aside.join("t.db.wal").exists(), with_active);
        assert!(!fixture.file(".wal.checkpoint").exists());
    }
}

/// The workspace log was reset since the database was built from it: replaying it would add a
/// different stream (or these rows again) on top, and would hide the reset.
#[tokio::test(flavor = "multi_thread")]
async fn the_catch_up_does_not_replay_a_reset_workspace_log() {
    let fixture = Fixture::extract("frozen.tar.gz");
    let group_dir = fixture.wal_root.join("liminis");
    std::fs::write(
        group_dir.join(".wal-generation.json"),
        r#"{"generation":"republished"}"#,
    )
    .unwrap();
    // A line past the recorded position, so that a replay would show: the log's first line (it
    // creates an entity) again, as a new entity.
    let segment = std::fs::read_dir(&group_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .min()
        .unwrap();
    let first = std::fs::read_to_string(segment).unwrap();
    let mut line: Value = serde_json::from_str(first.lines().next().unwrap()).unwrap();
    line["seq"] = json!(1_000_000);
    line["params"]["uuid"] = json!("11111111-1111-4111-8111-111111111111");
    line["params"]["name"] = json!("Zoe");
    std::fs::write(
        group_dir.join("99999999_000000_000000_0000.jsonl"),
        format!("{line}\n"),
    )
    .unwrap();
    let (state, sink) = fixture.degraded();

    // Twice: the first recovery must leave the recorded position showing the reset.
    for _ in 0..2 {
        let result = dispatch(&state, "knowledge_recover_full", json!({})).await;
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(result["mutations_replayed"], 0, "{result}");
        assert_eq!(contents(&state), expected(false));
        state.db.store(None);
    }

    let reasons: Vec<String> = sink
        .events()
        .into_iter()
        .filter_map(|e| match e {
            TelemetryEvent::WalAutoRecovery {
                phase,
                cursor_reason,
                ..
            } if phase == "cursor_derived" => cursor_reason,
            _ => None,
        })
        .collect();
    assert_eq!(reasons, ["generation_mismatch", "generation_mismatch"]);
}

// ── A healthy engine ─────────────────────────────────────────────────────────

/// Both strategies close the live database before they touch its files.
#[tokio::test(flavor = "multi_thread")]
async fn recover_strategies_work_on_a_healthy_engine() {
    for strategy in ["drop_lbug_wal", "rebuild_from_workspace_wal"] {
        let fixture = Fixture::extract("frozen.tar.gz");
        let (state, _sink) = fixture.healthy(fixture.wal_root.clone());

        let result = recover(&state, strategy).await;

        assert_eq!(result["success"], true, "{strategy}: {result}");
        assert_eq!(contents(&state), expected(false), "{strategy}");
        assert!(state.indices_built.load(Ordering::Acquire));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn recover_gives_up_without_moving_anything_while_the_database_is_in_use() {
    let fixture = Fixture::extract("frozen.tar.gz");
    let (state, _sink) = fixture.healthy(fixture.wal_root.clone());
    let in_use = state.db.load_full().unwrap();

    let result = recover(&state, "rebuild_from_workspace_wal").await;

    assert_eq!(result["success"], false, "{result}");
    assert!(
        result["error"].as_str().unwrap().contains("busy"),
        "{result}"
    );
    assert!(fixture.set_aside(".set-aside-").is_empty());
    drop(in_use);
    assert_eq!(contents(&state), expected(false));
}

// ── A rebuild that fails part-way ────────────────────────────────────────────

/// A WAL root that is a file: the new database has been created by the time the replay fails.
fn broken_wal_root(fixture: &Fixture) -> PathBuf {
    let path = fixture.dir.path().join("not-a-directory");
    std::fs::write(&path, b"x").unwrap();
    path
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_rebuild_puts_every_old_file_back() {
    let fixture = Fixture::extract("frozen_with_active.tar.gz");
    let before: Vec<Vec<u8>> = ["", ".wal", ".wal.checkpoint"]
        .iter()
        .map(|s| fixture.bytes(s))
        .collect();
    let (state, _sink) = fixture.state(None, broken_wal_root(&fixture));

    let result = recover(&state, "rebuild_from_workspace_wal").await;

    assert_eq!(result["success"], false, "{result}");
    let error = result["error"].as_str().unwrap();
    assert!(error.contains("was put back at"), "{error}");
    let after: Vec<Vec<u8>> = ["", ".wal", ".wal.checkpoint"]
        .iter()
        .map(|s| fixture.bytes(s))
        .collect();
    assert_eq!(after, before);
    assert!(fixture.set_aside(".set-aside-").is_empty());
    assert!(state.db.load_full().is_none(), "still degraded");

    // The same files still recover.
    let result = recover(&state, "drop_lbug_wal").await;
    assert_eq!(result["success"], true, "{result}");
    assert_eq!(contents(&state), expected(true));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_rebuild_on_a_healthy_engine_reopens_the_old_database() {
    let fixture = Fixture::extract("frozen.tar.gz");
    let (state, _sink) = fixture.healthy(broken_wal_root(&fixture));

    let result = recover(&state, "rebuild_from_workspace_wal").await;

    assert_eq!(result["success"], false, "{result}");
    assert_eq!(contents(&state), expected(false));
    assert!(state.indices_built.load(Ordering::Acquire));
    assert!(state.degraded_reason.lock().unwrap().is_none());
}

// ── Leftover companion files ─────────────────────────────────────────────────

/// A stale frozen log and shadow file beside a database must not affect the rebuilt one.
#[tokio::test(flavor = "multi_thread")]
async fn a_rebuild_is_not_affected_by_stale_companion_files() {
    let fixture = Fixture::extract("frozen.tar.gz");
    std::fs::write(fixture.file(".shadow"), b"stale shadow").unwrap();
    std::fs::write(fixture.file(".wal.checkpoint"), b"stale frozen log").unwrap();
    let (state, _sink) = fixture.degraded();

    let result = recover(&state, "rebuild_from_workspace_wal").await;

    assert_eq!(result["success"], true, "{result}");
    assert_eq!(contents(&state), expected(false));
    let aside = fixture.set_aside_database();
    assert_eq!(
        std::fs::read(aside.join("t.db.shadow")).unwrap(),
        b"stale shadow"
    );
    assert_eq!(
        std::fs::read(aside.join("t.db.wal.checkpoint")).unwrap(),
        b"stale frozen log"
    );
}

fn any_file_holds(dir: &Path, content: &[u8]) -> bool {
    std::fs::read_dir(dir).unwrap().any(|e| {
        let path = e.unwrap().path();
        if path.is_dir() {
            any_file_holds(&path, content)
        } else {
            std::fs::read(path).unwrap() == content
        }
    })
}

/// A frozen log that is not the recoverable state is never moved by the targeted recovery, and if
/// the database then has to be rebuilt it is kept.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_frozen_log_is_preserved() {
    let fixture = Fixture::extract("frozen.tar.gz");
    let garbage = b"not a lbug log at all, and long enough to be read as one".repeat(8);
    std::fs::write(fixture.file(".wal.checkpoint"), &garbage).unwrap();
    let (state, _sink) = fixture.degraded();

    let result = dispatch(&state, "knowledge_recover_full", json!({})).await;

    assert!(fixture.set_aside(".wal.checkpoint.set-aside-").is_empty());
    assert!(
        any_file_holds(fixture.dir.path(), &garbage),
        "the frozen log must survive: {result}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn restore_from_backup_preserves_the_current_files() {
    let fixture = Fixture::extract("frozen.tar.gz");
    // A backup of the checkpointed database, beside a current one with a frozen log and shadow.
    std::fs::copy(&fixture.db_path, fixture.file(".pre-test-backup")).unwrap();
    std::fs::write(fixture.file(".shadow"), b"current shadow").unwrap();
    let db = fixture.bytes("");
    let frozen = fixture.bytes(".wal.checkpoint");
    let (state, _sink) = fixture.degraded();

    let result = recover(&state, "restore_from_backup").await;

    assert_eq!(result["success"], true, "{result}");
    assert_eq!(contents(&state), expected(false));
    let aside = fixture.set_aside_database();
    assert_eq!(std::fs::read(aside.join("t.db")).unwrap(), db);
    assert_eq!(
        std::fs::read(aside.join("t.db.wal.checkpoint")).unwrap(),
        frozen
    );
    assert_eq!(
        std::fs::read(aside.join("t.db.shadow")).unwrap(),
        b"current shadow"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn restore_from_backup_without_a_backup_moves_nothing() {
    let fixture = Fixture::extract("frozen.tar.gz");
    let (state, _sink) = fixture.degraded();

    let result = recover(&state, "restore_from_backup").await;

    assert_eq!(result["success"], false, "{result}");
    assert!(fixture.set_aside(".set-aside-").is_empty());
    assert!(fixture.file(".wal.checkpoint").exists());
}

/// Also with the database file already gone: a leftover log must not stop the new one opening.
#[tokio::test(flavor = "multi_thread")]
async fn clear_all_removes_every_companion_file_and_keeps_set_aside_files() {
    for delete_database_file in [false, true] {
        let fixture = Fixture::extract("frozen.tar.gz");
        let frozen = fixture.bytes(".wal.checkpoint");
        let (state, _sink) = fixture.healthy(fixture.wal_root.clone());
        std::fs::write(fixture.file(".wal.checkpoint"), &frozen).unwrap();
        std::fs::write(fixture.file(".shadow"), b"stale shadow").unwrap();
        let earlier = fixture.file(".wal.checkpoint.set-aside-20260101-000000");
        std::fs::write(&earlier, b"kept").unwrap();
        if delete_database_file {
            std::fs::remove_file(&fixture.db_path).unwrap();
        }

        let result = dispatch(&state, "knowledge_clear_all", json!({ "confirm": true })).await;

        assert_eq!(result["success"], true, "{result}");
        assert_eq!(contents(&state).entities, BTreeSet::new());
        assert!(!fixture.file(".wal.checkpoint").exists());
        assert!(!fixture.file(".shadow").exists());
        assert_eq!(std::fs::read(&earlier).unwrap(), b"kept");
    }
}

// ── A missing database file ──────────────────────────────────────────────────

/// The automatic fallback: the reopen step moves the logs aside before the rebuild runs, so a
/// failed rebuild has to bring those back too, not only the database file.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_fallback_rebuild_also_puts_back_the_logs_the_reopen_moved() {
    let fixture = Fixture::extract("frozen_with_active.tar.gz");
    // A data file lbug cannot open, with or without the logs.
    std::fs::write(&fixture.db_path, vec![0xA5u8; 8192]).unwrap();
    let before: Vec<Vec<u8>> = ["", ".wal", ".wal.checkpoint"]
        .iter()
        .map(|s| fixture.bytes(s))
        .collect();
    let (state, sink) = fixture.state(None, broken_wal_root(&fixture));

    let result = dispatch(&state, "knowledge_recover_full", json!({})).await;

    assert!(phases(&sink).contains(&"fallback_triggered".to_string()));
    let after: Vec<Vec<u8>> = ["", ".wal", ".wal.checkpoint"]
        .iter()
        .map(|s| fixture.bytes(s))
        .collect();
    assert_eq!(after, before, "{result}");
    assert!(fixture.set_aside(".wal.corrupt-").is_empty(), "{result}");
    assert!(fixture.set_aside(".set-aside-").is_empty(), "{result}");
    let text = result.to_string();
    assert!(
        text.contains("moved aside before it were put back"),
        "{text}"
    );
}

/// What 0.25.0's failed rebuild leaves behind: logs, no database file.
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_database_with_leftovers_is_rebuilt_for_every_group() {
    let fixture = Fixture::extract("frozen.tar.gz");
    std::fs::remove_file(&fixture.db_path).unwrap();
    let frozen = fixture.bytes(".wal.checkpoint");
    let (state, sink) = fixture.degraded();

    let result = dispatch(&state, "knowledge_recover_full", json!({})).await;

    assert_eq!(result["success"], true, "{result}");
    assert_eq!(contents(&state), expected(false), "`Otto` is in `other`");
    assert_eq!(
        std::fs::read(fixture.set_aside_database().join("t.db.wal.checkpoint")).unwrap(),
        frozen
    );
    assert!(phases(&sink).contains(&"fallback_triggered".to_string()));
}

// ── Another process has the database ─────────────────────────────────────────

/// Set by the parent test to make [`holder_process`] hold that database open.
#[cfg(unix)]
const HOLD_ENV: &str = "LCG_TEST_HOLD_DB";

/// Not a test of its own: run as a child process by the test below.
#[cfg(unix)]
#[test]
fn holder_process() {
    use std::io::{Read, Write};

    let Ok(db_path) = std::env::var(HOLD_ENV) else {
        return;
    };
    let _db = Db::open(&db_path).unwrap();
    println!("holding");
    std::io::stdout().flush().unwrap();
    // Until the parent closes stdin.
    let _ = std::io::stdin().read_to_end(&mut Vec::new());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_moved_while_another_process_has_the_database() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    let fixture = Fixture::extract("frozen.tar.gz");
    std::fs::remove_file(fixture.file(".wal.checkpoint")).unwrap();
    let mut holder = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "frozen_log_recovery::holder_process",
            "--nocapture",
        ])
        .env(HOLD_ENV, &fixture.db_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(holder.stdout.take().unwrap()).lines();
    assert!(
        lines.any(|l| l.unwrap().contains("holding")),
        "the holder process did not open the database"
    );
    std::fs::write(fixture.file(".wal"), b"the other process's log").unwrap();
    let (state, _sink) = fixture.degraded();

    let mut results = Vec::new();
    for strategy in ["drop_lbug_wal", "rebuild_from_workspace_wal"] {
        results.push(recover(&state, strategy).await);
    }
    results.push(dispatch(&state, "knowledge_recover_full", json!({})).await);

    // Read before the holder exits: closing its database checkpoints, which removes the `.wal`.
    let moved_aside = [
        fixture.set_aside(".set-aside-"),
        fixture.set_aside(".wal.corrupt-"),
    ]
    .concat();
    let log_is_there = fixture.file(".wal").exists();
    drop(holder.stdin.take());
    holder.wait().unwrap();

    for result in results {
        assert_eq!(result["success"], false, "{result}");
        assert!(
            result["error"]
                .as_str()
                .unwrap()
                .contains("another process"),
            "{result}"
        );
    }
    assert!(moved_aside.is_empty(), "{moved_aside:?}");
    assert!(log_is_there);
}
