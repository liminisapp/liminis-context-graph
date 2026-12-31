# Feature Specification: Upgrading after a crash must not load the old version's lbug extensions

**Feature Branch**: `fabrik/issue-1087`
**Created**: 2026-12-31
**Status**: Specified
**Input**: User description (verbatim):

> ## Problem
>
> After an upgrade from 0.25.0, LCG on `main` can crash at startup on Windows and never open the database. This blocks the 0.26.0 release.
>
> It happens when both are true:
>
> 1. The older LCG was killed or crashed, so its lbug write-ahead log (`<db>.wal`) is still there to be replayed.
> 2. The older version's extension files still exist at the path it loaded them from. This is likely: each version has its own `.lbdb/extension/<version>/<platform>/` folder, so installing over the top leaves the old one behind.
>
> lbug's log records each `LOAD EXTENSION` with its absolute path. When lbug 0.24.1 replays the log, it loads the **old** extension binary (built for lbug 0.21) into the new engine, with no version check. The process dies, so there is no error for LCG to catch.
>
> ### Evidence
>
> Published 0.25.0 to a Windows build of `2cd75d07`, on `windows-2022`, 10 runs each:
>
> | How 0.25.0 stopped | Old extension files | Opened with identical reads |
> |---|---|---|
> | Killed | still there | **0 of 10** |
> | Killed | removed | 10 of 10 |
> | Closed normally | still there | 10 of 10 |
> | Closed normally | removed | 10 of 10 |
>
> Controls: 0.25.0 killed then reopened by 0.25.0, and the new build killed then reopened by itself, both 10 of 10.
>
> The exit code is 3221226356 (`0xC0000374`, heap corruption). A debugger shows an access violation inside `.lbdb\extension\0.21.0\win_amd64\vector\libvector.lbug_extension`, called from `ExtensionManager` during `StorageManager::recover`. macOS opened correctly every time, but it runs the same replay code and loads the same mismatched binary, so it is not safe there either.
>
> ### Where it happens
>
> - lbug: `src/storage/wal/records/load_extension_record_replay.cpp`, `WALReplayer::replayLoadExtensionRecord`. Its comment names this hazard, but it only skips a record when `loadExtension` throws, as it does for a missing file. That is why removing the files works.
> - LCG: `Db::open` in `crates/core/src/db.rs` loads the correct extensions, but only after lbug has opened the database and replayed the log. Paths are resolved in `crates/core/src/lbug_extension_home.rs`.
>
> ## Requirements
>
> - **FR-001**: Opening a database whose log names an extension binary built for another lbug extension version must not load that binary, on any platform. Startup continues and LCG loads its own extensions as it does today.
> - **FR-002**: No acknowledged write is lost. Every other record in the log is still replayed. Discarding the log is not an acceptable fix.
> - **FR-003**: It covers the active log and the frozen log (`<db>.wal.checkpoint`), and every path LCG has used: a bundle beside the binary, and the `~/.lbdb/extension/<version>` cache.
> - **FR-004**: It covers every way LCG opens an existing database, not only service startup (for example recovery and reload).
> - **FR-005**: The old extension files are not deleted or changed. Another installed LCG version, possibly running, may be using them. If Research finds no safe approach that leaves them in place, stop and ask rather than choosing one that moves them.
> - **FR-006**: If the fix changes any lbug file, the original is kept until the open has succeeded, and being killed part-way leaves a database that still opens.
> - **FR-007**: A log that names only the current extension version behaves exactly as it does now, with no noticeable startup cost.
> - **FR-008**: When an old extension is skipped, log one line naming the path.
>
> ## Tests
>
> - **The case that failed**: a database written and killed under lbug 0.21.2, with the real 0.21.0 extension files present at the recorded path. It opens, every committed row is present, and vector and full-text search work. It must run in the Windows workflow and be shown to fail there without the fix.
> - The same case on macOS and Linux, asserting that the old binary is not loaded. Opening successfully is not enough there, because it already does.
> - The frozen-log case, the `~/.lbdb` path case, and a log with only current-version records.
> - `crates/core/tests/fixtures/storage_v47_db/crashed.tar.gz` and `storage_v47_migration.rs` are a starting point. Recorded paths are absolute, so check that the test really puts files where the log points; otherwise it passes for the wrong reason.
>
> ## Out of scope
>
> - The leftover frozen log with no shadow file, which is a separate issue.
> - Changing the pinned lbug version, or reporting this to LadybugDB.
>
> ## Changelog
>
> Add a `changelog.d/` fragment. The lbug upgrade is unreleased, so describe this as part of making that upgrade safe, not as a bug users have hit.

## Background

