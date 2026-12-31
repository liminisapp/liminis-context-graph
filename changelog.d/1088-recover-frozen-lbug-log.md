### Upgrade notes

- **A database that neither 0.25.0 nor lbug 0.24.1 could open now recovers by itself (#1088).** If
  lcg 0.25.0 or earlier was killed in the last moments of a checkpoint, start the new version: it
  moves the frozen log aside and opens the database with all its data. Do not delete `db.wal.checkpoint`
  by hand first.

### Fixed

- **A frozen lbug log without its shadow file is recovered, not fatal (#1088).** Startup,
  `knowledge_recover_full` and both `knowledge_recover` rebuild strategies handle the
  `Cannot recover committed checkpoint: shadow file … is missing` state. Only the frozen log is moved,
  to `<db>.wal.checkpoint.set-aside-<timestamp>`; an active log is kept and replayed.
- **A failed rebuild no longer destroys the database (#1088).** The full rebuild (automatic and
  `rebuild_from_workspace_wal`) and `restore_from_backup` used to delete or overwrite the database
  before building a replacement. They now move it, with all of lbug's companion files, into
  `<db>.set-aside-<timestamp>/` and put it back if the replacement fails.
  `knowledge_clear_all` now removes every companion file, so a leftover one cannot stop the new
  database from opening.
- **Startup recovery no longer duplicates relationship rows (#1088).** The catch-up replay after a
  recovery now starts just past the position the database records, not at the last episode (or, when
  that episode is not in the log, at the beginning), which applied relationship lines a second time.
  If the workspace log was reset since that position was recorded, the catch-up replays nothing and
  `knowledge_rebuild_from_wal` still reports the reset.
- **A missing database file beside leftover logs is rebuilt from the workspace log (#1088)** instead
  of being opened as an empty graph.
- **`knowledge_recover` works on a healthy database (#1088).** It now closes the database before it
  touches the files; before, `rebuild_from_workspace_wal` could delete the database and then fail to
  reopen it.

### Changed

- **Recovery keeps what it replaces, so it uses disk space (#1088).** Set-aside files and directories
  are never removed automatically. Delete them once you have checked your data; see
  [Operations](docs/operations.md#set-aside-files-what-recovery-keeps-and-what-you-may-delete).
- **`knowledge_recover` no longer exits the service (#1088).** For raw-socket clients (the Electron
  app and third-party integrators): a strategy that cannot move a file now returns `success: false`
  and the service stays up, where `drop_lbug_wal` used to return `restart_required: true` and exit.
  The field is still present and is always `false`.

### Response schemas

- **`knowledge_recover`: `restart_required` is documented as always `false` (#1088).** The shape is
  unchanged.

### Internal

- **New `wal_auto_recovery` telemetry phase `files_set_aside` (#1088).**
