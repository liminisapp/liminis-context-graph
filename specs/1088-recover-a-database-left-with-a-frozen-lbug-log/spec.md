# Feature Specification: Recover a database left with a frozen lbug log and no shadow file, without deleting it first

**Feature Branch**: `fabrik/issue-1088`
**Created**: 2026-12-31
**Status**: Specified
**Input**: User description:

> ## Problem
>
> If LCG 0.25.0 or earlier is killed in the last moments of a checkpoint (for example while shutting down), it can leave a database that neither it nor the new build opens. No data is lost, but LCG's own recovery fails on it.
>
> lbug 0.21.2 finishes a checkpoint by deleting `<db>.shadow` **before** retiring the frozen log `<db>.wal.checkpoint`. A kill between the two leaves the frozen log with no shadow file. lbug 0.24.1 then refuses to open, with `Cannot recover committed checkpoint: ... shadow file ... is missing`. lbug 0.24.1 retires the frozen log first, so it does not create this state; it only inherits it.
>
> ### Evidence
>
> Four databases left in this state by the published 0.25.0:
>
> | Attempt | Result |
> |---|---|
> | 0.25.0 automatic recovery at startup | Fails, enters degraded mode |
> | 0.25.0 `knowledge_recover` with `drop_lbug_wal` | Fails: "requires an existing checkpoint file; none found" |
> | 0.25.0 `knowledge_recover` with `rebuild_from_workspace_wal` | Fails, and has already deleted the database file |
> | Build of `2cd75d07`, startup | Refuses to start; deletes nothing |
> | Move `<db>.wal.checkpoint` aside, then open with the new build | **4 of 4, every row present** |
> | Fresh database plus `knowledge_rebuild_from_wal` on the new build | 4 of 4, every row present |
>
> ### Where it happens
>
> - `crates/core/src/error.rs`, `is_recoverable_open_error`: does not match the new wording, so startup in `crates/service/src/main.rs` exits instead of recovering.
> - `crates/core/src/recovery.rs`, `attempt_checkpoint_drop`: only moves `<db>.wal` aside.
> - `crates/core/src/recovery.rs`, `full_rebuild`: deletes the database first, then removes only `.wal` and `.lock`. The leftover frozen log makes the following open fail.
> - The `knowledge_recover` strategies have the same gaps.
>
> ## Requirements
>
> - **FR-001**: LCG recognises this state at startup and recovers from it without the user doing anything.
> - **FR-002**: Recovery moves the frozen log aside under a new, timestamped name and opens the database. It never deletes the frozen log.
> - **FR-003**: It does this only for this state: a frozen log that ends in a committed checkpoint, with no shadow file. A frozen log in any other state still holds data that lbug needs to replay, and must be left alone. If an active `<db>.wal` is also present, it is kept and replayed.
> - **FR-004**: After recovery, the existing check that replays anything missing from LCG's own workspace log still runs.
> - **FR-005**: `full_rebuild` and `rebuild_from_workspace_wal` handle all of lbug's companion files, including `.wal.checkpoint` and `.shadow`.
> - **FR-006**: Neither of them destroys the old database before a new one is ready. Move the old files aside, and put them back or leave them clearly named if the rebuild fails.
> - **FR-007**: Both `knowledge_recover` strategies work on this state.
> - **FR-008**: Log one line saying what was moved and where, and send the existing recovery telemetry.
>
> ## Tests
>
> - A fixture database in this state, written by lbug 0.21.2: startup recovers, every row is present and the frozen log still exists under its new name.
> - Both `knowledge_recover` strategies on the same fixture.
> - A frozen log that is **not** in this state is left alone, and its data is still replayed.
> - A rebuild that fails part-way leaves the old database recoverable.
> - Kill LCG between moving the frozen log and opening the database: the next start still works.
>
> ## Out of scope
>
> - Old extension binaries being loaded during log replay, which is a separate issue.
> - Changing the pinned lbug version.
>
> ## Changelog
>
> Add a `changelog.d/` fragment. If `docs/operations.md` describes recovery, update it.

## Background

A user who runs LCG 0.25.0 or earlier and has it killed in the last moments of a checkpoint (for example while shutting down) can be left with a database that neither the old nor the new build opens. All the data is still on disk, but the user cannot reach it, and LCG's own recovery makes things worse.

The cause is an ordering in the storage engine (lbug 0.21.2): it deletes the shadow file before retiring the frozen log, so a kill between the two leaves a frozen log with no shadow file. The engine now pinned (lbug 0.24.1) does not create this state, but refuses to open a database that has inherited it, reporting `Cannot recover committed checkpoint: ... shadow file ... is missing`. Upgrading is exactly when users meet it.

