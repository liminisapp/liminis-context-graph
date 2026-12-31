# ADR-1080: Refuse a Non-ASCII Database Path on Windows

**Status**: Accepted
**Date**: 2026-12-30
**Issue**: #1080 (follows #930)

## Context

On Windows, lbug 0.24.1 converts the database path through the ANSI code page during checkpoint
cleanup, and fails on non-ASCII characters
([LadybugDB/ladybug#1553](https://github.com/LadybugDB/ladybug/issues/1553), open). The database
opens and accepts writes first, so the failure arrives late: it then refuses further writes, and the
upstream report says it may not reopen. [ADR-0930](0930-bump-lbug-0-24-1-audit.md) recorded this as
a known limitation and left a startup check as a separate decision.

## Decision

On Windows, lcg refuses to open a database whose resolved absolute path contains any non-ASCII
character, before lbug opens or creates anything. The rule lives in `lcg_core::db_path_guard` and
returns `Error::UnsupportedDatabasePath`.

- **Broader than the measured failure, on purpose.** Only `データ` was measured here, and upstream
  reports `é`. A simple rule is preferred over guessing what a machine's code page can represent,
  so characters in the code page, and systems set to UTF-8, are refused too.
- **The path is resolved as lbug resolves it**: `""` and `:memory:` are in-memory, a leading `~` is
  `USERPROFILE`, and the rest is made absolute lexically. Symlinks and junctions are not followed.
- **Only the database path is judged.** The lcg WAL directory, ontology files and the extension
  bundle are not.
- **It is not a damaged database.** The message matches none of `is_recoverable_open_error`'s
  substrings, so no self-recovery or degraded mode follows.

It is applied in three places, because a check in `Db::open` alone is not enough:

1. `Db::open_with`, which covers every open.
2. Before any code that renames, deletes or overwrites database files and only then opens:
   `run_full_recovery_sequence` (whose fallback deletes the database), `knowledge_recover` and
   `knowledge_clear_all`. **New code of this kind must call the guard first.**
3. Service startup, before `migrate_workspace`, for the configured path and for the database
   migration would open (`migration::pending_validation_target`). This precedes every move,
   directory creation, bind and degraded-mode return.

## Consequences

- A Windows database at a non-ASCII path that opened before is now refused. Its files are left
  intact; the operator moves them to an ASCII path.
- `lcg-eval graph-integrity` opens a temporary copy, so a non-ASCII user name can cause a refusal
  for an ASCII workspace. `TMP` pointing to an ASCII folder avoids it.
- A junction with an ASCII name that points at a non-ASCII target is not caught. lbug follows
  junctions for one internal key, so it may fail at open with its own error. This is inferred from
  the source and untested.
- **Removal**: when upstream ships a fix, delete `db_path_guard` and follow the compiler to its call
  sites, drop `pending_validation_target`, and enable
  `non_ascii_database_path_survives_checkpoint_and_reopen` in
  `crates/core/tests/windows_checkpoint_719.rs`.
- Making non-ASCII paths work (for example with a UTF-8 process code page in an application
  manifest) is untested and out of scope.
