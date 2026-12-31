### Upgrade notes

- **Windows: a database at a non-ASCII path is now refused (#1080).** If the database's absolute
  path contains any non-ASCII character (a user or workspace folder name, for example), lcg exits at
  startup instead of opening it, including a database that opened before. No file is created, moved
  or deleted. Move the workspace, or the database with its companion files, to an ASCII path, or set
  `LCG_DB_PATH` to one. macOS and Linux are not affected.

### Changed

- **Windows: lcg refuses to open a database at a non-ASCII path, with a clear error (#1080,
  [LadybugDB/ladybug#1553](https://github.com/LadybugDB/ladybug/issues/1553)).** lbug cannot
  checkpoint such a database, so it used to fail late, after accepting writes. The service now exits
  without entering degraded mode, and recovery, clear, migration and `lcg-eval` refuse the same
  paths before touching a file. No IPC or MCP method changes; a raw-socket client of an affected
  Windows workspace finds the service not running. See
  [Operations](docs/operations.md#windows-non-ascii-database-paths-are-refused).
