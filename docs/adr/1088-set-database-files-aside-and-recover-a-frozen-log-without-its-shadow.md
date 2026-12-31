# ADR-1088: Set Database Files Aside, Never Delete Them, and Recover a Frozen Log Without Its Shadow File

**Status**: Accepted
**Date**: 2026-12-31
**Issue**: #1088
**Amends**: [ADR-0027](0027-autonomous-wal-startup-recovery.md) (the "rename `.wal`, else full rebuild" steps),
[ADR-0026](0026-episode-cursor-wal-resume.md) (where the catch-up replay resumes)

## Context

lbug 0.21.2 (lcg 0.25.0 and earlier) finishes a checkpoint by deleting `<db>.shadow` **before**
retiring the frozen log `<db>.wal.checkpoint`. A kill between the two leaves a frozen log with no
shadow file. The data file is complete, but lbug 0.24.1 refuses to open it:
`Cannot recover committed checkpoint: shadow file <db>.shadow is missing.` lbug 0.24.1 retires the
frozen log first, so it does not create this state; it only inherits it, on upgrade.

The recovery of ADR-0027 made this worse. It renamed the active `.wal` (which was not the problem),
then deleted the database to rebuild it, and the rebuild failed too because the frozen log was still
there. More generally, both full rebuilds deleted the database before knowing that a replacement
could be built.

## Decision

### 1. Recovery and rebuild never delete the only copy

- A single log is renamed to a new timestamped name: `<db>.wal.checkpoint.set-aside-<ts>` for a
  frozen log, `<db>.wal.corrupt-<ts>` for a damaged active log.
- A whole database (full rebuild, `restore_from_backup`) moves into a new directory
  `<db>.set-aside-<ts>/`, keeping the file names: the database file, then every companion file
  (`.wal`, `.wal.checkpoint`, `.shadow`, `.checkpoint.intent.lock`, `.checkpoint.apply.lock`,
  `.pinned.tmp`, `.tmp`, `.lock`, and the `.lcg-orig` / `.lcg-tmp` log copies of
  [ADR-1087](1087-neutralise-old-extension-log-records.md), which the next successful open would
  otherwise remove). If the replacement cannot be opened, replayed and indexed, what
it created is removed and the old files are moved back. So are the logs that reopening moved aside
  just before an automatic rebuild, unless the database file has changed since the move: a log is
  only put beside the file it was taken from, and the error names any that stay aside.
- A name is reserved (`create_new` / `create_dir`) before anything moves to it, so nothing is
  overwritten, and lcg never removes a set-aside file.
- Nothing is moved while another process holds the database: recovery asks first
  (`fcntl(F_GETLK)` on Unix, a `LockFileEx` probe on Windows). A failed move ends the recovery with
  an error; it never falls through to a rebuild.
- `knowledge_clear_all` is an explicit request to erase, and deletes the current database and its
  companion files. Set-aside files stay.

The database file moves **first**. An interruption part-way through the move then leaves "no database
file, logs present", which startup recognises, instead of a database that silently opens without its
log. This covers only the move itself (see Consequences).

A log that could not be prepared for replay (`Error::LogPreparation`, ADR-1087) is not damage: lbug
was never asked to open the database. Recovery stops there, puts back any log it had moved, and
never goes on to a rebuild.

### 2. A frozen log without its shadow file is moved aside, and only that

The state is recognised when all three hold: `Db::open` fails with lbug's
`Cannot recover committed checkpoint: shadow file … is missing` wording,
`<db>.wal.checkpoint` is a file, and `<db>.shadow` does not exist. lbug reaches that wording only
after validating the frozen log and finding a committed checkpoint at its end. The frozen log is set
aside and the database opened; an active `.wal` stays and is replayed. Any other frozen log is left
to lbug. This applies at startup, in `knowledge_recover_full` and in `drop_lbug_wal`, followed at
startup and in `knowledge_recover_full` by the catch-up replay (section 5).

**The error text, not the log format, is what lcg matches.** Parsing the frozen log would copy
lbug's frame layout and checksum into lcg, and drift with every engine bump. The fixture tests
(written by the published 0.25.0) fail if a bump rewords the message.

### 3. A missing database file is not an empty database

`Db::open` creates a database that does not exist. If there is no database file but a `.wal`,
`.wal.checkpoint`, `.shadow` or `.lcg-orig` log copy is present (what 0.25.0's failed rebuild can leave), the service does
not open it: it sets the leftovers aside and rebuilds every group from the workspace WAL.

### 4. `knowledge_recover` closes its own database first

lbug refuses a second open of a database the process already has open, and a closing `Db`
checkpoints by path. Each strategy therefore takes the live `Db` out of service, waits up to 10 s for
reads in flight, and closes it before moving a file. If a strategy fails, the database is reopened,
or the service enters degraded mode. No strategy exits the process any more:
`restart_required` is always `false`.

### 5. The catch-up replay resumes at the position the database records

Replay is not idempotent for relationship rows: a rel table has no key to reject a second `CREATE`.
ADR-0026's episode cursor starts at the last episode's first line, and at `0` when that episode is
not in the log, so it applies lines the database already holds. That matters more here than it did:
in the frozen-log state the database is complete, and resuming from `0` doubled every relationship
row of the 0.25.0 fixtures.

The catch-up now starts just past `WalPosition.applied_seq` (#353), which post-dates ADR-0026. It is
stored in the database, so it rolls back with the data, and it is written after the commit it
describes, so it never leads it. It can trail it, and the lines in between are then applied again:
after a kill between a commit and its position update, and for a position backfilled on a database
from before #353 that has not been written since (the backfill records the last episode's first
line, so the rest of that episode repeats). Neither is worse than the episode cursor, and lcg does
not record which positions were backfilled. The episode cursor remains the fallback when no position is
recorded or when it is `0` (which also means "nothing applied"). It applies to every catch-up, not
only this state; `cursor_reason` reports `applied_position`.

A position recorded against another WAL generation means the stream on disk was reset (or its
generation can no longer be read, ADR-0414). The catch-up then replays nothing and leaves the
position as it is (`cursor_reason`: `generation_mismatch`), so `knowledge_rebuild_from_wal` still
reports the reset until the next write to the group records the new generation (as any live write
does). The episode cursor would be no safer: it can apply the new stream over existing
rows. The rule is the one for any `WalPosition` row (`position_reset_detected`): a generation that
appeared or vanished counts as a change.

## Consequences

- Each rebuild or restore leaves a copy of the old database on disk until an operator deletes it.
  This costs disk space, which is preferred over any risk of losing the only copy. A rebuild needs
  room for both; if the disk fills, the rebuild fails and the old database is put back.
- A rebuild killed part-way keeps every old file, but the next start may open an empty database (when
  every file had been moved and the new one not yet created) or a partial one. Detecting that is not
  part of this decision.
- Nothing records that a catch-up is owed. If the process dies, or the replay or index build fails,
  after a log was moved aside, the next start opens the database normally and does not replay. The
  operator catches up with `knowledge_rebuild_from_wal` before the next write
  (`docs/operations.md`, "Catching up by hand").
- Windows needs the probe as much as Unix does. lbug opens its files with `FILE_SHARE_DELETE`, so a
  rename of a database another process has open succeeds there.
