# ADR-0930: Bump lbug 0.21.2 → 0.24.1 — Audit of Upstream Changes and Decisions

**Status**: Accepted
**Date**: 2026-11-27, retargeted to 0.24.1 on 2026-12-30
**Issue**: #930 (implements #719; supersedes Dependabot #750)

## Context

On Windows, lbug's CHECKPOINT could silently corrupt STRING and INT8/UINT8 column data (#719,
LadybugDB/ladybug#1447): MSVC's AVX2 `std::minmax_element` returned a wrong min/max, so a column
chunk was stored as CONSTANT. The fix (LadybugDB/ladybug#1593) first shipped in lbug 0.23.0; the
0.22.x line does not contain it, so Dependabot's 0.21.2 → 0.22.3 bump (#750) was not enough.

This bump first targeted 0.23.0. The 0.23.0 and 0.23.1 crates do not build on Windows/MSVC: they
lack the `NOMINMAX` definition (LadybugDB/ladybug-rust#63), which the 0.24.1 crate has. lcg
therefore goes from 0.21.2 straight to **0.24.1**; no lcg release shipped with 0.23.x. 0.24.1 is
storage version **55** (0.21.2 is 47, 0.22.x is 49, 0.23.x is 53) and carries behaviour changes, so
the bump needed an audit and an upgrade-path proof rather than only a version change. This ADR
records the decisions. Extension bytes: see the addenda to
[ADR-0559](0559-bundle-lbug-extensions.md) and [ADR-0593](0593-pin-lbug-extension-bytes.md).

## Decision

Pin lbug `=0.24.1` (crate, `LBUG_VERSION`, `LBUG_CRATE_VERSION_VERIFIED_AGAINST`) with the
**0.24.0** extensions (`LBUG_EXTENSION_VERSION`, `LBUG_EXTENSION_HASHES`): the 0.24.1 core still
defines `LBUG_EXTENSION_VERSION="0.24.0"`, and `v0.24.1/` returns 404 on the CDN. Adapt as follows.

### Crate and build changes

| Change since the 0.21.2 crate | Decision |
|---|---|
| `QueryResult` yields `Result<Vec<Value>, ConversionError>` instead of `Vec<Value>`; a row that cannot be converted (decimal, interval, type mismatch) used to panic inside the crate. | **Adapted.** One choke point, `db::collect_rows`, maps `ConversionError` into `Error::Lbug`; every raw-`QueryResult` read in `Conn` goes through it. `Conn::query_cypher_raw` keeps its `Vec<Value>` item type (it now materialises eagerly) so the test and bench call sites are unchanged. A conversion failure is now an ordinary error, not a panic. |
| `lbug::Error` is `#[non_exhaustive]` with a new `ConversionError` variant. | No exhaustive match on it exists in lcg; `Error::Lbug(#[from] lbug::Error)` is unchanged. Nothing to do. |
| `SystemConfig` fields became `Option`; an unset field now defers to the **engine** default instead of the crate's old baked-in value (0.21.2: `auto_checkpoint`, `throw_on_wal_replay_failure`, `enable_checksums` all `true`, `enable_multi_writes` `false`). | **Pinned** — see the next section. |
| `build.rs`: the prebuilt cache key now includes the target OS and arch (`version-<v>-<os>-<arch>[-compat]`). | **Adapted.** `scripts/fetch-lbug-prebuilt.sh`, its self-test and `release.yml`'s staging assertion use the new key; see the addendum to [ADR-0690](0690-prefetch-and-cache-prebuilt-liblbug-for-release.md). With the old key the release build would have downloaded again, with no retry. |
| `build.rs`: OpenSSL discovery. | **ADR-0550 unchanged.** `OPENSSL_DIR` / `OPENSSL_ROOT_DIR` still short-circuit `pkg-config`, and `stage-openssl-rpath.sh` already sets both `OPENSSL_DIR` and `PKG_CONFIG_PATH`. The new cross-compile guards do not apply: every release target builds on a native runner. |
| `build.rs`: platform choices follow the target rather than the host; `NOMINMAX` and `/EHsc` on MSVC. | **Nothing to do.** These are what make the Windows build work. |

### Pinned `SystemConfig` values

`LbugTuning::system_config()` sets four values explicitly, restoring what lcg ran under through
0.21.2. The engine defaults were re-read from the 0.24.1 `database.h`.

| Setting | Pinned | 0.24.1 default | Why |
|---|---|---|---|
| `enable_multi_writes` | `false` | `true` | Multi-writer is the engine default (#1435). lcg serialises writes itself (ADR-0015); a unit test checks a second concurrent write transaction is refused. |
| `throw_on_wal_replay_failure` | `true` | `false` | See the measurement below. |
| `enable_checksums` | `true` | `true` | The WAL checksum is what makes a flipped byte detectable. Explicit so a default change cannot move it. |
| `auto_checkpoint` | `true` | `true` | The WAL must keep folding into the database file. Explicit for the same reason. |

**WAL damage, measured on 0.24.1 (macOS arm64)**: a 33 KB uncheckpointed WAL holding 200 rows,
damaged 18 ways.

| Damage | With the pins | Engine default (`false`) |
|---|---|---|
| one byte flipped, in the header or mid-WAL (10 offsets) | open fails | open fails, WAL kept |
| first 8 bytes zeroed | open fails | open fails, WAL kept |
| first 32 or 64 bytes zeroed; whole file replaced by 28 bytes of junk | open fails | **opens with 0 of 200 rows, no error** |
| last record cut short (10 bytes removed, or a byte flipped 3 from the end) | open fails | opens with 199 rows |
| second half removed | open fails | opens with 100 rows |
| 40 junk bytes appended | open fails | opens with 200 rows |

With the pins every case fails the open, with `Checksum verification failed, the WAL file is
corrupted` or `Corrupted wal file`, both of which the startup recoverability check
(`lcg_core::error::is_recoverable_open_error`) already classifies as recoverable, so ADR-0009 recovery runs. 0.24
made the default far stricter than 0.23.0's (#1719), but it still drops data silently in the cases
above, so the pin stays.

This also **closes a risk the 0.23.0 version of this ADR recorded**: 0.23.0 discarded a damaged WAL
*header* silently whether or not the pin was set. On 0.24.1 with the pin it fails the open
(`test_zeroed_wal_header_fails_the_open`).

### Release-note audit: 0.21.2 → 0.23.0

| Upstream | Decision | Reason |
|---|---|---|
| #1435 `debug_enable_multi_writes` → `enable_multi_writes`, default now **true** | **Pinned: `enable_multi_writes(false)`**, with a unit test that two concurrent write transactions are refused. | lcg serialises writes itself (`RwLock` + WAL drain, ADR-0015). Multi-writer would add risk and no benefit to a bump whose purpose is the Windows fix. The Rust crate already used the name `enable_multi_writes`. Accepting multi-writer is a possible follow-up with its own concurrency tests. |
| #1459 CHECKPOINT is parsed as a write; read-only databases refuse it | **Not applicable.** | lcg never issues `CHECKPOINT` and never sets `read_only`. `drop_lbug_wal` and recovery reopen through `Db::open`. |
| #1361 a committed write no longer fails when its automatic checkpoint fails | **Noted, no change.** | In lcg's favour. |
| #1358 a checksum-setting mismatch throws instead of dropping the WAL | **Pinned** (`enable_checksums(true)`). | Matches what lcg's existing WALs were written with. |
| #1375 a connection stays usable after a refused BEGIN | **Noted, no change.** | Neutral to positive. |
| #1507, #1516, #1520 COPY commit gating, BEGIN lock order, torn WAL tail reads | **Adapted.** | A damaged record body can surface as `Corrupted WAL record: …`, which the recoverability check did not match; it does now. `test_degraded_mode_from_corrupt_wal` builds a real WAL and damages it rather than writing junk. |
| A stale pre-0.21 FTS index entry is reported as `Detected a stale string primary-key hash index entry (issue #1092) …` instead of `FTS index '<idx>' is inconsistent` | **Adapted.** | `is_fts_inconsistent_error` matches both, so the ADR-0649 backstop still rebuilds the FTS indexes and retries. The wording is unchanged in 0.24.1, and `fts_lbug020_migration` passes against the real engine. |
| #1496, #1534 Windows path-separator normalisation; relative paths resolved via UTF-8 | **Partly covered. Non-ASCII database paths are a known Windows limitation** (see Consequences). | Windows CI opens databases under ASCII paths, one with a space. It does not cover non-ASCII paths: checkpoint cleanup fails on them (LadybugDB/ladybug#1553, open, still in 0.24.1), and that test is ignored on Windows. lcg now refuses such paths on Windows ([ADR-1080](1080-refuse-non-ascii-database-paths-on-windows.md)). |
| #1378, #1379, #1380, #1513 checkpoint-crash recovery and primary-key fixes | **Noted only.** | Not used by lcg directly. |
| C API / `lbug_cli` changes | **Not applicable.** | lcg uses the Rust crate only. |

### Release-note audit: 0.23.0 → 0.24.1

| Upstream | Decision | Reason |
|---|---|---|
| Storage 54: ART indexes back UNIQUE constraints, rebuilt on open when missing (#1600, #1721–#1723) | **No change.** | lcg declares no UNIQUE constraint. |
| Storage 55: `IndexHolder` trailer for owned page ranges (#1812) | **No change.** | Covered by the v42 and v47 migration tests. |
| ART and index MVCC rework (#1726, #1891–#1893) | **Verified.** | lcg uses secondary ART indexes (`Entity.lookup_key`, `Episodic.name`, `Episodic.doc_id`). The v47 migration test asserts all three survive and that lookups on them return rows. |
| CHECKPOINT: visibility race fix (#1764); a rel `SET` no longer moves other rels' CSR lists (#1786) | **Noted only.** | Fixes; no lcg setting involved. |
| WAL replay refuses to drop intact commits after a damaged record; read or allocation failures are not treated as damage (#1719, #1790) | **Pin kept.** | See the measurement above. The new `Cannot replay WAL …` wording is only raised with the pin off. |
| An index entry whose extension is not yet loaded is replayed (#1854) | **Noted, in lcg's favour.** | lcg loads the vector and FTS extensions after the open that replays the WAL. |
| Intra-query read-your-writes for `SET` / `MERGE` (#1889); no-op property updates skipped (#1759) | **No change.** | lcg's WAL replay templates are `MERGE … SET`; the replay tests pass. |
| NULL-aware `IN` and list quantifiers (#1781, #1821, #1828) | **No change.** | lcg has one negated `IN` (`count_identity_carriers`), on a column the same `WHERE` already requires a positive `IN` on, so a NULL list is excluded either way. |
| New cascades optimizer and many planner changes (#1881 and others) | **Covered by the test suite.** | No lcg query is pinned to a plan by configuration. |
| 0.23.1: chunk buffer under buffer-manager pressure (#1705), prepared-statement map locking (#1718) | **Noted only.** | Fixes. |
| 0.24.1: commit-index updates for uncommitted rows (#2000), rel constraint index rebuild (#1997), cached plans on projected graph changes (#2017) | **Noted only.** | Fixes; lcg uses neither rel constraints nor projected graphs. |
| 0.24.1 note: the Node.js addon needs the OpenSSL DLLs at runtime on Windows | **Not applicable.** | lcg links the static library; `windows.yml` asserts the service binary imports no OpenSSL DLL. |

## Verification

- **Upgrade path (FR-006/007/008):** `crates/core/tests/it/storage_v47_migration.rs`, using a
  fixture written by the unchanged 0.21.2 binary (`tests/fixtures/storage_v47_db/`, storage 47). It
  asserts zero loss (4 entities, 2 episodes, 2 relationships), content including non-ASCII values,
  the three secondary ART indexes, non-ASCII FTS on all three indexed tables, HNSW vector search on
  entities and edges (a stored embedding returns its own row at ~zero distance), the
  `fts_built_by_lbug` marker moving from `0.21.2` to `lbug::VERSION` (ADR-0649), no recorded FTS
  rebuild (ADR-0015), writes to non-ASCII rows succeeding without the backstop firing, and
  everything holding after a clean close and reopen. `storage_v42_migration` also passes.
- **Crash recovery with indexes**, one-off on 0.24.1: 800 entities checkpointed with HNSW and FTS
  indexes, then 250 inserts, 50 deletes and one update left in the lbug WAL; the database and WAL
  were copied while open. The copy opened with exactly 1000 entities, and FTS and vector search
  found rows that existed only in the WAL, before and after a further close and reopen.
- **Upgrading after a crash** (a 0.21.2 WAL that was never checkpointed): a 0.21.2 service was
  killed, then this service opened copies of its database, both after an earlier clean shutdown and
  without one, with the old 0.21.0 extension files still on disk and with them removed. On macOS
  arm64 and Linux arm64, all cases opened with every row, and FTS and entity search found rows that
  existed only in the WAL. A 0.21.2 WAL can record `LOAD EXTENSION` of the old files by absolute
  path. 0.24.1 then fails to load them (undefined symbol, or file not found), logs `Warning:
  skipping WAL replay of LOAD EXTENSION …` followed by an `Error:` line, and carries on, even with
  `throw_on_wal_replay_failure(true)`. Those log lines are expected on such a first start.
  `crashed_storage_v47_database_replays_its_0_21_2_wal` keeps the files-removed case under test.
  Not tried on Windows.
  **Correction (2026-12-31, #1087):** this holds only for macOS and Linux, and there the old
  binary is still loaded into the process. On Windows, loading the old files during replay corrupts
  the heap and the process dies. lcg now rewrites those records before opening, so no platform
  loads them and the warnings name a `.lcg_skipped___` file: see
  [ADR-1087](1087-neutralise-old-extension-log-records.md).
- **Extensions:** the eight `v0.24.0/` files (CDN Last-Modified 2026-12-19) were downloaded twice,
  independently, with identical hashes. The macOS arm64 pair was loaded by the lcg suite;
  `ci.yml` loads `linux_amd64` and `windows.yml` loads `win_amd64`. Nothing automated loads
  `linux_arm64`, so it was loaded by hand in an offline `aarch64` Linux container: the vector/FTS
  end-to-end and the v42/v47 migration tests passed (method in the ADR-0593 addendum).
- **Windows:** `crates/core/tests/windows_checkpoint_719.rs` is the #719 repro, run by
  `windows.yml` under lcg's production lbug configuration. Its trigger is the byte sequence from
  LadybugDB/ladybug#1447 (`"ab" * 8192 + "second"`, as STRING and as UINT8/INT8 values). It has not
  been run against an affected (MSVC, pre-0.23) build, so that it fails there is taken from the
  upstream report rather than observed. Its first Windows run (`80b00239`) stopped at
  `CHECKPOINT` on a non-ASCII path, before reading anything back (see Consequences); the #719
  checks now use an ASCII path with a space. The maintainer's real-machine run and the vector/FTS
  pairing runs (as in #619) remain a manual step.

## Consequences

- Storage 47 → 55 is **one-way**. The changelog fragment says so.
- A damaged lbug WAL, including a last record cut short by a crash or power loss, fails the open and
  goes through lcg's recovery, as it did under 0.21.2 (ADR-0009). lcg does not adopt 0.24's
  torn-tail tolerance.
- Databases already damaged on Windows under 0.21.2 are not repaired.
- **Known limitation: non-ASCII database paths on Windows** (LadybugDB/ladybug#1553). In 0.24.1,
  `isAllowedDeletionPath` (`local_file_system.cpp`) passes the frozen WAL's full path through
  `.string()`, which uses the ANSI code page. In Windows CI (run 52846364917) an explicit
  `CHECKPOINT` failed with `Checkpoint cleanup failed; the database refuses further writes until
  restart … No mapping for the Unicode character exists in the target multi-byte code page`. The
  upstream report says the next open can fail too. That decision was taken in
  [ADR-1080](1080-refuse-non-ascii-database-paths-on-windows.md) (#1080): lcg now refuses to open a
  database at a non-ASCII path on Windows. For context, 0.21.2 does not include LadybugDB/ladybug#1144, whose author
  reports that creating a database under a non-ASCII Windows path always failed before it; lcg has
  not tested that. `non_ascii_database_path_survives_checkpoint_and_reopen` runs on macOS and Linux
  and is ignored on Windows until upstream fixes it.
- A database already migrated by a 0.22.x or 0.23.x build is not a supported lcg state.
- The extension directory is no longer shared with the previous core: 0.24.1 resolves to `v0.24.0/`.
- `build.rs` changed substantially between 0.23.1 and 0.24.1. Re-read its cache key on every bump:
  nothing fails loudly when the prefetch key drifts, apart from `release.yml`'s assertion, which
  mirrors the script rather than `build.rs`.