Observed on four databases left in this state by the published 0.25.0 (full table in **Input**):

- Every automatic and operator-driven recovery in 0.25.0 failed. `rebuild_from_workspace_wal` deleted the database file before failing.
- A newer build (`2cd75d07`) refuses to start, and deletes nothing.
- Moving the frozen log aside and then opening with the new build recovered every row in 4 of 4 cases.

Two separate problems follow. LCG does not recognise a state that is safe and simple to recover from, and its rebuild paths destroy the old database before knowing that a replacement can be built.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - An affected database opens by itself (Priority: P1)

A user upgrades LCG after an earlier version was killed during a checkpoint. They start the service. It recognises the state, moves the frozen log aside, opens the database with all their data, and says in one log line what it moved and where.

**Why this priority**: This is the reported failure. It blocks access to the whole graph, and the user has no working way out today.

**Independent Test**: Start the service on a fixture database in this state, written by lbug 0.21.2. Check that it reaches healthy, that every row is present, and that the frozen log exists under its new name.

**Acceptance Scenarios**:

1. **Given** a database with a frozen log ending in a committed checkpoint and no shadow file, **When** the service starts, **Then** it becomes healthy with no user action, every row is present, and the frozen log exists under a new timestamped name.
2. **Given** that state plus an active lbug log, **When** the service starts, **Then** the active log is kept and replayed, and its data is present.
3. **Given** data present in LCG's own workspace log but missing from the database, **When** recovery has opened the database, **Then** the existing catch-up replay adds it.
4. **Given** the service was killed after moving the frozen log but before opening the database, **When** it starts again, **Then** it opens normally with every row present.
5. **Given** a frozen log that is not in this state, **When** the service starts, **Then** the frozen log is left where it is and its data is replayed by the engine.

---

### User Story 2 - A rebuild never destroys the only copy (Priority: P2)

An operator, or LCG's own automatic fallback, rebuilds the database from the workspace log. The old files are moved aside rather than deleted. If the rebuild fails, the old database is still there to try again with.

**Why this priority**: The current behaviour turns a recoverable database into a deleted one. It applies to every kind of open failure, not only this state.

**Independent Test**: Force a rebuild to fail part-way. Check that the old database and all its companion files are either back in place or present under clear names, and that they can still be opened or recovered.

**Acceptance Scenarios**:

