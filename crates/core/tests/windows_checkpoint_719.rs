// Issue #719 / #930: on Windows, lbug <= 0.21.2 could silently corrupt STRING and INT8/UINT8
// column data at CHECKPOINT. MSVC's AVX2 `std::minmax_element` returned a wrong min/max for some
// byte arrays, so a column chunk that was *nearly* constant was stored as CONSTANT and its
// outliers were lost, with no error (LadybugDB/ladybug#1447; fixed by #1593, first released in lbug 0.23.0; lcg
// ships it in 0.24.1).
//
// This is the regression check: write, CHECKPOINT, reopen and require every value to read back
// exactly. `issue_byte_pattern_survives_checkpoint_and_reopen` uses the byte sequence reported in
// LadybugDB/ladybug#1447 (and pinned by upstream's own test), which is what trips the MSVC
// minmax; the nearly-constant tests are extra coverage and are not known to trigger it. It runs
// on every platform, but only Windows was ever affected, so a pass on macOS/Linux proves nothing
// about the fix -- the meaningful run is `windows.yml` and the maintainer's real-machine run.
// Databases are opened with lcg's production lbug configuration.
//
// The #719 checks use ASCII database paths. On Windows a non-ASCII path breaks CHECKPOINT itself
// (LadybugDB/ladybug#1553), a different bug, so that case has its own test, ignored there. lcg
// refuses such paths on Windows (issue #1080); the `refusal` module at the end checks that.
//
// Run alone: `cargo test -p lcg-core --test windows_checkpoint_719`.

use lbug::{Connection, Database, Value};
use lcg_core::lbug_config::LbugTuning;

/// Opens the database as the service does (ADR-0930 pins).
fn open(db_path: &std::path::Path) -> Database {
    Database::new(db_path, LbugTuning::default().system_config()).unwrap()
}

/// Rows written; > 2 chunks of 2048 so outliers land at chunk starts, ends and middles.
const N: i64 = 6000;

fn i8_at(i: i64) -> i8 {
    match i {
        _ if i % 97 == 0 => -128,
        _ if i % 89 == 0 => 127,
        _ => 0,
    }
}

/// Mostly-zero column with 255 outliers.
fn u8_at(i: i64) -> u8 {
    if i % 101 == 0 {
        255
    } else if i % 53 == 0 {
        1
    } else {
        0
    }
}

/// Mostly-255 column with a few 0 outliers (the inverse shape).
fn u8_hi_at(i: i64) -> u8 {
    if i % 211 == 0 {
        0
    } else {
        255
    }
}

fn s_at(i: i64) -> String {
    if i % 131 == 0 {
        format!("outlier-é-日本-{i}")
    } else if i % 2048 == 0 || i % 2048 == 2047 {
        "edge".to_string() // chunk boundaries
    } else {
        "same".to_string()
    }
}

/// Genuinely constant column: must still read back as the constant.
const CONST_S: &str = "constant-ünï";

fn write(db_path: &std::path::Path) {
    let db = open(db_path);
    let c = Connection::new(&db).unwrap();
    c.query(
        "CREATE NODE TABLE T(id INT64, i8 INT8, u8 UINT8, u8hi UINT8, s STRING, k STRING, \
         PRIMARY KEY(id))",
    )
    .unwrap();
    c.query("BEGIN TRANSACTION").unwrap();
    for i in 0..N {
        c.query(&format!(
            "CREATE (:T {{id: {i}, i8: CAST({} AS INT8), u8: CAST({} AS UINT8), \
             u8hi: CAST({} AS UINT8), s: '{}', k: '{CONST_S}'}})",
            i8_at(i),
            u8_at(i),
            u8_hi_at(i),
            s_at(i)
        ))
        .unwrap();
    }
    c.query("COMMIT").unwrap();
    c.query("CHECKPOINT").unwrap();
}

