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
// (LadybugDB/ladybug#1553), a different bug, so that case has its own test, ignored there.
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
/// code page". Remove the `ignore` once lbug ships the upstream fix.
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
