### Upgrade notes

- **lbug 0.21.2 → 0.24.1: the on-disk storage version goes from 47 to 55 (#930).** An existing
  database opens under the new binary with no operator step; the rewrite to storage 55 happens at
  its first checkpoint. **The change is one-way:** a database that the new build has checkpointed
  cannot be opened by an older lcg, so take a backup (or keep the WAL) before upgrading if you may
  need to roll back. The full-text indexes are rebuilt once on the first open (the lbug version
  differs from the one that built them, ADR-0649). No IPC or MCP change; raw-socket clients are
  unaffected.
- **Databases already damaged on Windows are not repaired.** The upgrade prevents new corruption
  from #719; a graph that was checkpointed on Windows under lbug 0.21.2 or earlier may already hold
  wrongly collapsed STRING or INT8/UINT8 columns. `knowledge_rebuild_from_wal` restores a graph from
  lcg's own WAL.

### Fixed

- **Windows: lbug's CHECKPOINT no longer silently corrupts STRING and INT8/UINT8 data (#719,
  #930).** The new lbug includes the upstream fix (LadybugDB/ladybug#1593) for MSVC's vectorized
  `std::minmax_element` returning a wrong min/max, which made CHECKPOINT store a column chunk as
  CONSTANT. This removes #719 from Known issues. macOS and Linux were never affected.

### Changed

- **lbug is pinned to `=0.24.1`, the bundled extensions to `v0.24.0/` (#930).** lcg keeps lbug's
  single-writer mode explicitly: multi-writer is now the engine default (LadybugDB/ladybug#1435),
  and lcg serialises its own writes, so `enable_multi_writes` is pinned to `false` (ADR-0930). It
  also pins `throw_on_wal_replay_failure`, `enable_checksums` and `auto_checkpoint` to `true`. A
  damaged lbug WAL therefore still fails the open and enters recovery; left to the engine default,
  some damage opens successfully with data silently missing. Startup also recognises lbug's new
  `Corrupted WAL record` wording as recoverable. Raw-row conversion failures that used to panic
  inside the lbug crate now surface as ordinary database errors.

### Known issues

- **Windows: a non-ASCII database path can break CHECKPOINT (#930,
  [LadybugDB/ladybug#1553](https://github.com/LadybugDB/ladybug/issues/1553)).** If the database
  path contains non-ASCII characters (a user or workspace folder name, for example), checkpoint
  cleanup can fail with `No mapping for the Unicode character exists in the target multi-byte code
  page`, and the database then refuses further writes until restart. The upstream report says
  reopening can fail too. The bug is open upstream, so lcg now refuses to open a database at such a
  path on Windows (#1080). macOS and Linux are not affected.