fn read_back_and_compare(db_path: &std::path::Path) {
    let db = open(db_path);
    let c = Connection::new(&db).unwrap();
    let rows: Vec<Vec<Value>> = c
        .query("MATCH (t:T) RETURN t.id, t.i8, t.u8, t.u8hi, t.s, t.k ORDER BY t.id")
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        rows.len(),
        N as usize,
        "row count changed across CHECKPOINT"
    );
    for (n, row) in rows.iter().enumerate() {
        let i = n as i64;
        assert!(
            matches!(&row[0], Value::Int64(v) if *v == i),
            "id at {i}: {:?}",
            row[0]
        );
        assert!(
            matches!(&row[1], Value::Int8(v) if *v == i8_at(i)),
            "i8 at {i}: {:?}",
            row[1]
        );
        assert!(
            matches!(&row[2], Value::UInt8(v) if *v == u8_at(i)),
            "u8 at {i}: {:?}",
            row[2]
        );
        assert!(
            matches!(&row[3], Value::UInt8(v) if *v == u8_hi_at(i)),
            "u8hi at {i}: {:?}",
            row[3]
        );
        assert!(
            matches!(&row[4], Value::String(v) if *v == s_at(i)),
            "s at {i}: {:?}",
            row[4]
        );
        assert!(
            matches!(&row[5], Value::String(v) if v == CONST_S),
            "k at {i}: {:?}",
            row[5]
        );
    }
}

#[test]
fn nearly_constant_columns_survive_checkpoint_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    // A space in the workspace path (#1496 / #1534).
    let root = dir.path().join("lcg 719");
    std::fs::create_dir_all(&root).unwrap();
    let db_path = root.join("t.db");

    write(&db_path);
    read_back_and_compare(&db_path);
}

/// Same data, but the checkpoint is the one a clean close performs (no explicit CHECKPOINT
/// statement), then a *second* reopen: guards a value that only goes wrong on the second read.
#[test]
fn nearly_constant_columns_survive_close_checkpoint_and_two_reopens() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("t.db");
    {
        let db = open(&db_path);
        let c = Connection::new(&db).unwrap();
        c.query(
            "CREATE NODE TABLE T(id INT64, i8 INT8, u8 UINT8, u8hi UINT8, s STRING, k STRING, \
             PRIMARY KEY(id))",
        )
        .unwrap();
        c.query("BEGIN TRANSACTION").unwrap();
        for i in 0..N {
            c.query(&format!(
                "CREATE (:T {{id: {i}, i8: CAST({} AS INT8), u8: CAST({} AS UINT8), \
                 u8hi: CAST({} AS UINT8), s: '{}', k: '{CONST_S}'}})",
                i8_at(i),
                u8_at(i),
                u8_hi_at(i),
                s_at(i)
            ))
            .unwrap();
        }
        c.query("COMMIT").unwrap();
    }
    read_back_and_compare(&db_path);
    read_back_and_compare(&db_path);
}

