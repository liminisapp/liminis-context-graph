### Upgrade notes

- **Upgrading over a service that was killed or crashed is safe with the new lbug (#1087).** The
  log such a service leaves names its own extension files, which lbug 0.24.1 would load while
  replaying it; on Windows that ends the process at startup. lcg now makes lbug skip those records
  before it opens the database, on every platform. Nothing else in the log is skipped, the old
  extension files are left in place, and no operator step is needed. The first start logs one line
  per skipped file. No IPC or MCP change; raw-socket clients are unaffected.