1. **Given** a database with leftover companion files (including a frozen log or shadow file), **When** a full rebuild runs, **Then** none of them interferes with the new database, and the rebuild succeeds.
2. **Given** a rebuild that fails part-way, **When** the failure is reported, **Then** every file of the old database is restored or left under a clear name, and the report says where.
3. **Given** a rebuild that succeeds, **When** it finishes, **Then** the old files still exist under their set-aside names.
4. **Given** no database file but a leftover frozen log (for example after 0.25.0's failed rebuild), **When** the service starts, **Then** it sets the leftover files aside and rebuilds from the workspace log for every group, instead of serving an empty or partial graph.

---

### User Story 3 - Manual recovery works on this state (Priority: P3)

An operator facing a degraded service calls `knowledge_recover` with either strategy and gets a working database.

**Why this priority**: Automatic recovery (Story 1) removes most of the need, but the documented manual tools must not fail or cause damage on this state.

**Independent Test**: Run each of the two strategies against the same fixture. Check that each succeeds and that every row is present.

**Acceptance Scenarios**:

1. **Given** the fixture, **When** `knowledge_recover` runs with `drop_lbug_wal`, **Then** it succeeds, every row is present, and the frozen log is preserved under a new name.
2. **Given** the fixture, **When** `knowledge_recover` runs with `rebuild_from_workspace_wal`, **Then** it succeeds, every row held in the workspace log is present, and the old files are preserved.

---

### Edge Cases

- **Frozen log in any other state** (no committed checkpoint at its end, or its shadow file is present): the targeted move in FR-002 does not apply.
- **Frozen log that cannot be read or classified**: treated as not being in this state. It is never moved by the targeted recovery.
- **Move fails** (permissions, file held open): nothing is deleted; the failure is reported with the file involved and the service stays reachable in degraded mode.
- **Another process has the database open**: no file belonging to it is moved.
- **Several recoveries in quick succession**: a set-aside file never overwrites an earlier one.
- **No workspace log configured or present**: the targeted recovery still opens the database; there is simply nothing to catch up.
- **The open still fails after the frozen log is moved aside**: any further recovery step follows FR-006, and the frozen log remains on disk.
- **Disk too full to hold the old and new databases**: the rebuild fails and the old database stays recoverable.
- **Process killed during a rebuild**: all old files are still on disk under their set-aside names.
- **Paths LCG refuses to open** (non-ASCII database paths on Windows): the refusal still happens before anything is moved.
- **Standalone MCP mode**: behaves the same as the socket service at startup.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: LCG MUST recognise this state at startup and recover from it without any user action.
- **FR-002**: Recovery MUST move the frozen log aside under a new, timestamped name and then open the database. It MUST NOT delete the frozen log.
- **FR-003**: The targeted recovery MUST apply only to a frozen log that ends in a committed checkpoint and has no shadow file. A frozen log in any other state still holds data the engine needs to replay and MUST be left alone. An active lbug log, if present, MUST be kept and replayed.
- **FR-004**: After recovery, the existing check that replays anything missing from LCG's own workspace log MUST still run.
- **FR-005**: The full rebuild (both the automatic fallback and `rebuild_from_workspace_wal`) MUST handle all of the engine's companion files, including the frozen log and the shadow file, so that none left over from the old database affects the new one.
- **FR-006**: Neither full rebuild MUST destroy the old database before a new one is ready. The old files are moved aside; if the rebuild fails they are put back or left clearly named, and the failure report says where they are.
- **FR-007**: Both `knowledge_recover` strategies, `drop_lbug_wal` and `rebuild_from_workspace_wal`, MUST work on this state. `knowledge_recover_full` MUST work on it too.
- **FR-008**: Whenever files are moved aside, LCG MUST log one line saying what was moved and where, and MUST send the existing recovery telemetry.
- **FR-009**: The other operations that replace or erase the database (`restore_from_backup` and `knowledge_clear_all`) MUST also handle every companion file, so that a leftover one cannot stop the restored or new database from opening. `restore_from_backup` MUST preserve a frozen log or shadow file it sets aside.
- **FR-010**: If the database file is missing but companion files are left behind, LCG MUST NOT report a healthy empty or partial graph while the workspace log holds data: it preserves the leftover files and rebuilds from the workspace log for every group.
- **FR-011**: A set-aside file MUST NOT overwrite an existing file and MUST NOT be deleted automatically, including after a successful recovery.
- **FR-012**: The change MUST include a `changelog.d/` fragment, and the recovery description in `docs/operations.md` MUST cover this state, what is moved aside, and what an operator may delete.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: A database in this state, written by lbug 0.21.2, reaches healthy on the first start with zero user actions and 100% of its rows present.
- **SC-002**: Each `knowledge_recover` strategy succeeds on the same database with every row present.
- **SC-003**: In every recovery and rebuild test, including a rebuild that fails part-way and a kill between moving the frozen log and opening the database, no file of the original database is lost, and a subsequent start or recovery succeeds.
- **SC-004**: A database with a frozen log that is not in this state keeps that log in place, and all data in it is present after startup.
- **SC-005**: An operator can tell from the log alone which files were moved and where they are.

## Assumptions

- "Ready" in FR-006 means the new database has opened, the workspace log has been replayed into it and its indexes have been built.
- Set-aside files are kept until an operator deletes them. This costs disk space, which is preferred over any risk of deleting the only copy.
- When `drop_lbug_wal` is run on this state, it sets aside only the frozen log and keeps the active log. It moves the active log aside (its current meaning) only if the database still does not open.
- `restore_from_backup`, `knowledge_clear_all` and the missing-database-file case (FR-009, FR-010) are included although the original request names only the two rebuild paths, because they share the same gap and 0.25.0's failed rebuild can already have left users without a database file.
- `knowledge_clear_all` is an explicit request to erase, so it may delete the current database's companion files. Files set aside by earlier recoveries are not affected, as today.
- The test fixture for this state is a database written by lbug 0.21.2, not one assembled by the new engine.
- The IPC/MCP request and response shapes of the recovery methods do not need to change.

## Out of Scope *(optional)*

- Old extension binaries being loaded during log replay (a separate issue).
- Changing the pinned lbug version.
- Pruning or managing set-aside files.
- Detecting at the next start that a previous rebuild was interrupted, beyond keeping the old files.

## Source References *(optional)*

- Issue #930 and ADR-0930: the lbug 0.21.2 → 0.24.1 upgrade that exposes this state.
- ADR-0009 and ADR-0027: degraded-mode startup and autonomous startup recovery.
- `docs/operations.md`, "Self-healing and degraded mode".