/// The reported trigger: `"ab" * 8192` followed by `"second"`, once as the bytes of a STRING
/// column and once value by value in UINT8 and INT8 columns. An affected build takes the chunk's
/// min and max to both be 97, stores it as CONSTANT and reads back all `a`.
#[test]
fn issue_byte_pattern_survives_checkpoint_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    // A space in the workspace path (#1496 / #1534).
    let root = dir.path().join("lcg 719");
    std::fs::create_dir_all(&root).unwrap();
    let db_path = root.join("t.db");

    let long = "ab".repeat(8192);
    let bytes: Vec<u8> = long.bytes().chain("second".bytes()).collect();
    {
        let db = open(&db_path);
        let c = Connection::new(&db).unwrap();
        c.query("CREATE NODE TABLE S(id INT64, s STRING, PRIMARY KEY(id))")
            .unwrap();
        c.query("CREATE NODE TABLE B(id INT64, u8 UINT8, i8 INT8, PRIMARY KEY(id))")
            .unwrap();
        c.query("BEGIN TRANSACTION").unwrap();
        c.query(&format!("CREATE (:S {{id: 1, s: '{long}'}})"))
            .unwrap();
        c.query("CREATE (:S {id: 2, s: 'second'})").unwrap();
        for (i, b) in bytes.iter().enumerate() {
            c.query(&format!(
                "CREATE (:B {{id: {i}, u8: CAST({b} AS UINT8), i8: CAST({b} AS INT8)}})"
            ))
            .unwrap();
        }
        c.query("COMMIT").unwrap();
        c.query("CHECKPOINT").unwrap();
    }

    let db = open(&db_path);
    let c = Connection::new(&db).unwrap();
    let strings: Vec<Vec<Value>> = c
        .query("MATCH (t:S) RETURN t.s ORDER BY t.id")
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(strings.len(), 2);
    // Not `assert_eq!`: a failure must not print 16 KiB twice.
    assert!(
        matches!(&strings[0][0], Value::String(v) if *v == long),
        "long STRING changed across CHECKPOINT"
    );
    assert!(
        matches!(&strings[1][0], Value::String(v) if v == "second"),
        "s: {:?}",
        strings[1][0]
    );

    let rows: Vec<Vec<Value>> = c
        .query("MATCH (t:B) RETURN t.u8, t.i8 ORDER BY t.id")
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        rows.len(),
        bytes.len(),
        "row count changed across CHECKPOINT"
    );
    for (i, (row, b)) in rows.iter().zip(&bytes).enumerate() {
        assert!(
            matches!(&row[0], Value::UInt8(v) if v == b),
            "u8 at {i}: {:?}",
            row[0]
        );
        assert!(
            matches!(&row[1], Value::Int8(v) if *v == *b as i8),
            "i8 at {i}: {:?}",
            row[1]
        );
    }
}

/// A non-ASCII database path: create, write, CHECKPOINT, close, reopen, read back. On Windows,
/// lbug 0.24.1 passes the frozen WAL's path through the ANSI code page during checkpoint cleanup,
/// so CHECKPOINT fails with "No mapping for the Unicode character exists in the target multi-byte
/// code page". Remove the `ignore` once lbug ships the upstream fix, and remove
/// `lcg_core::db_path_guard` (issue #1080) with the `refusal` module below at the same time.
#[test]
#[cfg_attr(
    windows,
    ignore = "LadybugDB/ladybug#1553: a non-ASCII database path breaks CHECKPOINT on Windows"
)]
fn non_ascii_database_path_survives_checkpoint_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("lcg 719 データ");
    std::fs::create_dir_all(&root).unwrap();
    let db_path = root.join("t.db");

    {
        let db = open(&db_path);
        let c = Connection::new(&db).unwrap();
        c.query("CREATE NODE TABLE P(id INT64, s STRING, PRIMARY KEY(id))")
            .unwrap();
        c.query("CREATE (:P {id: 1, s: 'データ'})").unwrap();
        c.query("CHECKPOINT").unwrap();
    }

    let db = open(&db_path);
    let c = Connection::new(&db).unwrap();
    let rows: Vec<Vec<Value>> = c
        .query("MATCH (p:P) RETURN p.s")
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(rows.len(), 1);
    assert!(
        matches!(&rows[0][0], Value::String(v) if v == "データ"),
        "s: {:?}",
        rows[0][0]
    );
}

/// Issue #1080: lcg refuses a database path that lbug cannot handle on Windows, before anything
/// is created, moved or deleted. Remove with `lcg_core::db_path_guard`.
#[cfg(windows)]
mod refusal {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Arc;

    use lcg_core::app_state::AppState;
    use lcg_core::db::Db;
    use lcg_core::embedding_cache::EmbedderContext;
    use lcg_core::ipc::IpcRequest;
    use lcg_core::telemetry::{NoopSink, TelemetrySink};
    use lcg_core::{
        handlers, EmbeddingCache, Error, MockExtractor, TestEmbedder, DEFAULT_GROUP_ID,
    };
    use serde_json::{json, Value};

