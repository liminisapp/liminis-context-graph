### Upgrade notes

- **A database that neither 0.25.0 nor lbug 0.24.1 could open now recovers by itself (#1088).** If
  lcg 0.25.0 or earlier was killed in the last moments of a checkpoint, start the new version: it
  moves the frozen log aside and opens the database with all its data. Do not delete `db.wal.checkpoint`
  by hand first.

### Fixed

- **A frozen lbug log without its shadow file is recovered, not fatal (#1088).** This is the
  `Cannot recover committed checkpoint: shadow file … is missing` state. Startup,
  `knowledge_recover_full` and `knowledge_recover`'s `drop_lbug_wal` move only the frozen log, to
  `<db>.wal.checkpoint.set-aside-<timestamp>`, and keep and replay an active log.
  `rebuild_from_workspace_wal` also works on this state, and sets the whole database aside.
- **A failed rebuild no longer destroys the database (#1088).** The full rebuild (automatic and
  `rebuild_from_workspace_wal`) and `restore_from_backup` used to delete or overwrite the database
  before building a replacement. They now move it, with all of lbug's companion files, into
  `<db>.set-aside-<timestamp>/` and put it back if the replacement fails, along with any log the
  automatic recovery had just moved aside (the error names one it could not safely put back).
  `knowledge_clear_all` now removes every companion file, so a leftover one cannot stop the new
  database from opening.
- **Startup recovery no longer re-applies relationship lines from the last episode (#1088).** The catch-up replay after a
  recovery now starts just past the position the database records, not at the last episode (or, when
  that episode is not in the log, at the beginning), which applied relationship lines a second time.
  If the workspace log was reset since that position was recorded, the catch-up replays nothing and
  the recorded position is left as it was. A recorded position that trails the data (a kill between a
  write and its position update, or a database from before positions were recorded that has not been
  written since) can still repeat the lines in between.
- **`LCG_DB_PATH` with a leading `~` or with `..` is resolved at startup (#1088)**, the way the
  storage engine reads it, so that recovery finds the database and its logs. A literal `~` directory
  is no longer created in the working directory.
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
