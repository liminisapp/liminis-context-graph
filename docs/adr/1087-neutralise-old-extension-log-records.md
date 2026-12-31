# ADR-1087: Stop lbug's Log Replay Loading Another Version's Extensions

**Status**: Accepted
**Date**: 2026-12-31
**Issue**: #1087

## Context

lbug's write-ahead log records each `LOAD EXTENSION` with its argument, and LCG loads extensions by
absolute path (ADR-0559). Replay runs inside `lbug::Database::new` and loads the recorded file with
no version check. A service killed under lbug 0.21.2 (lcg 0.25.0) therefore leaves a log that makes
0.24.1 load a 0.21.0 binary, if that file is still there, which it normally is: each extension
version has its own directory.

`WALReplayer::replayLoadExtensionRecord` skips a record only when loading throws. On macOS and
Linux the old binary fails with an undefined symbol and is skipped, although it has still been
loaded into the process. On Windows the process dies with heap corruption
(`0xC0000374`), so LCG has no error to catch and fails the same way on every start. ADR-0930 had
recorded the macOS and Linux behaviour and noted that Windows was not tried.

## Decision

Before every open, `lbug_log_guard::prepare` (called from `Db::open_with`, under `OPEN_LOCK`) reads
`<db>.wal.checkpoint` and `<db>.wal`. In each `LOAD EXTENSION` record naming another extension
version it replaces the file suffix `lbug_extension` with `lcg_skipped___` and recomputes the
record's checksum. The named file does not exist, so lbug's load throws and it skips the record,
as it already does when the old files have been removed.

- **A record is matched by directory layout**: `…/.lbdb/extension/<version>/<platform>/<name>/<file>`
  with either separator, where `<version>` is not `LBUG_EXTENSION_VERSION`. That covers a bundle
  beside the binary, `LCG_LBUG_HOME` and `~/.lbdb`. A bare name (`vector`, what the `INSTALL`
  fallback records) resolves to the running version's directory and is left alone.
- **The length does not change.** Replay of `ABORT` and `CHECKPOINT` records depends on byte offsets.
- **Only verified records change.** Checksums are verified from the header up to each matched
  record. At the first damaged or truncated record the walk stops, and those bytes are kept, so a
  damaged log fails the open and enters recovery as before. A log with nothing to match is read and
  not hashed or written.
- **The old extension files are never touched**; another installed lcg may be using them.

### Rewriting safely

- **The lock comes first.** lbug takes its database lock after the point where the log must be
  rewritten, so LCG takes the same lock itself (`fcntl(F_SETLK)` over the whole database file on
  Unix, `LockFileEx` on the byte at `0x7FFFFFFF_FFFFFFFE` on Windows), rereads the logs, rewrites,
  and releases it. Without this, LCG could replace the log of a running 0.25.0. A held lock fails
  the open. The lock is taken only when a rewrite is needed.
- **Never in place.** The log is copied to `<log>.lcg-tmp`, synced and renamed to
  `<log>.lcg-orig`; the replacement is then written to `<log>.lcg-tmp`, synced and renamed over the
  log. Being killed leaves either the whole original or the whole replacement, and the new build
  opens both. A backup is complete or absent, so renaming one back cannot truncate a log. A
  filesystem that cannot sync a directory is not an error, as for lbug's own
  `syncParentDirectory`.
- **Restore after a failed open.** If `Database::new` fails and the rewritten log is byte-identical
  to what was written, the original is renamed back. This keeps recovery's view unchanged, and keeps
  a rollback possible: lbug 0.21.2 does not catch a failed extension load, so it cannot open a
  rewritten log. A log lbug has changed is left alone.
- **Remove backups only after success.** They are deleted when the whole `Db::open` succeeds. A
  failure after `Database::new` keeps them. By then closing the failed database has usually
  checkpointed the log away, so such a backup is a copy to keep, not something to rename back:
  replaying it over the checkpointed database would apply its changes twice.

### Errors

A held lock or a failed rewrite is `Error::LogPreparation`: LCG does not open a log it could not
make safe. Its text must not match `is_recoverable_open_error`, so I/O errors are reported by kind
and OS code. It does not mean the database is damaged, so `run_full_recovery_sequence` returns it
instead of falling back to the full rebuild, and both checkpoint-drop paths rename the active log
they set aside back. Those paths are now one, and the rebuild sets the database aside instead of
deleting it ([ADR-1088](1088-set-database-files-aside-and-recover-a-frozen-log-without-its-shadow.md)).

### What must be re-verified on every lbug bump

`LOG_FORMAT_VERIFIED_AGAINST` in `lbug_log_guard.rs` fails a test until someone checks:

- the header: database ID (16 bytes), `enableChecksums` (1), checksum of those 17 bytes (8);
- the record framing: `u64` length, payload, `u64` checksum over length and payload;
- the checksum function (`common/checksum.cpp`);
- record type `100` for `LOAD EXTENSION`, payload `u8 type`, `u64` path length, path;
- the log file names, and the database lock (`local_file_system.cpp`);
- that replay still skips a record whose load throws.

## Alternatives rejected

- **Delete or move the old extension files**: another installed lcg may need them.
- **Discard the log**: loses acknowledged writes.
- **Load the current extension first**: lbug `dlopen`s before its "already loaded" check.
- **A configuration option**: lbug has none that skips extension replay.
- **Changing the lbug pin**: out of scope.

## Consequences

- The first start over such a log prints one LCG line per skipped file, and lbug prints a
  `Warning: skipping WAL replay of LOAD EXTENSION '….lcg_skipped___'` line with an `Error:` line.
  They repeat on later starts until lbug checkpoints the log away.
- Named-graph logs are not handled; LCG creates no named graphs.
- Extensions an operator loaded from a layout LCG never uses are unaffected.
- `crates/core/tests/it/old_extension_log.rs` runs over a real 0.21.2 log, and
  `crates/service/tests/upgrade_after_crash.rs` upgrades from the published 0.25.0 release, on
  Linux (`ci.yml`) and Windows (`windows.yml`, not a required check). Its control opens a copy with
  lbug alone, so each run shows that the database would still trigger the fault.