    const DIM: usize = 8;

    fn assert_refusal(message: &str, db_path: &Path) {
        assert!(message.contains("unsupported database path"), "{message}");
        assert!(
            message.contains(&db_path.display().to_string()),
            "{message}"
        );
        assert!(message.contains("only ASCII characters"), "{message}");
        assert!(
            message.contains("LadybugDB/ladybug/issues/1553"),
            "{message}"
        );
    }

    fn open_error(db_path: &Path) -> String {
        match Db::open(db_path.to_str().unwrap()) {
            Ok(_) => panic!("Db::open accepted {}", db_path.display()),
            Err(e @ Error::UnsupportedDatabasePath { .. }) => e.to_string(),
            Err(e) => panic!("unexpected error for {}: {e}", db_path.display()),
        }
    }

    /// Every entry under `root`: relative path to bytes (empty for a directory).
    fn snapshot(root: &Path) -> BTreeMap<String, Vec<u8>> {
        fn walk(dir: &Path, root: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let name = path.strip_prefix(root).unwrap().display().to_string();
                if path.is_dir() {
                    out.insert(name, Vec::new());
                    walk(&path, root, out);
                } else {
                    out.insert(name, std::fs::read(&path).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(root, root, &mut out);
        out
    }

    #[test]
    fn open_is_refused_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        for (folder, file) in [("データ", "t.db"), ("José", "t.db"), ("ascii", "café.db")] {
            let root = dir.path().join(folder);
            std::fs::create_dir(&root).unwrap();
            let db_path = root.join(file);
            assert_refusal(&open_error(&db_path), &db_path);
            assert_eq!(snapshot(&root), BTreeMap::new(), "{folder}/{file}");
        }
    }

    fn state(db: Option<Arc<Db>>, db_path: &Path, wal_root: &Path) -> Arc<AppState> {
        let mut state = AppState::from_env(
            Arc::new(NoopSink),
            db,
            None,
            db_path.to_str().unwrap().to_string(),
            Arc::new(TestEmbedder::new(DIM)),
            "test".to_string(),
            Arc::new(MockExtractor),
            Arc::new(EmbeddingCache::new()),
        );
        state.wal_root = Some(wal_root.to_path_buf());
        Arc::new(state)
    }

    async fn call(state: &Arc<AppState>, method: &str, params: Value) -> Value {
        let req = IpcRequest {
            jsonrpc: "2.0".to_string(),
            id: json!(1),
            method: method.to_string(),
            params,
        };
        let response = handlers::dispatch(req, Arc::clone(state), None).await;
        serde_json::to_value(response).unwrap()
    }

    #[tokio::test]
    async fn recovery_and_clear_leave_existing_files_alone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("データ");
        let wal_root = root.join("wal");
        std::fs::create_dir_all(wal_root.join(DEFAULT_GROUP_ID)).unwrap();
        std::fs::write(wal_root.join(DEFAULT_GROUP_ID).join("001.jsonl"), b"{}").unwrap();
        for name in ["t.db", "t.db.wal", "t.db.lock", "t.db.pre-x-backup"] {
            std::fs::write(root.join(name), name).unwrap();
        }
        let db_path = root.join("t.db");
        let before = snapshot(&root);

        assert_refusal(&open_error(&db_path), &db_path);
        assert_eq!(snapshot(&root), before, "Db::open");

        let embedder_ctx = EmbedderContext {
            embedder: Arc::new(TestEmbedder::new(DIM)),
            model: "test".to_string(),
            cache: Arc::new(EmbeddingCache::new()),
        };
        let sink: Arc<dyn TelemetrySink> = Arc::new(NoopSink);
        match lcg_core::recovery::run_full_recovery_sequence(
            db_path.to_str().unwrap(),
            DEFAULT_GROUP_ID,
            &wal_root,
            DIM,
            sink,
            embedder_ctx,
        ) {
            Ok(_) => panic!("recovery accepted a refused path"),
            Err(e) => assert_refusal(&e.to_string(), &db_path),
        }
        assert_eq!(snapshot(&root), before, "run_full_recovery_sequence");

        let degraded = state(None, &db_path, &wal_root);
        for strategy in [
            "drop_lbug_wal",
            "rebuild_from_workspace_wal",
            "restore_from_backup",
        ] {
            let response = call(
                &degraded,
                "knowledge_recover",
                json!({ "strategy": strategy }),
            )
            .await;
            assert_refusal(
                response["error"]["message"].as_str().unwrap_or_default(),
                &db_path,
            );
            assert_eq!(snapshot(&root), before, "knowledge_recover {strategy}");
        }
        let response = call(&degraded, "knowledge_recover_full", json!({})).await;
        assert_eq!(response["result"]["success"], false, "{response}");
        assert_refusal(
            response["result"]["error"].as_str().unwrap_or_default(),
            &db_path,
        );
        assert_eq!(snapshot(&root), before, "knowledge_recover_full");

        // `knowledge_clear_all` needs an open database, so give it an unrelated one at an ASCII
        // path while `db_path` names the refused one.
        let other = dir.path().join("other.db");
        let open = Arc::new(Db::open(other.to_str().unwrap()).unwrap());
        let healthy = state(Some(open), &db_path, &wal_root);
        for preserve_wal in [true, false] {
            let response = call(
                &healthy,
                "knowledge_clear_all",
                json!({ "confirm": true, "preserve_wal": preserve_wal }),
            )
            .await;
            assert_refusal(
                response["error"]["message"].as_str().unwrap_or_default(),
                &db_path,
            );
            assert_eq!(
                snapshot(&root),
                before,
                "knowledge_clear_all {preserve_wal}"
            );
            assert!(
                healthy.db.load_full().is_some(),
                "the open handle was dropped"
            );
        }
    }

    #[test]
    fn ascii_path_with_a_space_is_unaffected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("lcg 1080");
        std::fs::create_dir(&root).unwrap();
        let db_path = root.join("t.db");
        let db_path = db_path.to_str().unwrap();

        {
            let db = Db::open(db_path).unwrap();
            let conn = db.connect().unwrap();
            conn.run_cypher("CREATE NODE TABLE P(id INT64, s STRING, PRIMARY KEY(id))")
                .unwrap();
            conn.run_cypher("CREATE (:P {id: 1, s: 'kept'})").unwrap();
            conn.run_cypher("CHECKPOINT").unwrap();
        }

        let db = Db::open(db_path).unwrap();
        let rows = db
            .connect()
            .unwrap()
            .cypher_query("MATCH (p:P) RETURN p.s")
            .unwrap();
        assert_eq!(rows, vec![vec!["kept".to_string()]]);
    }
}

/// Issue #1088: recovery must not move a database that is held open. lbug opens it with
/// `FILE_SHARE_DELETE`, so a rename would succeed and only the lock probe stops it.
#[cfg(windows)]
mod held_database {
    use lcg_core::db::Db;
    use lcg_core::db_files::held_by_another_process;

    #[test]
    fn a_held_database_is_detected_and_a_closed_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("t.db").to_str().unwrap().to_string();

        let db = Db::open(&db_path).unwrap();
        assert!(held_by_another_process(&db_path), "lbug holds its lock");
        drop(db);
        assert!(!held_by_another_process(&db_path), "closed");

        // A failed open must not leave a lock behind, or it would block the rebuild that follows.
        std::fs::write(&db_path, b"not a database".repeat(1024)).unwrap();
        assert!(Db::open(&db_path).is_err());
        assert!(!held_by_another_process(&db_path), "after a failed open");
    }
}