The unreleased move from lbug 0.21.2 to 0.24.1 introduces a startup crash for anyone upgrading from 0.25.0 after it was killed or crashed. This blocks the 0.26.0 release.

lbug's write-ahead log records each extension load by absolute path. A killed LCG leaves that log behind, and the next open replays it. Each extension version lives in its own folder, so installing a new LCG over an old one normally leaves the old extension files where the log points. The new engine then loads a binary built for the old one, without any version check. On Windows the process dies with heap corruption, so LCG has no error to catch, never opens the database, and will fail the same way on every restart.

On Windows, a killed 0.25.0 with its old extension files present opened in **0 of 10** runs. With the files removed, or after a normal close, it opened in 10 of 10. macOS opened every time, but it loads the same mismatched binary during replay, so a successful open there does not show that it is safe.

This also corrects an earlier finding. The lbug upgrade audit (ADR-0930, "Upgrading after a crash") recorded that loading the old files fails harmlessly and replay carries on. That was observed on macOS and Linux only; Windows was not tried.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Upgrade after a crash and get the database back (Priority: P1)

An operator's 0.25.0 service was killed or crashed. They install the new version over it and start it. The service opens the database with everything they had written, and search works. They do not have to find or delete any files.

**Why this priority**: Without this the service cannot start at all on Windows, and the release is blocked.

**Independent Test**: Write data with a build on lbug 0.21.2, kill it, leave its 0.21.0 extension files at the path it loaded them from, then start the new build on the same database.

**Acceptance Scenarios**:

1. **Given** a database whose log was left by a killed 0.21.2 service and whose old extension files are still present, **When** the new build opens it on Windows, **Then** the service starts, every committed row is present (including rows that exist only in the log), and vector and full-text search return them.
2. **Given** the same database on macOS or Linux, **When** the new build opens it, **Then** the old extension binary is never loaded into the process, and the data and searches are as in scenario 1.
3. **Given** the same database, **When** an old extension is skipped, **Then** the service logs one line naming the skipped path.

---

### User Story 2 - The protection holds however the database is opened (Priority: P2)

An operator's database is opened by something other than a plain service start, such as recovery or reload, or its pending work is in the frozen log left by an interrupted checkpoint. The old binary is still not loaded.

**Why this priority**: A protection that covers only the common path leaves the same unrecoverable crash behind on the others, including the ones an operator reaches while already trying to repair a problem.

**Independent Test**: Run each way of opening an existing database against a log that names an old extension, once with the record in the active log and once with it in the frozen log.

**Acceptance Scenarios**:

1. **Given** a frozen log (`<db>.wal.checkpoint`) that names an old extension, **When** the database is opened, **Then** the old binary is not loaded and every record in the frozen log that would otherwise be replayed is replayed.
2. **Given** a log naming an old extension under the `~/.lbdb/extension/<version>` cache, **When** the database is opened, **Then** the old binary is not loaded.
3. **Given** a database with such a log, **When** LCG opens it through recovery or reload rather than service startup, **Then** the old binary is not loaded.

---

### User Story 3 - Nothing else changes (Priority: P2)

Operators who did not crash, and operators who keep more than one LCG version installed, see no difference: the old version's files stay in place and a normal start behaves as it does today.

**Why this priority**: The fix must not damage another installed (possibly running) version or slow down every ordinary start.

**Independent Test**: Open a database whose log names only current-version extensions and compare behaviour with today's; after an upgrade-after-crash open, check that the old extension files are unchanged.

**Acceptance Scenarios**:

1. **Given** a log that names only the current extension version, **When** the database is opened, **Then** behaviour is the same as today and startup is not noticeably slower.
2. **Given** old extension files on disk, **When** the new build opens a database that names them, **Then** those files are still present and byte-for-byte unchanged.

---

### Edge Cases

- The log names an old extension whose files have already been removed: the database opens as it does today.
- The log names several old extensions (both vector and full-text), or the same one more than once: none of them is loaded.
- LCG is killed part-way through the open: the next start still opens the database with no data lost.
- The log is damaged: the open still fails and goes through the existing recovery, as it does today. Handling an old extension record must not make damage pass unnoticed.
- The extension version differs from the engine version: lbug 0.24.1 uses the 0.24.0 extensions. "Current" means the extension version this build loads, not the engine version.
- A frozen log with no shadow file (the separate issue #1088) is not fixed here, and this change must not discard that frozen log or make that state harder to recover.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: Opening a database whose log names an extension binary built for another lbug extension version MUST NOT load that binary, on any platform. Startup continues and LCG loads its own extensions as it does today.
- **FR-002**: No acknowledged write is lost. Every other record in the log MUST still be replayed. Discarding the log is not an acceptable fix.
- **FR-003**: The protection MUST cover both the active log and the frozen log (`<db>.wal.checkpoint`), and every location LCG has loaded extensions from: a bundle beside the binary, the `LCG_LBUG_HOME` override directory, and the `~/.lbdb/extension/<version>` cache.
- **FR-004**: The protection MUST cover every way LCG opens an existing database, not only service startup (for example recovery and reload).
- **FR-005**: The old extension files MUST NOT be deleted, moved or changed, because another installed LCG version, possibly running, may be using them. If Research finds no safe approach that leaves them in place, stop and ask the maintainer rather than choosing one that moves them.
- **FR-006**: If the fix changes any lbug file, the original MUST be kept until the open has succeeded, and being killed part-way MUST leave a database that still opens.
- **FR-007**: A log that names only the current extension version MUST behave exactly as it does now, with no noticeable startup cost.
- **FR-008**: When an old extension is skipped, LCG MUST log one line naming the path.
- **FR-009**: A test MUST reproduce the failing case: a database written and killed under lbug 0.21.2, with the real 0.21.0 extension files present at the path recorded in its log. It MUST check that the database opens, every committed row is present, and vector and full-text search work. It MUST run in the Windows workflow and be shown to fail there without the fix.
- **FR-010**: The same case MUST be tested on macOS and Linux with an assertion that the old binary is not loaded; a successful open alone does not count.
- **FR-011**: Tests MUST also cover the frozen-log case, the `~/.lbdb` path case, and a log with only current-version records.
- **FR-012**: Tests that depend on old extension files MUST confirm that the files are really at the paths the log records (the paths are absolute), so that they cannot pass only because the files were missing.
- **FR-013**: A damaged log MUST behave as it does today: it fails the open and enters recovery.
- **FR-014**: The change MUST include a changelog fragment that describes this as part of making the unreleased lbug upgrade safe, not as a bug users have hit.

### Key Entities

- **Active log**: lbug's write-ahead log (`<db>.wal`), left behind when the service is killed, and replayed at the next open.
- **Frozen log**: the log set aside by a checkpoint (`<db>.wal.checkpoint`), which may also need replaying.
- **Extension load record**: an entry in either log naming an extension binary by absolute path.
- **Extension version**: the version an extension binary is built for (0.21.0 for 0.25.0 databases, 0.24.0 for the new build).

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: On Windows, a killed 0.25.0 database with its old extension files still present opens with identical reads in 10 of 10 runs of the scenario that failed 0 of 10.
- **SC-002**: On Windows, macOS and Linux, no extension binary of another extension version is loaded while opening any database in the tested cases.
- **SC-003**: No committed row is missing after any tested upgrade-after-crash open.
- **SC-004**: Old extension files are unchanged after the new build has opened the database.
- **SC-005**: Operators need no manual step to upgrade after a crash.
- **SC-006**: Databases whose logs name only the current extension version open with no noticeable added startup time.

## Assumptions

- Every location LCG has loaded extensions from identifies the extension version in its path, using the `.lbdb/extension/<version>/<platform>/` layout.
- Extensions that an operator loaded themselves from a location LCG never uses are outside this change, and behave as they do today.
- "One line naming the path" means one LCG log line for each distinct skipped file in an open. Messages lbug itself prints are not counted.
- Updating the ADR-0930 statement about upgrading after a crash, which this finding shows is wrong for Windows, is part of this change.

## Out of Scope *(optional)*

- The leftover frozen log with no shadow file (#1088).
- Changing the pinned lbug version.
- Reporting this to LadybugDB.

## Source References *(optional)*

- lbug: `src/storage/wal/records/load_extension_record_replay.cpp`, `WALReplayer::replayLoadExtensionRecord`. It skips a record only when loading throws.
- LCG: `Db::open` in `crates/core/src/db.rs` loads extensions only after lbug has replayed the log; paths are resolved in `crates/core/src/lbug_extension_home.rs`.
- Test starting points: `crates/core/tests/fixtures/storage_v47_db/crashed.tar.gz` and `crates/core/tests/it/storage_v47_migration.rs`. The existing fixture records paths from a Linux build container.
- `docs/adr/0930-bump-lbug-0-24-1-audit.md`, `docs/adr/0009-degraded-mode-startup-recovery.md`, `docs/adr/0559-bundle-lbug-extensions.md`.
- Related issues: #930 (lbug upgrade), #1088 (frozen log with no shadow file).
- Prior art: a web search found no published report of this replay crash. A related [Kuzu issue](https://www.github.com/kuzudb/kuzu/issues/3353) search result concerns extensions having no version check.
