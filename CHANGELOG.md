# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Pre-1.0 development; see `git log` for history before 0.1.0.

## [Unreleased]

## [0.26.0] - 2026-12-31

A minor release that moves to lbug 0.24.1, which fixes silent CHECKPOINT corruption on Windows
(#719), and makes that upgrade safe after a crash. **The storage format changes one way (47 → 55):
back up first.** `PROTOCOL_VERSION` stays 1. Full release notes:
[`docs/releases/0.26.0.md`](docs/releases/0.26.0.md).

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
  wrongly collapsed STRING or INT8/UINT8 columns. To restore it from lcg's own WAL, back up, then
  call `knowledge_rebuild_from_wal` with `{"group_id": "<id>", "force_clear": true}` once for **each**
  group (admin scope). It clears the group first and restores only what that group's WAL still holds.

- **Windows: a database at a non-ASCII path is now refused (#1080).** If the database's absolute
  path contains any non-ASCII character (a user or workspace folder name, for example), lcg exits at
  startup instead of opening it, including a database that opened before. No file is created, moved
  or deleted. Move the workspace to an ASCII path, or move the database with all its companion files
  to one and set `LCG_DB_PATH` to its new path. Setting `LCG_DB_PATH` without moving the files starts
  an empty graph. macOS and Linux are not affected.

- **Upgrading over a service that was killed or crashed is safe with the new lbug (#1087).** The
  log such a service leaves names its own extension files, which lbug 0.24.1 would load while
  replaying it; on Windows that ends the process at startup. lcg now makes lbug skip those records
  before it opens the database, on every platform. Nothing else in the log is skipped, the old
  extension files are left in place, and no operator step is needed. The first start logs one line
  per skipped file. No IPC or MCP change; raw-socket clients are unaffected.

- **A database that neither 0.25.0 nor lbug 0.24.1 could open now recovers by itself (#1088).** If
  lcg 0.25.0 or earlier was killed in the last moments of a checkpoint, start the new version: it
  moves the frozen log aside and opens the database with all its data. Do not delete `db.wal.checkpoint`
  by hand first.

### Fixed

- **Windows: lbug's CHECKPOINT no longer silently corrupts STRING and INT8/UINT8 data (#719,
  #930).** The new lbug includes the upstream fix (LadybugDB/ladybug#1593) for MSVC's vectorized
  `std::minmax_element` returning a wrong min/max, which made CHECKPOINT store a column chunk as
  CONSTANT. This removes #719 from Known issues. macOS and Linux were never affected.

- **The Windows release build no longer needs `unzip` to fetch liblbug (#1083).** GitHub's Windows
  runner stopped shipping `unzip` in Git Bash, which failed the release at the liblbug prefetch.
  The fetch script now falls back to Windows' built-in `tar.exe`. No change to the released
  binaries, or to macOS and Linux builds.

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

- **lbug is pinned to `=0.24.1`, the bundled extensions to `v0.24.0/` (#930).** lcg keeps lbug's
  single-writer mode explicitly: multi-writer is now the engine default (LadybugDB/ladybug#1435),
  and lcg serialises its own writes, so `enable_multi_writes` is pinned to `false` (ADR-0930). It
  also pins `throw_on_wal_replay_failure`, `enable_checksums` and `auto_checkpoint` to `true`. A
  damaged lbug WAL therefore still fails the open and enters recovery; left to the engine default,
  some damage opens successfully with data silently missing. Startup also recognises lbug's new
  `Corrupted WAL record` wording as recoverable. Raw-row conversion failures that used to panic
  inside the lbug crate now surface as ordinary database errors.

- **Windows: lcg refuses to open a database at a non-ASCII path, with a clear error (#1080,
  [LadybugDB/ladybug#1553](https://github.com/LadybugDB/ladybug/issues/1553)).** lbug cannot
  checkpoint such a database, so it used to fail late, after accepting writes. The service now exits
  without entering degraded mode, and recovery, clear, migration and `lcg-eval` refuse the same
  paths before touching a file. No IPC or MCP method changes; a raw-socket client of an affected
  Windows workspace finds the service not running. See
  [Operations](docs/operations.md#windows-non-ascii-database-paths-are-refused).

- **Recovery keeps what it replaces, so it uses disk space (#1088).** Set-aside files and directories
  are never removed automatically. Delete them once you have checked your data; see
  [Operations](docs/operations.md#set-aside-files-what-recovery-keeps-and-what-you-may-delete).
- **BREAKING for raw-socket clients: `knowledge_recover` no longer exits the service (#1088).** This
  affects the Electron app and third-party integrators: a strategy that cannot move a file now returns `success: false`
  and the service stays up, where `drop_lbug_wal` used to return `restart_required: true` and exit.
  The field is still present and is always `false`.

### Response schemas

- **`knowledge_recover`: `restart_required` is documented as always `false` (#1088).** The shape is
  unchanged.

### Internal

- **New `wal_auto_recovery` telemetry phase `files_set_aside` (#1088).**

### Known issues

- **Windows: a non-ASCII database path can break CHECKPOINT (#930,
  [LadybugDB/ladybug#1553](https://github.com/LadybugDB/ladybug/issues/1553)).** If the database
  path contains non-ASCII characters (a user or workspace folder name, for example), checkpoint
  cleanup can fail with `No mapping for the Unicode character exists in the target multi-byte code
  page`, and the database then refuses further writes until restart. The upstream report says
  reopening can fail too. The bug is open upstream, so lcg now refuses to open a database at such a
  path on Windows (#1080). macOS and Linux are not affected.

## [0.25.0] - 2026-12-15

**A minor release that makes reads lean and pageable, and adds detached ingest jobs, a one-call entity context read and an opt-in loopback TCP listener.** It changes default reply shapes, so it is **BREAKING for raw-socket and MCP clients** in three places, each detectable by a feature string: edge reads drop endpoint mention lists and entity mention lists are capped (`lean_reads`, #1033), passage search leaves out superseded passages (`passages_exclude_superseded`, #1054), and read replies are capped at `LCG_RESPONSE_MAX_BYTES` with cursor paging on seven more reads (`read_paging`, #1034). Most of it comes from community requests (#1022, #1023, #925, #841, #834, #1052, #1053, #1017). No storage migration, lbug stays 0.21.2, and `PROTOCOL_VERSION` stays 1: as in 0.20.0 and 0.21.0, the breaking changes are announced through feature strings rather than a protocol bump. Full release notes: [`docs/releases/0.25.0.md`](docs/releases/0.25.0.md).

### Upgrading

- **BREAKING for raw-socket and MCP clients (#1033): edge reads no longer return endpoint mentions
  by default, and entity mention lists are capped.** A client that reads
  `edge["episode_uuids"]` / `edge["source_descriptions"]`, or expects a complete `episode_uuids` on
  an entity, must change. To get the old edge shape pass
  `include: ["endpoint_mentions"]` on `knowledge_get_entity_neighbors`,
  `knowledge_list_relationships`, `knowledge_find_relationships`, `knowledge_get_edges_by_group`
  or `knowledge_get_edges_by_uuids`. To get (up to) the old entity lists pass
  `mentions_limit: 500` (the maximum); to read every mention page `knowledge_get_episodes` with
  `entity_uuid`. Detect the new behaviour with the `lean_reads` feature string in
  `knowledge_capabilities`. The edge's own provenance (`episodes`,
  `episode_source_descriptions`, `belief`) is unchanged.

### Upgrade notes

- **Read replies are now capped at `LCG_RESPONSE_MAX_BYTES` (#1034, implements #1023).** This is the
  one behavioural change for existing callers, and it is not **BREAKING** for any client whose
  replies stay under the 16 MiB default. A pageable read whose reply would pass the ceiling is now
  cut at an item boundary and returned with `truncated: true` and a `next_cursor`, instead of being
  emitted whole; a read that cannot be paged fails with JSON-RPC `-32007`
  (`error.data.reason: "response_too_large"`) and the oversized line is never written. Raw-socket
  clients, the liminis Electron app (`graphiti_service.py`) and `--mcp-stdio` / `--connect` MCP
  clients that read very large replies (a hub's neighbors, a whole group) must follow `next_cursor`
  or handle the error. A call with no `cursor` whose reply is under the ceiling returns exactly what
  it did before, and unpaged `knowledge_list_relationships` and `knowledge_get_entity_neighbors`
  keep their order. A cut unpaged `knowledge_list_relationships` call continues only through the
  rows its own `num_results` selected. Detect the new behaviour with the `read_paging` feature
  string in `knowledge_capabilities`.
- **`num_results` is now validated on the paged reads (#1034, FR-010).** A value that is zero,
  negative or not an integer is invalid-params (`-32602`, `reason: "invalid_params"`) with or without
  a `cursor`. Before, `knowledge_find_entities`, `knowledge_find_relationships` and
  `knowledge_get_entity_neighbors` read it with a lenient parse (`0` returned an empty page, a
  negative or non-integer value fell back to the default), and `knowledge_list_relationships`
  answered `num_results <= 0` with `-32000`. `knowledge_walk` previously ignored `num_results` and now
  validates it too. Callers that pass such a value must stop; valid positive values behave as before.
  `knowledge_get_edges_by_group` and `knowledge_get_nodes_by_group` are the exception: without a
  `cursor` they still ignore `num_results` and return the whole group, as before.
- **`knowledge_get_edges_by_group` and `knowledge_get_nodes_by_group` now return in a defined order
  (#1034):** `created_at`, then `uuid`. It was previously unspecified.

- **`health_check` is `busy` for the whole of a detached ingest job (#1039).** Not **BREAKING**, but
  observable: while a job started with `knowledge_process_batch` `detach: true` runs (possibly hours),
  `health_check` answers `ok: true, healthy: false, state: "busy", ready_for_reads: true,
  activity: "ingesting"` with `job_id` and `progress {done, total, elapsed_seconds}`, even while the
  job is only extracting and the write lock is free. `knowledge_status` carries the same `activity`,
  `job_id` and `progress` while a rebuild or ingest job runs. Raw-socket clients, the liminis Electron
  app (`graphiti_service.py`) and supervisors that gate on `healthy` before sending writes keep
  waiting, as for a rebuild; probes that gate on `ok` or `ready_for_reads` are unaffected. Nothing
  changes unless a client opts in with `detach`. Do not restart the service for `busy`: a restart
  loses the job. `activity` gains the value `ingesting`; clients that switch on it should tolerate it.

- **BREAKING for raw-socket clients: `knowledge_search_passages` no longer returns superseded
  passages by default (#1054, implements #1052).** A passage whose episode is no longer believed
  at the query instant (a revised chunk's old text, a `chunk_removed` or retired chunk, a replaced
  document, an uncommitted document revision) is now left out of every mode (`vector`, `hybrid`,
  `rerank` / `expand`, `queries`) and whatever `belief_aware` or `LCG_PASSAGE_BELIEF_AWARE` says.
  Before, the stale text came back ranked about 1e-9 below its replacement, so a client that
  quoted the top passages could quote text that had been replaced. The exclusion runs before
  `num_results` is applied, so you still get up to `num_results` current passages. A supersession
  scheduled for a future instant is still believed and is still returned. Raw-socket clients, the
  liminis Electron app (`graphiti_service.py`) and `--mcp-stdio` / `--connect` MCP clients that
  show history or audit views must send **`include_superseded: true`** to get the old results
  back. Detect the new behaviour with the `passages_exclude_superseded` feature string in
  `knowledge_capabilities`.

### Added

- **`lcg-eval graph-qa --rescore <graph-qa.json>` (#915).** Re-scores a recorded report with the
  current scorer, offline, and prints old, new and delta per runner. No raw-socket client is
  affected: this is an `lcg-eval` change only.

- **`lcg-eval --min-coverage <PERCENT>` and a baseline recorder (#1031).** `--min-coverage` refuses
  to run, before any outbound call, when a `cassette:` backend holds the `extract` keys of fewer than
  PERCENT of the requested chunks (by key, so a cassette recorded under a different ontology counts as
  uncovered); `--dry-run` previews the refusal. `04-full-run.sh` now passes `--min-coverage 90`, so a
  25-chunk qwen capture is no longer replayed over the full corpus; set `LCG_EVAL_ALLOW_PARTIAL=1` to
  run anyway (the shortfall is printed). New `crates/eval/scripts/03b-record-baseline.sh [LIMIT]`
  records the hosted baseline cassette `04` replays, with no judge calls.

- **`fields` projection on the edge reads, `knowledge_walk` and the entity reads (#1033).**
  Only the named keys are returned. Naming `episode_uuids` or `source_descriptions` on an edge
  without `include: ["endpoint_mentions"]` is rejected with `-32000` (like any other invalid `fields`). `knowledge_get_entity_neighbors`
  takes `fields` for edges and `node_fields` for nodes.
- **`entity_uuid` filter on `knowledge_get_episodes` (#1033).** Pages every episode that mentions an
  entity, newest first, with `cursor` and `fields`.
- **`lean_reads` feature string (#1033).** Listed by `knowledge_capabilities`.

- **Cursor paging on seven more reads (#1034).** `knowledge_list_relationships`,
  `knowledge_get_edges_by_group`, `knowledge_get_nodes_by_group`, `knowledge_get_entity_neighbors`,
  `knowledge_walk`, `knowledge_find_relationships` and `knowledge_find_entities` take `cursor`
  (`""` starts) and return `next_cursor` (`null` at the end), in the ADR-0667 shape, with
  `num_results` as the page size (default per read, at most 10,000).
  - List reads order by `created_at` then `uuid` and push the keyset and `LIMIT` into the query.
  - Ranked searches and the walk page one snapshot of the first page's ranking, so a walk yields
    each hit exactly once even while the graph changes.
  - `knowledge_get_entity_neighbors` pages the hub's *edges*, with the nodes each page reaches.
  - A malformed cursor, one from another read, or one replayed with different membership params is
    invalid-params (`-32602`, `reason: "invalid_cursor"`). `knowledge_get_episodes` and
    `knowledge_list_entities` keep their `-32000` cursor errors.
- **Filters on `knowledge_list_relationships` (#1034, absorbs #691).** `relation_types`,
  `source_uuid`, `target_uuid`, `endpoint_uuid`, `source_kind`, `target_kind`, `valid_at` and
  `invalid_at`, composing with each other, with `cursor` and with `fields`. A full walk with `fields`
  yields `relationship_count` edges on a well-formed graph.
- **`LCG_RESPONSE_MAX_BYTES` (#1034).** The reply ceiling (default 16 MiB, 4 KiB to 2 GiB), validated
  at startup, applied on the socket, the named pipe and `--mcp-stdio`. `knowledge_get_episodes` and
  `knowledge_list_entities` are cut at an item boundary under it too.
- **`limits` in `knowledge_capabilities` and the `read_paging` feature (#1034).** Reports
  `response_max_bytes`, `row_ceiling` (always `null`), `max_page_size` and the
  `default_page_size` of each of the seven paged reads (`knowledge_get_episodes` and
  `knowledge_list_entities` keep their own page parameters and are not clamped or listed).
  Over `--mcp-stdio` a `response_too_large` error still reports the configured `limit_bytes`; its
  message gives the lower effective limit that leaves room for the wire encoding.

- **Detached `knowledge_process_batch`: a job id, status and cancel that survive a disconnect (#1039,
  implements #925).** With `detach: true` the call validates the request as before, returns
  `{job_id, total}` at once and runs the batch in the background; a disconnect does not cancel it.
  Without `detach` nothing changes. A detached run builds the same graph and result as a connected
  run of the same list. Feature string `detached_batch`.
  - `knowledge_job_status` (read) returns `state` (`running`, `completed`, `cancelled`, `failed`),
    `counts`, `extraction_concurrency`, the entries completed so far in list order (paged with
    `cursor` / `next_cursor`) and, once finished, `success`, `duration_seconds` and
    `deadline_exceeded`.
  - `knowledge_job_cancel` (write) stops a running job as a disconnect stops a connected batch: a
    commit in flight finishes, unstarted items are `not_run`. The job keeps the one-job slot until
    that commit ends, so poll `knowledge_job_status` until `state` leaves `running` before
    resubmitting.
  - One detached job runs per service; a second is refused (`-32000`, `reason: "ingest_job_running"`,
    the running `job_id`). Finished records are kept 1 hour, the last 16.
  - Jobs live in memory. After a restart the old id gives `job_not_found` with `service_started_at`;
    resubmit the same batch (committed units are adopted, unchanged documents are no-ops).
  - Over `--connect` `detach` is forwarded to the daemon; a standalone `--mcp-stdio` process refuses
    it (`-32602`) because it exits with its client.
  - New MCP tools `knowledge_job_status` and `knowledge_job_cancel` (64 in total); published params
    and result schemas for both, and `knowledge_process_batch`'s result schema becomes a union with
    the `{job_id, total}` reply. See [ADR-1039](docs/adr/1039-detached-ingest-jobs.md).

- **`knowledge_entity_context`: one LLM-free read of an entity's excerpts, facts and neighbours (#1041, implements #841).**
  A read-scope method and MCP tool that replaces the multi-call recipe clients used for caller-side
  synthesis (`knowledge_find_entities`, a scan of recent episodes, substring-matching the entity's
  name against their text, and a `knowledge_get_entity_neighbors` call per seed). Give `entity_uuid`,
  or `name` plus an optional `kind` (resolved exactly as `knowledge_resolve_entity`; an unresolved
  name is `found: false`). The reply holds the entity with capped mentions; `excerpts`, the newest
  live episodes that stored-`MENTIONS` the entity (never text-matched), each with a bounded `text`
  passage; `facts`, the entity's top edges ranked believed, then `corroboration`, then newest, with
  their own provenance and `belief` and no endpoint mentions; and `neighbors`, the distinct entities
  at the other end of those facts with the `relation_types` that link them. `max_excerpts`
  (10), `max_facts` (20), `max_neighbors` (20) and `excerpt_chars` (400) bound it; every list has
  `counts` (`total`, `returned`, `truncated`) and a cut list a `next` hint naming the paged read
  that continues it. The reply fits `LCG_RESPONSE_MAX_BYTES` by cutting lists at item boundaries,
  never failing. A fixed number of read queries per call, independent of the entity's mention
  count. Additive: no existing method, storage, WAL or migration changes, and no LLM call
  (ADR-0820). Detect it with the `entity_context` feature string in `knowledge_capabilities`.
  Raw-socket clients (the liminis Electron app's `graphiti_service.py`) are unaffected; MCP clients
  gain one read-scope tool.

- **Opt-in loopback TCP listener with token authentication, for sandboxed clients (#1042,
  implements #834).** The macOS App Sandbox blocks a sandboxed app (and every helper it spawns)
  from opening the Unix socket, which used to need a hand-made `socat` bridge open to every local
  process. `--listen-tcp <ip>:<port>` / `LCG_LISTEN_TCP` now also serves the same JSON-RPC on a
  loopback TCP port, beside the socket. It is **off by default**: without it nothing is bound and
  no file is created, so nothing changes for existing raw-socket clients, the liminis Electron app
  (`graphiti_service.py`) or MCP clients.
  - Only loopback IP literals are accepted (`127.0.0.0/8`, `[::1]`; port `0` picks a free port).
    A wildcard, any other address, an IPv4-mapped address, a hostname, an empty value or a port
    already in use fails startup naming the setting. macOS and Linux only: setting it on Windows
    fails startup.
  - Every TCP connection starts with a **mutual challenge-response handshake**, so the token
    never crosses the connection:
    - the server greets with `auth_challenge` and a fresh 32-byte nonce;
    - the client answers `auth` with its own nonce and an HMAC-SHA256 proof keyed with the token;
    - the server replies with its own proof, which the client checks before sending any request.

    After that the connection behaves exactly like a socket connection: every method, streaming,
    deadlines and `--writable-groups`. Two new error codes close the connection: **`-32008`**
    (`auth_required`: the first line was not an `auth` request) and **`-32009`** (`auth_failed`:
    a wrong, malformed or missing proof). Before authenticating, a connection gets 10 s from
    accept to send one line of at most 4096 bytes, and at most 64 connections may wait at once.
    The wire format is in `docs/ipc-mcp-reference.md`.
  - The token file (default `.lcg/service.token`, beside the socket; `--tcp-token-file` /
    `LCG_TCP_TOKEN_FILE` to move it) is created `0600` with a random token if absent and reused
    across restarts. A file readable by other users, a symlink, a directory, another user's file or
    a malformed one fails startup (never tightened).
  - The endpoint file `.lcg/service.tcp.json` records the bound address, port and the token file's
    absolute path (never the token), and is removed on graceful shutdown.
  - Attached MCP mode reaches the listener too: `--mcp-stdio --connect tcp://127.0.0.1:<port>
    --tcp-token-file <path>`, running the handshake on every dial, forwarding nothing to a peer
    that cannot prove it holds the token, and keeping its `--scope`.
  - `auth` is also answered on the Unix socket and named pipe, as a no-op success (it used to be
    `Method not found`); it is never required there. Not **BREAKING**: no existing method changes.
  - Detect support with the new `tcp_listener` feature string in `knowledge_capabilities`
    (reported on macOS and Linux builds whether or not the listener is enabled).
  - Over TCP there is no half-close: read EOF cancels an in-flight `knowledge_process_chunk` /
    `knowledge_process_document`, so a TCP client must keep its write side open until it has read
    the response. See [ADR-1042](docs/adr/1042-opt-in-loopback-tcp-listener-token-auth.md) and the
    integrator guide's "Sandboxed macOS apps" section.

- **`include_superseded` on `knowledge_search_passages` (#1054).** Optional boolean, default
  `false`; `true` returns the superseded passages too, each ranked below its successor when
  `belief_aware` is on. Also an MCP tool parameter.
- **`belief` on every passage (#1054).** `current` or `superseded` whenever the episode's
  supersession state is known, not only on a reranked passage. A superseded passage also carries
  `superseded_at`, `superseded_by` and `supersession_reason`. A revised chunk keeps its `name`, so
  cite and de-duplicate by `uuid`, not `name`. The response schema gains the three fields.

### Fixed

- **Cassette recordings no longer write the same key twice, and exact-duplicate lines load (#1010).**
  `LCG_RECORD_LLM` and `lcg-eval --record-cassette` now write one record per request key for every
  call type (`consolidate_summary` could previously repeat), so a live recording replays instead
  of failing with `CassetteDuplicateKey`.
  - Cassettes already recorded with a repeated key and an identical response now load, with a
    warning naming the file, key and lines. A repeated key with a *different* response still fails.
  - The `lcg-eval` post-recording record-count check accounts for the skipped repeats.
  - The `claude-haiku-4-5` model alias is now priced like `claude-haiku-4-5-20251001`, so
    `estimated_cost_usd` is no longer 0 for it.

- **A document revision now supersedes doc-less chunk-mode episodes of the same source (#1055,
  implements #1053).** `knowledge_process_document` found the chunk-mode episodes to replace by
  `doc_id` alone, so a client that called `knowledge_process_chunk` with a `source_file` and no
  `doc_id` ended up with the old episodes live beside the document's, and the same text counted
  twice. Each revision now also supersedes live, chunk-mode episodes of the same group that have no
  `doc_id` and whose stored `source_file` equals the document's `doc_id` (or, for legacy rows with
  no stored `source_file`, that `knowledge_delete_by_source` attributes to it), and lists them in
  `mode_transition_superseded_episode_uuids`. This includes strays written in chunk mode after an
  earlier revision. Exact identity only: no prefix or substring match, and episodes with a different
  `doc_id`, document-mode episodes and other groups are never touched. Not **BREAKING**: the
  response field and its type are unchanged, and no storage, WAL or contract change is involved.
  Clients that worked around this by calling `knowledge_delete_by_source` can stop; that call also
  removes document-mode rows.

- **Extraction no longer fails when a model string-encodes the `entities`/`edges` array (#1056, #1017).**
  Claude models occasionally return that array as a JSON-encoded string
  (`{"entities": "[{...}]"}`) instead of a real array; the unit was classified `schema_invalid`
  and committed nothing even though the data was complete. The array is now decoded once (never
  recursively, and only when the string holds a JSON array) and goes through the normal per-item
  salvage. Any other string still fails as `schema_invalid`. Each repair emits a new
  `structured_output_repair` telemetry event (`repair: "decoded_string_array"`) alongside the usual
  `structured_output_parse`, and `lcg-eval` reports it as `structured_output.decoded_string_array`.
  No change to prompts, tool schemas, retry policy or storage.

### Changed

- **`lcg-eval graph-qa` scores answers one to one on whole tokens (#915).** A returned answer is
  now credited against at most one gold answer and each gold answer at most once (maximum
  bipartite matching), and a prediction matches a gold answer only on equal or contiguous whole
  tokens, not a raw substring. A single generic answer such as `["Core"]` no longer scores F1 = 1.0
  against a five-project list (it scores 1/3). **graph-qa scores are not comparable across this
  boundary:** scores recorded before this change were produced
  by scorer v1. Re-scoring the recorded `lcg-eval graph-qa` runs (E17, g110, graph-gold v6, PR #913
  validate) under v2 changed no score, so those figures hold under v2; E13 was a local probe with
  no report in this format and stays scorer v1. Every report now names its scorer (`graph-qa-score-v2`) in the
  header and in `meta.scorer_version`. See ADR-0915.

- **The reference backend is no longer judged against itself (#1031).** In reference judge mode
  `lcg-eval` skips the reference's self-comparison (three judge calls per chunk, always 1.0), so the
  reference's `judged_*` fields in the JSON report are `null` (`n/a` in the text report) and a run with
  only the reference makes no judge calls. Strict F1 is unchanged. Readers of `baseline.judged_*` in a
  report must expect `null`. Existing judge caches stay valid.
- **`eval.yml` no longer sets `LBUG_BUILD_FROM_SOURCE` (#1031),** matching `ci.yml`, `release.yml` and
  `bench.yml`.

- **Lean edge and entity reads (#1033, implements #1022).** A `knowledge_get_entity_neighbors`
  reply with `num_results: 150` on a hub entity was 7-50 MB because every edge repeated both
  endpoints' mention lists; it is now a few kilobytes per edge.
  - Edge reads omit `episode_uuids` and `source_descriptions` unless `include:
    ["endpoint_mentions"]` is given. On `knowledge_find_relationships`,
    `knowledge_get_edges_by_group` and `knowledge_get_edges_by_uuids` they were always `[]`, so the
    include returns `[]` there. `knowledge_walk` edges never carried them and are unchanged.
  - Entity reads (`knowledge_get_entity_neighbors` nodes, `knowledge_list_entities`,
    `knowledge_get_entities_by_source`) return at most 20 mentions, newest first (the order was
    previously unspecified), plus `mention_count` and, when cut, `mentions_truncated: true`.
    `knowledge_find_entities` with `include_episodes` keeps its existing default of 50 live
    episodes (`episodes_truncated`, ADR-0857) and also reports `mention_count` and
    `mentions_truncated`. `mentions_limit` raises or lowers the cap on every entity read, up to 500.

- **A demoted passage's `score` is not materially lowered (#1054).** ADR-0806 said it "is lowered
  as well"; it is set to just below its successor (a margin of about 1e-9). The documentation and
  the MCP tool text now say so; read `belief` to tell a superseded passage from a current one.
- **The eval harness's `lcg-passages*` configurations send `include_superseded: true` (#1054)** so
  the committed baselines stay comparable.

### Security

- **What enabling `--listen-tcp` changes (#1042).** Any local process that can read the token file
  can connect, with the full method surface; the socket's filesystem-permission check does not
  apply to TCP clients. There is no TLS (loopback only) and one token per service. A browser's
  request to the port (including through DNS rebinding) is refused before anything runs, because
  the first line must be a JSON `auth` request with a proof made from the token. The token never
  crosses the connection: a process that binds the port while the service is down learns nothing
  about the token. Both proofs also cover the service's port (the client's dialled port, the
  service's own bound port), so such a process cannot relay a client's session to the service
  restarted on another port either; the client gets an authentication failure. Proofs are
  compared in constant time, and the token
  is never logged, returned or written to the endpoint file. To rotate it, stop the service, delete
  or replace the token file, and restart. Known limit: any local process can occupy the 64
  pre-authentication slots and lock TCP clients out (the socket is unaffected). Refusals are
  logged at most 10 per 10 s, with the rest counted by reason in a summary line, so a connection
  flood cannot grow the log without bound. See the threat model in `docs/operations.md`.

### Response schemas

- **Result schemas for the edge and entity reads (#1033).** `episode_uuids` and `source_descriptions`
  on `GraphEdge` / `RelationshipEdge` are optional; entities gain optional `mention_count` and
  `mentions_truncated`; every affected method's params schema gains `include`, `fields`,
  `node_fields`, `mentions_limit` or `entity_uuid` as listed above.

- **Paged result fields (#1034).** The seven reads' results gain optional `next_cursor` and
  `truncated`; `knowledge_get_entity_neighbors` and `knowledge_walk` results are described per page;
  the params schemas gain `cursor`, `num_results` where missing and the `knowledge_list_relationships`
  filters; the `knowledge_capabilities` result gains `limits`.

- **New `contract/knowledge_entity_context.schema.json` and
  `contract/params/knowledge_entity_context.params.schema.json` (#1041).**

### Documentation

- **Complete refresh of the published documentation site (#1024).** Every page in the site's
  sidebar, and the landing page, was re-read and checked against the code; wrong statements were
  fixed and removed features deleted. Corrections a reader would notice:
  - Getting Started: released macOS and Linux binaries link OpenSSL 3 dynamically and need it
    installed (only Windows links it statically); Windows install (PowerShell installer, `.zip`,
    named-pipe endpoint) is documented, and `lcg-eval` is noted as shipping.
  - Configuration is the single list of environment variables and CLI flags. It adds
    `LCG_LBUG_HOME` and `--connect-eager` and states missing defaults; telemetry no longer gives a
    30 s `LCG_SHUTDOWN_TIMEOUT_MS` default (it is 5000 ms).
  - IPC & MCP Reference: ten streaming methods, not six; `knowledge_process_batch` heartbeats and
    is not bridged to MCP; `summary_embedding` (#470) is live; unknown params produce a `warnings`
    entry rather than being silently ignored; the non-existent `knowledge_graph_search` is gone.
  - The evaluation pages lead with what each `lcg-eval` evaluation measures, how to run it, and the
    latest recorded result with its source run, instead of "pending" sections. The full-corpus
    runbook describes the current scripts. Superseded material (the April 2026 Python-pipeline
    rankings, the July 2026 run narrative, the #823 acceptance plan) moved to `docs/history/`.
  - Links to the old `verveguy/liminis-context-graph` repository now point at
    `liminisapp/liminis-context-graph`, and links to unpublished files that 404'd on the site now
    use GitHub URLs. `docs/llms.txt` lists every sidebar page.
  No page URL changed. No raw-socket client behaviour changed.

- **Docs cleanup after #1024 (#1025, absorbing #1028 and #1029).** Text-only; no behaviour change.
  - `lcg-eval --help` now points at `docs/testing-and-evaluation.md` (and its published page)
    instead of a README section that no longer exists. The same stale pointer is fixed in the
    `lcg-eval` module docs and the eval scripts README, which also no longer claims `04` re-verifies
    the model server (`03`, and `06` with a live qwen leg, do).
  - The `lcg-eval` pairwise-judging skip message now names every accepted Anthropic provider
    setting (`ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_BASE_URL`) rather than only
    `ANTHROPIC_API_KEY`.
  - The MCP server's `instructions` text now points at the "MCP-over-stdio transport" section of
    the IPC & MCP Reference rather than the README's MCP section.
  - The retrieval-v2 fixture README records `review.json` as reviewed (2026-11-18); the
    `06-ontology-matrix.sh` header quotes the recorded Haiku self-agreement figures (0.956 judged
    entity F1, 0.380 strict edge F1); comment and example fixes in `cassette.rs`, `batch.rs` and
    `scripts/stage-contract-assets.sh`.
  - Test Providers now has a sidebar entry after Testing & Evaluation; its claims were checked
    against the code and needed no correction.
  - `docs/examples/ontology.example.yaml` now agrees with `docs/ontology.md` on strict mode (nothing
    is dropped for its type alone) and on relation signatures (enforced at ingest in both modes),
    and shows `aliases`, `inverse_aliases`, `symmetric`, list-valued signatures and
    `short_name_resolution`, naming the fields it omits.

- **Read paging guide (#1034).** `docs/ipc-mcp-reference.md` (protocol, filters, ceiling,
  `response_too_large`), `docs/integrator-guide.md` (walking a group or a hub) and
  `docs/configuration.md` (`LCG_RESPONSE_MAX_BYTES`), with
  [ADR-1034](docs/adr/1034-read-paging-and-response-size-guard.md).

- **`docs/ipc-mcp-reference.md`** documents the method, its params, ranking, excerpt rule and size
  behaviour; **`docs/integrator-guide.md`** replaces the multi-call caller-side synthesis recipe with
  this call.

- **Chunk-to-document guidance (#1055).** `docs/integrator-guide.md` tells chunk-mode clients that
  may later switch to send `doc_id` (or a `source_file` equal to the future `doc_id`) and states what
  the fallback matches and excludes; [ADR-1055](docs/adr/1055-document-mode-adopts-docless-chunk-rows.md)
  records the decision and amends ADR-0785 FR-023.

### Internal

- **CI runs the binary it ships, and the post-test checks run in parallel (#1021).**
  `cargo test --release` used to recompile the release graph with a different feature set (a dev-dependency
  enabled `tokio/test-util`, `serde_json/float_roundtrip`, and features on `hashbrown`, `num-traits`,
  `regex-automata`) and overwrite `target/release/liminis-context-graph`, so the suite and the e2e jobs
  did not exercise the shipped binary. The two feature sets now agree, and a CI guard
  (`scripts/assert-test-build-reused.sh`) fails the build, naming the crate, if the test compile
  rebuilds anything the release build built. R-003, the bench compile-check and clippy moved to a new
  `post-test-checks` job that runs alongside `test`. The paused-time tests moved behind the lcg-core
  feature `paused-time-tests`; run the suite with `scripts/cargo-test-all.sh`.
  - **Shipped binary:** gains `serde_json/float_roundtrip` (JSON floats parse round-trip-exact, slightly
    slower; the IPC wire format is unchanged) and crate-internal features on `hashbrown`, `num-traits`
    and `regex-automata`. It gains no `tokio/test-util`. Raw-socket clients (the Electron app via
    `graphiti_service.py`): no change.

- **Docs CI catches off-site links and runs the Rust tests when a doc they parse changes (#1026, #1027).**
  CI and site tooling only; no change to the IPC contract or to any client.
  - The docs link check now fails a same-host link that leaves the docs base (for example a
    relative `../native/...` link from a published page), on both the root and versioned builds. It
    used to pass them although they 404 on the site. A regression test for the checker runs in the
    existing `Build site and check internal links` job.
  - A PR touching only `docs/ipc-mcp-reference.md`, `docs/integrator-guide.md`,
    `docs/test-providers.md`, or another file that Rust reads at compile time (prompts, the pricing
    table, `LBUG_EXTENSION_VERSION`, eval fixtures) now runs the Rust job instead of taking the
    docs-only fast path. A new guard in the `changes` job fails when an `include_str!`/`include_bytes!`
    target is not classified that way. No required status-check names change.

- **The paused-time tests build and run in their own parallel CI job (#1058).** #1021 left the
  paused-time pass (tokio `test-util`) inside `build-release`, where it recompiled tokio's closure and
  lcg-core's lib on the critical path and reran every lib test. `build-release` now compiles only the
  release feature set, and a new `paused-time tests (ubuntu-latest)` job, which `test (ubuntu-latest)`
  needs, runs only the 25 `start_paused` unit tests (now in a `paused_time` module in each of four
  `mod tests`) and `extractor_retry`. `scripts/cargo-test-all.sh` gains `--only=suite|paused`; with no
  flag it runs everything, as the local pre-commit gate does. `scripts/assert-paused-time-coverage.sh`
  fails the job if a `start_paused` test exists that was not run. No change to the shipped binary or to
  any required check name.

## [0.24.2] - 2026-12-04

**A patch release that makes extraction ride out throttling and dropped connections (#1015).** Every extractor backend (Anthropic, OpenAI-compatible HTTP and the UDS sidecar) now retries HTTP 429/503 (and 529 on Anthropic), and a request that fails before any response arrives, with jittered exponential backoff that honours `Retry-After`. That covers all six call types. A throttled run builds the same graph as an unthrottled one, so the 0.24.x extraction and consolidation concurrency is safe on a rate-limited endpoint. No storage migration, `PROTOCOL_VERSION` stays 1, lbug stays 0.21.2, and no feature string or response field is added. Full release notes: [`docs/releases/0.24.2.md`](docs/releases/0.24.2.md).

### Upgrading

- **Drop-in from 0.24.1.** Nothing to migrate. Retry is on by default (`LCG_EXTRACTION_RETRIES=3`, `0` disables it). If you match on extractor error text, see Changed below: after a retry the final error names the retries, and the Anthropic classify, judge and consolidation errors now read `chat completion HTTP <status>: <body>`.

### Added

- **Every extractor backend retries throttling and transient connection failures (#1015, [ADR-1015](docs/adr/1015-shared-transient-retry-for-extractor-backends.md)).** The OpenAI-compatible backend (`LCG_EXTRACTION_URL` / `--extractor-http`, and the UDS sidecar) used to fail a call on the first HTTP 429; the Anthropic backend retried only 429/529 on fixed delays, ignoring `Retry-After`. Now one policy covers both backends and all six call types (entity and edge extraction, summary consolidation, the dedup judge, entity and relation classification): HTTP 429 and 503 (and 529 on Anthropic) and a request that fails before any response arrives (refused or reset connection, DNS or TLS failure, the peer closing early) are retried with jittered exponential backoff, honouring `Retry-After`. A client-side timeout, 502/504 and every other 4xx/5xx are not retried. A throttled run now builds the same graph as an unthrottled one, so raising `LCG_EXTRACTION_CONCURRENCY` / `LCG_CONSOLIDATION_CONCURRENCY` against a rate-limited endpoint is safe, and an integrator no longer needs to pin extraction concurrency to 1 for that reason.
  - New `LCG_EXTRACTION_RETRIES` (default `3`, `0` disables retry) and `LCG_EXTRACTION_RETRY_MAX_BACKOFF_MS` (default `30000`), read per request; see [Configuration](docs/configuration.md).
  - New `llm_retry` telemetry event (per retry and per give-up, with call type, backend, reason `rate_limited`/`transport` and status) so an operator can see throttling; see [Telemetry](docs/telemetry.md#llm_retry).

### Changed

- **Final extractor errors name the retries.** After at least one retry an exhausted call fails with e.g. `entity extraction HTTP 429 (after 3 retries)` or `entity extraction failed after 3 retries: transport error: …`; with no retry the text is unchanged. The Anthropic classify, judge and consolidation calls now report `chat completion HTTP <status>: <body>` instead of the HTTP client's `HTTP status client error` text. Clients matching on the old strings should match the status instead.

## [0.24.1] - 2026-12-03

**A patch release that speeds up summary consolidation without changing the graph (#1012).** After 0.24.0 moved extraction off the critical path, consolidation became the bottleneck of an ordered rebuild: a unit merged its entities' summaries one at a time. Merges into different entities never depend on each other, so they now run up to four at once, and merges into one entity stay in order. Every request sent to the model is byte-identical to 0.24.0, so the graph is the same and recorded cassettes replay unchanged. No storage migration, `PROTOCOL_VERSION` stays 1, lbug stays 0.21.2, and no feature string is added. Full release notes: [`docs/releases/0.24.1.md`](docs/releases/0.24.1.md).

### Upgrading

- **Drop-in from 0.24.0.** Nothing to migrate or configure. A backend can now see up to `LCG_EXTRACTION_CONCURRENCY` + `LCG_CONSOLIDATION_CONCURRENCY` calls at once (8 at the defaults). Lower `LCG_CONSOLIDATION_CONCURRENCY` (or set it to `1` for 0.24.0's timing) if your endpoint accepts fewer.

### Changed

- **Summary consolidation runs for up to N entities at once within a unit, with the same graph
  (#1012).** When a unit merges extracted entities into several existing entities, their summary
  consolidations (ADR-0651) now overlap, up to N = `LCG_CONSOLIDATION_CONCURRENCY` (default `4`,
  clamped to `1`–`32`, read per request; an unparseable value warns and uses the default). The
  consolidations for any one entity still run one at a time in decision order, each on the
  previous result, so every consolidation request and every summary is the one a serial run
  produces, and recorded cassettes replay with no misses and no re-recording. `1` reproduces the
  old call order and timing. Applies to `knowledge_process_chunk`, `knowledge_add_episode`,
  document units and `knowledge_process_batch` items. Units still resolve and commit one at a time
  in order (ADR-1006). A backend can now see up to `LCG_EXTRACTION_CONCURRENCY` +
  `LCG_CONSOLIDATION_CONCURRENCY` calls at once (8 at the defaults); lower either for a tight
  backend. See [ADR-1012](docs/adr/1012-concurrent-consolidation-of-distinct-entities.md).
  No client action is needed and nothing is breaking.

### Response schemas

- `contract/knowledge_status.schema.json` gains the top-level integer `consolidation_concurrency`
  (1–32) in every status shape: the effective `LCG_CONSOLIDATION_CONCURRENCY` (#1012). Additive;
  raw-socket clients (the Liminis app's `graphiti_service.py`) can ignore it. Not breaking.

## [0.24.0] - 2026-12-03

**A minor release: parallel ingest that builds the same graph (#956).** Extraction, the LLM call, now runs for up to four units at once, while resolution and commit stay one unit at a time and in order. The graph is exactly the one a serial ingest builds. `knowledge_process_document` does this inside a document by default, and the new `knowledge_process_batch` does it across documents and chunks. Separately, concurrent ingests on separate connections no longer create exact-name duplicate entities. On the `retrieval-v2` corpus, ingest at N = 4 was 2.6× faster than at N = 1, and the graph was identical. lbug stays 0.21.2, `PROTOCOL_VERSION` stays 1, and there is no storage migration.

### Upgrading

- **Nothing to do.** 0.24.0 opens a 0.23.x database as it is, with no storage migration, and a 0.23.x WAL replays unchanged. Every response change is additive.
- **`knowledge_process_document` now extracts up to 4 units at once by default.** The graph is the same as before, and a large document needs fewer deadline-bounded calls. Set `extraction_concurrency: 1` on the call, or `LCG_EXTRACTION_CONCURRENCY=1`, for the old timing. Lower it too if your extraction endpoint allows fewer than 4 requests at a time.
- **Ingesting many documents in parallel:** send them in order in one `knowledge_process_batch` (feature `ordered_ingest`), which gives the serial graph. Requests on N separate connections no longer create exact-name duplicates, but which surface form becomes the canonical entity then follows completion order. See the host contract in [`docs/integrator-guide.md`](docs/integrator-guide.md#ingesting-faster-parallel-extraction-in-order-commit).

### Added

- **Parallel extraction with in-order commit (#1006, [ADR-1006](docs/adr/1006-ordered-extraction-pipeline.md)).** Extraction (the LLM call) now runs for up to N units at once while resolution and commit stay one at a time, in order, so the graph is exactly the one a serial ingest builds.
  - `knowledge_process_document` takes an optional `extraction_concurrency` (default `LCG_EXTRACTION_CONCURRENCY`, else 4; clamped to 1–32). Units commit in document order; `units_done` and `extracting` frames count committed units only; at a deadline, extractions that finished but were not committed are discarded and redone on retry. Large documents need fewer deadline-bounded calls. At `extraction_concurrency: 1` behaviour, call order and the graph are unchanged.
  - New method `knowledge_process_batch` (write scope, streams, feature `ordered_ingest`): an ordered list of `document` and `chunk` items, each with the existing method's params, extracted up to `extraction_concurrency` at once and committed in list order. Per-item results (`ok`, `error`, `blocked`, `not_run`); a failed item blocks only later items it conflicts with: the same `chunk_id`, or a document item and any item of its `doc_id` (two chunk items that only share a `doc_id` do not conflict). Params, result and progress schemas are published under `contract/`.
  - `knowledge_status` reports `cassette_misses` (per call type) while replaying a cassette.
  - `lcg_core::graph_fingerprint`: a reusable snapshot and hash of a graph's entities, edges and episodes, without uuids or timestamps.
  - `lcg-eval retrieval --ordered-ingest [--ordered-batch-size N]` ingests through the batch method, may replay a cassette at N > 1 (the pool path stays at 1), fails on any cassette miss and writes `graph_fingerprint.json`.
  - Raw-socket clients (the Liminis app's `graphiti_service.py`, `--connect` attached clients): additive only; no existing method changes. The new `knowledge_process_document` param is optional and its default changes timing, not results.

### Changed

- **Concurrent ingests no longer create exact-name duplicate entities (#1005).** Two requests in flight that mention the same new entity both used to insert it; Phase C now re-checks new entities under the write lock and binds each to the one live committed entity that holds its name or alias.
  - The re-check uses Phase B's exact-match rules (same group and kind, case-insensitive name, then aliases) in one batched indexed lookup. Everything in the episode that pointed at the would-be entity (MENTIONS, edge endpoints, provenance) points at the match, and the WAL records only the existing statements, so a rebuild reproduces the graph. No LLM or embedder call runs under the lock: a rebind whose summaries both carry text links the episode and leaves the stored summary as it is.
  - Several live holders are ambiguous: the entity is inserted as before and counted. Near-duplicates that only embedding candidates or the LLM judge would catch can still be created by concurrent ingests, and duplicates already in a graph are not repaired ([ADR-1005](docs/adr/1005-commit-time-exact-name-re-resolution.md), amending ADR-0029).
  - Raw-socket clients: additive only. One request at a time is unchanged apart from two counters reading `0`. No storage migration. Minor release.
- **An edge on an endpoint name held twice under one kind now goes to the earliest-ingested holder (#1005).** An off-list endpoint that the stored graph holds more than once with the same group, kind and case-insensitive name (a race duplicate, or one from before the commit-time re-check) was already stored on one holder, chosen by the extractor's `created_at`, then `uuid`. It is now chosen by commit order (`ingested_at`, then `uuid`) and counted in the new `edges_endpoint_duplicate_tie`. No edge is newly stored or dropped, so `edges_dropped_unresolvable` does not change. A name held under more than one kind is still ambiguous and dropped.
  - Raw-socket clients: additive only (`edges_endpoint_duplicate_tie` on `knowledge_process_chunk`, summed on `knowledge_process_document`). Graphs with no same-kind duplicates are unchanged; with duplicates, an edge may now attach to a different holder than before.

### Response schemas

- `dedup_paths` on `contract/knowledge_process_chunk.schema.json` and `contract/knowledge_process_document.schema.json` gains `commit_rebind` and `commit_rebind_ambiguous`, and both schemas gain the top-level `edges_endpoint_duplicate_tie` (#1005); `knowledge_process_document` sums them across its chunks.

## [0.23.0] - 2026-12-02

**A minor release: document ingest resumes after a deadline (#996).** A `knowledge_process_document` call that runs out of `deadline_ms` used to leave its work behind as pending rows that no retry ever used, so a document too big for one deadline never committed. A retry now adopts those units and only extracts the rest, and the commit cleans up what it didn't adopt. It is a minor release because of a storage migration (one nullable column). `PROTOCOL_VERSION` stays 1, lbug stays 0.21.2, and no MCP tool is added or removed. Full release notes: [`docs/releases/0.23.0.md`](docs/releases/0.23.0.md).

### Upgrading

- **A storage migration runs on first start.** It adds a nullable `Episodic.extraction_fingerprint` column, with no backfill and nothing to do. A 0.22.x database opens as it is, and a 0.22.x WAL replays unchanged.
- **Pending rows left by 0.22.x are cleaned up, not reused.** They have no fingerprint, so the next commit of that document extracts its units again and deletes the old pending rows.
- **Clients can now retry a `partial: true` deadline.** Check for the `document_resume_partial` feature string, then keep retrying while `units_done` in the `-32006` data grows, and stop when it doesn't.

### Added

- **`knowledge_process_document` resumes after a deadline (#996).** A retry adopts the units an abandoned attempt already extracted, and reclaims the rest at commit.
  - A unit is adopted, with no extractor call, only when its text, rendered context, the ontology in force, the extraction model, the embedding identity, the `attributes`, a client-supplied `reference_time` and the service release all match; otherwise it is extracted again. A pending row written by an earlier release is never adopted.
  - The commit step hard-deletes the pending rows of earlier attempts it did not adopt, with the edges and entities only they supported, so `knowledge_status` counts match a clean single-attempt ingest. Reclaim and adoption are WAL-replayable ([ADR-0998](docs/adr/0998-resume-partial-document-ingest.md)).
  - The success result gains `units_adopted` and `units_reclaimed` (`0` on `unchanged`). The `-32006` `error.data` of a document ingest gains `units_done` and `units_remaining`, so a client can retry while `units_done` grows and stop when it does not. The `chunked` progress frame's `units_to_extract` now excludes adopted units and gains `units_adopted`.
  - Raw-socket clients: additive only. New feature string `document_resume_partial` in `knowledge_capabilities`. New nullable `Episodic.extraction_fingerprint` column, added on open with no backfill (the ADR-0959 pattern); a rebuild from an older WAL leaves it NULL.

### Fixed

- **Deadline error wording for `knowledge_process_document` (#996, #997).** The `-32006` error and the `deadline_ms` descriptions no longer say the units written before the deadline were committed. They are left pending, never believed, and in 0.23.0 a retry of the same document adopts them (see Added).

### Response schemas

- `contract/knowledge_process_document.schema.json` gains `units_adopted` and `units_reclaimed`; `contract/progress/knowledge_process_document.progress.schema.json`'s `chunked` frame gains `units_adopted` (#998).

## [0.22.1] - 2026-12-01

**A patch release for Claude 5-family models.** It stops consolidation, the dedup judge and classification from running out of output tokens on models that think by default, such as Haiku 5.5 (#991). No storage migration, `PROTOCOL_VERSION` stays 1, lbug stays 0.21.2, and no MCP tool or feature string is added. Full release notes: [`docs/releases/0.22.1.md`](docs/releases/0.22.1.md).

### Upgrading

- **Drop-in from 0.22.0.** Nothing to migrate or configure. Requests to models outside the Claude 5 family are byte-identical to 0.22.0. If a gateway in front of the Anthropic API rejects `output_config`, set `LCG_SHORT_CALL_EFFORT=default`: the larger cap is kept and no `output_config` is sent.

### Fixed

- **Short-answer calls no longer run out of output tokens on Claude 5-family models (#991, [ADR-0991](docs/adr/0991-short-call-effort-and-cap-for-thinking-models.md)).** These models think by default and thinking counts toward `max_tokens`, so the old 512/1024-token first-attempt caps were often spent before any answer text was written. On those models only, the first request now uses a cap of at least 2048 and sends `output_config: {"effort": "low"}` (thinking is left unset). `LCG_SHORT_CALL_EFFORT` (`low` default, `medium`, `high`, `default`) tunes it. Requests to every other model are byte-identical. Consolidation `token_usage` events now carry role `consolidate`, and a new `short_call_cap_hit` telemetry event counts first-attempt cap hits per call. No storage migration, no feature string.

## [0.22.0] - 2026-12-01

**A minor release focused on graph quality under an ontology**, built from community reports against real workspaces (#948, #949, #951, #952, #953, #955, #971, #974). It is a minor release because of a storage migration (#959). lbug stays 0.21.2, `PROTOCOL_VERSION` stays 1, and no MCP tool is added or removed. Full release notes: [`docs/releases/0.22.0.md`](docs/releases/0.22.0.md).

### Upgrading

- **Minor release: this adds a storage migration (#959, [ADR-0959](docs/adr/0959-entity-aliases.md)).** The first start adds a nullable `Entity.aliases` column with the existing probe-then-`ALTER` step. There is no backfill and no operator action: a 0.21.x database opens as it is, every entity reads `aliases: []`, and a WAL written by 0.21.x replays unchanged. lbug stays 0.21.2 and `PROTOCOL_VERSION` stays 1. A graph that never gets an alias writes the same WAL statements as before.
- **Rolling back after aliases exist is unsupported.** A WAL or a `knowledge_dump_wal` that records an alias names the new column, so an older binary cannot rebuild from it: the statement fails to prepare and batched replay drops every row that shares it. Rebuilding from a WAL that predates the aliases is safe. Raw-socket clients are not affected: nothing is removed or retyped.

- **`symmetric: true` relations no longer accept literal self-loops by default (#950).** A symmetric relation such as `COLLABORATES_WITH` now defaults to the new `literal_object: false`, so a self-loop the model puts on it is re-pointed at the entity its fact names, stored on the ontology's `literal_target` relation, or kept and flagged `suspected_misattachment`. Set `literal_object: true` on the relation to keep the old behaviour. Ontology content hashes are unchanged, there is no storage migration, and existing graphs are not repaired (re-extract to pick up the change).

### Added

- **Literal-object self-loops that name another entity are re-pointed or flagged (#950, [ADR-0950](docs/adr/0950-literal-object-repoint-and-flag.md)).** Under an ontology, when an edge would be stored as a `literal_object` self-loop, ingest matches its fact against the other entities of the same chunk. Exactly one match re-points the edge at that entity (stored as an ordinary edge with `attributes.repointed_from_literal = true`, after the usual direction/signature check); several matches keep the self-loop with `suspected_misattachment = true`; no match behaves as before. The ontology-mode extraction prompt now limits the same-entity form to literal values (number, amount, date, duration, status, role or title) and tells the model not to extract value-free descriptions. The free-form prompt is unchanged.
- **`literal_object` and `literal_target` relation fields (#950).** `literal_object` (default `true`, `false` for `symmetric: true`) says whether a relation may hold a literal self-loop; `literal_target: true` (at most one extractable relation, otherwise the ontology fails to load naming both) names the relation that receives genuine value facts from relations that refuse them, keeping the model's choice in `attributes.original_relation_type`. lcg adds no built-in relation; declare `HAS_ATTRIBUTE` with `literal_target: true` in your own ontology.
- **Feature string `literal_object_repoint` (#950).** Advertised by `knowledge_status` / `capabilities`.

- **Group statements no longer become pairwise person cliques under an ontology (#957, [ADR-0957](docs/adr/0957-group-statement-collapse.md)).** A sentence such as "A, B, C and D discussed X" was extracted as every pairwise person-to-person edge with one fact text (6 edges for four people, 45 for ten; 26 of 51 edges on one sample meeting note). The ontology-mode edge prompt now asks for one edge per participant to the topic (or the meeting) and no pairwise edges unless the text states a relationship between two specific people. Because models still emit some, ingest also detects each *group clique* (at least three edges sharing one relation and normalised fact text whose endpoints cover every pair of three or more participants): when every participant also has an edge from the same episode to an entity outside the group, the clique's edges are not stored; otherwise they are stored with `attributes.group_statement = true`. Other edges, including two-person pairs with the same fact and explicit pairwise statements, are unaffected. The free-form prompt is unchanged. No storage migration, and existing graphs are not repaired.
- **Feature string `group_statement_collapse` (#957).** Advertised by `knowledge_status` / `capabilities`.

- **Short-name resolution within an episode (#958, [ADR-0958](docs/adr/0958-short-name-resolution.md)).** An ontology entity type can set `short_name_resolution: true` (default `false`, not inherited through `parent`). When an episode names someone in full and again by first name, the first-name entity is merged into the one same-type entity whose name it is a whole-token prefix of (`Dana` into `Dana Whitfield` or `Dana W.`; `Da` and `Dana Walsh` never match `Dana W.`). Edges and summary facts attached to the short name move to the full-name entity, which then resolves against the graph by the usual steps. Two or more candidates (`Dana Whitfield` and `Dana Brandt`) merge nothing. Only entities of the same episode are compared; cross-episode mentions are out of scope. Opt-in, ontology hashes are unchanged for ontologies that don't set the field, no storage migration, existing graphs are not repaired.
- **Feature string `short_name_resolution` (#958).** Advertised by `knowledge_status` / `capabilities`.

- **Entity aliases (#959, [ADR-0959](docs/adr/0959-entity-aliases.md); part B of #952).** An entity now carries `aliases`, the alternative names it answers to. Two things record them: `knowledge_merge_entities` and `same_as` corrections record the merged-away name and any aliases it held on the survivor, and `knowledge_assert_entity` accepts an optional `aliases` array (added to the existing set, never replacing it). A short-name merge (#958) records no alias: aliases match group-wide and persist, and a first name is too weak an identifier for that (#972). The exact-match step of entity resolution also matches aliases, case-insensitively, within the same group and entity kind. Exactly one holder: the name resolves to it. Several holders: nothing merges and the case is counted as `alias_ambiguous`. A primary-name match keeps precedence.
- **A merged-away name resolves to its survivor.** Extracting the name of an entity that was merged into another now resolves to the live survivor instead of landing on the merged tombstone and re-creating the duplicate. This also applies to merges made before this release, and follows chains (B into A, A into C).
- **Feature string `entity_aliases` (#959).** Advertised by `knowledge_capabilities`.

- **`episode_source_descriptions` on edges, and `episodes` on two edge reads (#960).** `knowledge_list_relationships` and `knowledge_get_entity_neighbors` now return, on every edge that has a producing episode, `episodes` (the episodes that produced the edge, #705) and `episode_source_descriptions`, index-aligned with it. An episode that no longer exists, or has no description, gives `""`. Both keys are omitted for a direct assertion or a legacy row with no producing episode. Only the producing episodes are looked up. Additive: `episode_uuids` and `source_descriptions` keep their values and meaning (episodes mentioning either endpoint, not provenance).
- **Feature string `edge_provenance_descriptions` (#960).** Advertised by `knowledge_capabilities`.

- **Cost estimate for `claude-haiku-5-5` (#961).** `estimated_cost_usd` is now a number for Haiku 5.5 (rates for prompts up to 100K tokens; cache read and write tokens priced at their own rates).
- **Opt-in `LCG_EXTRACTION_STABLE_EDGE_TOOL=on` (default `off`) (#961).** Makes the Anthropic edge-extraction tool byte-identical across calls (plain-string `source_name`/`target_name`, entity names in the user message, endpoint salvage unchanged) and marks edge calls with `cache_control`, so consecutive edge calls can hit the prompt cache. Off by default; the gate for flipping it is in ADR-0961 (see #977).

- **Document-scoped short-name resolution (#973, implements #971, [ADR-0973](docs/adr/0973-document-scoped-short-name-resolution.md)).** For an ontology type with `short_name_resolution: true`, a first-name mention in an episode with a `doc_id` now resolves to the one same-type entity, mentioned by a live episode of the same document, whose name it is a strict whole-token prefix of (`Dana` in section 3 resolves to `Dana Whitfield` named in section 1). It runs in Phase B before the exact-name and alias steps and skips the veto, embedding and LLM steps. Two or more qualifying full names (`Dana Whitfield` and `Dana Brandt`) merge nothing and count in `short_name_ambiguous`. Forward references only; no alias is recorded; superseded episodes, other documents and the sections a revision is replacing are never candidates. Accepted risk: two different people sharing a first name in one document, with only one spelled out in full, merge. Opt-in through the existing flag, no storage migration, existing graphs are not repaired (re-ingest fixes them).
- **Feature string `short_name_resolution_document` (#973).** Advertised by `knowledge_status` / `capabilities`.

- **`knowledge_process_document` reports the per-extraction counters, summed (#976).** The result now carries every integer counter `knowledge_process_chunk` reports (`edges_dropped_unresolvable`, `edges_dropped_self_loop`, `edges_reclassified_unclassified`, `edges_swapped`, `edges_signature_mismatch`, `edges_literal_object`, `edges_literal_repointed`, `edges_literal_misattached`, `edges_group_collapsed`, `edges_group_flagged`, `edges_suspected_misattachment`, `entities_reclassified_unclassified`, `entities_dropped_malformed`, `entities_dropped_source_id`, `edges_dropped_malformed`) and a `dedup_paths` object with the same keys, each summed over the units the call extracted, so a document-mode host can see the 0.22.0 literal re-point, group collapse and short-name/alias fixes working. Unchanged chunks are not extracted and contribute nothing; a `status: unchanged` resubmission reports every counter as `0`. The sum is defined once on the counter types, so a counter added to `dedup_paths` later is summed with no change to document ingest (the published schema and docs still need the new key; a test enforces it). No storage migration and no feature string (the fields are self-describing).

### Fixed

- **Recreate no longer leaves ontology drift behind on the empty graph (#970, community report #948).** `knowledge_clear_all` with `preserve_wal: false` now rewrites the workspace drift record (`.lcg/ontology-hash.json`) and every existing per-group record (`.lcg/ontology-hash/<group>.json`) to the current ontology, and resets the in-memory drift flag, so `knowledge_status` reports `ontology.drifted: false` and no group drift straight away, after a restart, and after `knowledge_assert_entity` / `knowledge_assert_relationship`. With `preserve_wal: true` nothing changes: the replayed data was built under the old ontology, so drift is still reported. No storage migration and no new feature string. Known limit: a group that had no drift record before Recreate gets none, so a group that only ever receives assert-style writes may still report drift after a later restart.

- **Haiku 5.5: consolidation summaries, entity classification, the LLM dedup judge and relation classification no longer fail with "response missing content text" (#975, community report #974).** `claude-haiku-5-5` runs adaptive thinking when a request doesn't set `thinking`, so a reply can start with `thinking` blocks (or spend the whole `max_tokens` on them). These four calls now take the first `text` block by type instead of the first block by position, so every consolidation no longer falls back to the bounded merge on Haiku 5.5.
  - When thinking used up the cap and the reply has no text block (`stop_reason: "max_tokens"`), consolidation and the dedup judge retry once with 4x `max_tokens` (capped at `LCG_EXTRACTION_MAX_TOKENS_CEILING`); the two classify calls keep their existing one-shot doubling retry.
  - A reply with no text block now reports `stop_reason=… blocks=[…]` (for example `stop_reason=max_tokens blocks=[thinking]`) in the error and in the existing fallback log lines. Block contents are never logged. A classify call whose reply has no text block at all now surfaces this error instead of `ClassifyTruncated`; a truncated answer that does contain text is unchanged.
  - First-attempt requests are byte-identical to before (no `thinking` or `effort` added), so Haiku 4.5, Opus 5.5 and Sonnet 5.5 behave as before and recorded cassettes replay without re-recording. No storage migration and no feature string.

### Changed

- **Prompt caching now applies to every Anthropic model, not just Sonnet (#961, [ADR-0961](docs/adr/0961-prompt-caching-all-models-stable-edge-tool.md)).** The stable system prompt of entity-extraction, edge-extraction, dedup-judge, summary and classify calls carries `cache_control` for any model, so Haiku runs now report cache reads on repeated entity-extraction prefixes. Edge-extraction calls are the exception while the edge tool carries its per-batch `enum` (the changing tool would invalidate the prefix every call, so a marker would only add the cache-write premium), so they carry no `cache_control` by default. `LCG_ANTHROPIC_PROMPT_CACHING=off` still sends no `cache_control`. The obsolete `anthropic-beta: prompt-caching-2024-07-31` header is no longer sent in either mode. No storage or protocol change.

### Response schemas

- **`knowledge_process_chunk` reports `edges_literal_repointed` and `edges_literal_misattached` (#950).** Two additive integer fields beside `edges_literal_object` (always present). Not BREAKING for raw-socket clients: nothing is removed or retyped, and `edges_literal_object` keeps its meaning (every edge stored with `literal_object`, including flagged ones).
- **`knowledge_get_ontology` relation entries carry `literal_object` and `literal_target` (#950).** Two additive booleans per relation (effective `literal_object`). Not BREAKING; the Liminis app composer can read them.

- **`knowledge_process_chunk` reports `edges_group_collapsed` and `edges_group_flagged` (#957).** Two additive integer fields beside `edges_literal_object` (always present, `0` with no ontology). Not BREAKING for raw-socket clients such as the Liminis app composer (`graphiti_service.py`): nothing is removed or retyped, and a collapsed edge is simply absent from `edges_extracted`.

- **`knowledge_process_chunk` `dedup_paths` gains `short_name` and `short_name_ambiguous` (#958).** Two additive integer fields (always present, `0` without the flag). Not BREAKING for raw-socket clients: nothing is removed or retyped.
- **`knowledge_get_ontology` entity types carry `short_name_resolution` (#958).** One additive boolean per entity type. Not BREAKING; the Liminis app composer can read it.

- **Entity reads gain `aliases` (#959).** An additive array of strings (`[]` when none) on every entity result: `knowledge_get_nodes_by_group`, `knowledge_resolve_entity`, `knowledge_find_entities`, `knowledge_list_entities` (also selectable in `fields`) and `knowledge_get_entity_neighbors`. Not BREAKING: nothing is removed or retyped.
- **`knowledge_process_chunk` `dedup_paths` gains `alias` and `alias_ambiguous` (#959).** Two additive integer fields, always present, `0` for a graph with no aliases. Not BREAKING for raw-socket clients.
- **`knowledge_assert_entity` accepts `aliases` (#959).** An optional array of strings, declared in the params schema and the MCP tool.

- **Edges in `knowledge_list_relationships` and `knowledge_get_entity_neighbors` carry `episodes` and `episode_source_descriptions` (#960).** Two optional array fields on the shared edge schema (`GraphEdge`), regenerated into `contract/`. Not BREAKING for raw-socket clients such as the Liminis app (`graphiti_service.py`): nothing is removed or retyped, and a client that ignores unknown keys is unaffected.

- **`knowledge_process_chunk` and `knowledge_process_document` `dedup_paths` gain `short_name_document` (#973).** One additive integer field (always present, `0` without the flag or a `doc_id`). Not BREAKING for raw-socket clients: nothing is removed or retyped.

- **`knowledge_process_document` result gains the extraction counters and `dedup_paths` (#976).** Sixteen additive, always-present fields with the same names and shapes as on `knowledge_process_chunk` (top-level integers; `dedup_paths` an object of integers). Not BREAKING for raw-socket clients: nothing is removed or retyped, and clients that ignore unknown keys are unaffected.

### Documentation

- `docs/ontology.md` documents the narrowed literal rule, both fields and the `HAS_ATTRIBUTE` pattern; `docs/ipc-mcp-reference.md` lists the new counters and feature string; `docs/graph-integrity-evaluation.md` documents the new `value_facts.self_loop_naming_entity` metric.

- `docs/ontology.md` documents the group-statement rule and the collapse and flag behaviour; `docs/ipc-mcp-reference.md` lists the counters and feature string; `docs/graph-integrity-evaluation.md` documents `value_facts.clique_edges` and the `meetings-v1` fixture.

- `docs/ontology.md` documents the field and its matching and ambiguity rules; `docs/ipc-mcp-reference.md` lists the counters, the ontology field and the feature string.

- `docs/ipc-mcp-reference.md` documents entity aliases (recording, resolution, upgrade and downgrade), the `aliases` input and read field, the counters and the feature string; `docs/ontology.md`, `docs/integrator-guide.md` and `docs/operations.md` cover the host workflow and the migration.

- `docs/ipc-mcp-reference.md` opens a new "Edge fields: provenance vs endpoint mentions" section with a table mapping `episodes` / `episode_source_descriptions` to provenance and `episode_uuids` / `source_descriptions` to endpoint mentions. The `episodes` and `episode_uuids` schema descriptions and the two MCP tool descriptions say the same.

- `docs/ontology.md` covers the document scope, forward references only and the same-first-name risk; `docs/ipc-mcp-reference.md` lists the counter and the feature string.

- `docs/ipc-mcp-reference.md` and the `knowledge_process_document` MCP tool description list the new fields.

- **`LCG_EXTRACTION_STABLE_EDGE_TOOL` stays off by default, and its flip gate is extended (#977, [ADR-0961](docs/adr/0961-prompt-caching-all-models-stable-edge-tool.md#flip-gate)).** The v0.22.0-rc.1 live A/B (#955) passed the endpoint-resolution gate, but `on` inserted about 23% fewer edges (276 against 357 on average), had about 2.5× more `edges_signature_mismatch` (19 against 7.5) and varied more between runs (302 and 249 against 356 and 357). A flip now also needs, averaged over at least two runs per setting on the same corpus: inserted edges down by no more than 5% relative, `edges_signature_mismatch` up by no more than 10% relative, and inserted-edge counts between runs of one setting within 10% of each other, in addition to the existing endpoint-resolution conditions. The option and its behavior are unchanged.

### Internal

- **Integration tests of `lcg-core` and `lcg-service` are consolidated into one test binary per crate (#945).** `crates/<crate>/tests/it/` replaces ~137 per-file test binaries, cutting the CI `cargo test --release --no-run` link step and the `release-build` artifact size. Env-mutating, once-per-process and tooling-named tests stay standalone. Run one former file with `cargo test --release -p lcg-core --test it -- <module>::`. No change to the wire protocol, `contract/` or any test's assertions.

- `lcg-eval graph-integrity` gains `value_facts.self_loop_naming_entity` (self-loops whose fact names another graph entity). Reports from before this change read it as `0/0`.

- `lcg-eval graph-integrity` gains `value_facts.clique_edges` (edges in a pairwise group clique). Reports from before this change read it as `0/0`.

- **The Release workflow retries the cargo-dist install (#980).** GitHub's transient HTTP 618 on the installer download failed six Release runs and needed three reruns of a release-candidate tag run. `plan` and the Linux and macOS builds now install `dist` with `scripts/install-dist.sh` (five attempts with backoff, success only when `dist --version` reports the version pinned in `Cargo.toml`); Windows retries cargo-dist's PowerShell installer the same way. A failed install now fails the `Install dist` step instead of a later `dist: command not found`. No change to the released artifacts.

### Known issues

- **Windows (#719):** unchanged. lbug's CHECKPOINT can silently corrupt some STRING and INT8/UINT8
  data. The upstream fix shipped in lbug 0.23.0. lcg's upgrade to it (#930) is waiting on an lbug
  release that builds on Windows: lbug 0.23.1 doesn't include the fix. `knowledge_rebuild_from_wal`
  restores a graph.
- **#778** stays open, as in 0.21.1.
- **The stable edge tool stays off by default (#961, #977).** `LCG_EXTRACTION_STABLE_EDGE_TOOL=on` makes
  edge extraction calls cacheable. The rc.1 live A/B (#955) found fewer edges and more signature
  mismatches with it on, so it stays opt-in; ADR-0961 records the gate for reconsidering it.

## [0.21.1] - 2026-11-30

### Upgrading

- **Nothing to do.** No storage or lbug change: lbug stays 0.21.2 and `PROTOCOL_VERSION` stays 1.
  Every change is additive or a fix. Full notes: [`docs/releases/0.21.1.md`](docs/releases/0.21.1.md).
- **Partial reprocess runs (#936).** `knowledge_reprocess_entity_types` and
  `knowledge_reprocess_relation_types` now return `success: true` when only some batches fail, with
  the counts in `failed_batches` / `failed_count`. Before, any cut-off batch aborted the whole run.
  A client that needs every batch applied should check `failed_count == 0`.
- **Unknown request keys are reported (#937)** in a new `warnings` array on the result; the call
  otherwise behaves as before. `"_strict": true` rejects them instead.
- **Release assets (#937).** Each release now also carries params and progress schemas, listed in a
  new `contract-manifest-v2.json`. `contract-manifest.json` keeps its shape (result schemas only).

### Added

- **Unknown params are reported instead of silently dropped (#937).** A request key a method does not read
  (for example `offset` where lcg reads `cursor`, `group_ids` on `knowledge_reprocess_entity_types`, or
  `corrections_file`) is named in the result's `warnings` array and the call otherwise proceeds exactly as
  before; a request with only known keys gets a byte-identical response. Send `"_strict": true` to have such a
  request rejected with JSON-RPC `-32602` (`data.reason: "unknown_params"`) before any side effect. Affected
  clients: any raw-socket client or MCP client that sends extra keys will now see `warnings` entries (an
  additive field). `_strict` is advertised on every MCP tool.

- **Feature strings (#937).** `knowledge_capabilities` advertises `unknown_params_warnings` (unknown params
  reported in `warnings`), `strict_params` (`"_strict": true` rejects them with `-32602`) and
  `unknown_method_degraded` (an unknown method answers `Method not found` in degraded mode too).

### Fixed

- **`knowledge_reprocess_entity_types` / `knowledge_reprocess_relation_types` no longer lose the whole run when one classification batch is cut off (#936).** A batch truncated by the output-token limit used to abort the call and discard every batch already classified. The classify token limit now scales with batch size (a full 50-item entity batch asks for more than the old fixed 512), a cut-off response is retried once with a larger limit (never above `LCG_EXTRACTION_MAX_TOKENS_CEILING`), and a batch that still fails is left unchanged while the run continues. Successful batches are applied (or reported in the dry-run plan) regardless of later failures. A cut-off classify batch no longer trips the permanent primary-to-fallback model switch.

- **An unknown method is `Method not found` even in degraded mode (#937).** The existence check now runs
  before the degraded-mode guard, so a method lcg does not have no longer answers `DbUnavailable` (`-32001`)
  while the database is down. The code of the unknown-method error is unchanged (`-32000`); existing methods
  keep their degraded behaviour. Affected clients: raw-socket clients that treated `-32001` for any method as
  "retry later" will now get a hard `Method not found` for a method that does not exist.

### Changed

- **Classification token-usage records carry role `classify` instead of `extraction` (#936),** so reprocess cost can be separated from ingest cost.

### Response schemas

- **`failed_batches` and `failed_count` added to both reprocess responses (#936).** Additive integers, present (and `0`) on every success-shaped dry-run and apply response, including the empty-scope ones; clients that ignore unknown keys (the Liminis app) are unaffected. `success: false` is now returned only when every batch fails; a partially failed run returns `success: true` with non-zero counts. Items in failed batches are excluded from `reclassified_count`, `would_reclassify_count` and `unchanged_count`. Raw-socket clients can detect this behaviour through the new `reprocess_partial_failure` feature string in `knowledge_capabilities`; since `success: true` can now mean a partial run, clients that need a complete run should check `failed_count == 0`. Not BREAKING.

- **Params, result and progress-frame schemas for every method (#937).** `contract/` and each release now
  carry a JSON Schema (draft-07) for the `params` and the `result` of **every** method in the dispatch
  table (before: results for seven), and for the `{"type":"progress",...}` frames of the nine methods that
  stream (`knowledge_process_chunk`, `knowledge_process_document`, `knowledge_rebuild_from_wal`,
  `knowledge_reprocess_entity_types`, `knowledge_canonicalize_relations`,
  `knowledge_backfill_relation_types`, `knowledge_reembed_missing`,
  `knowledge_backfill_summary_embeddings`, `knowledge_reprocess_relation_types`). A test fails when a
  dispatched method lacks one. Files: `<method>.schema.json` (results, unchanged names),
  `<method>.params.schema.json`, `<method>.progress.schema.json`.
  - **Release manifests.** `contract-manifest.json` is unchanged: result schemas only, one entry per
    method, no `kind`. A new `contract-manifest-v2.json` lists the result, params and progress schemas, each
    entry tagged with its `kind` (`method` repeats across kinds there).
  - **`warnings` on every result.** Every result schema now declares an optional `warnings` array of strings
    (additive).
  - **Formats are documented.** `source_description` is `<source_file>:<chunk_id>` for chunk writes
    (free-form for `knowledge_add_episode`); each timestamp field states whether it is zone-less
    (`YYYY-MM-DD HH:MM:SS`, UTC) or RFC 3339 with an offset, with a pattern where real values were verified.
    Nothing on the wire changed. Affected clients: any raw-socket or MCP client that reads these schemas
    (Liminis Notes).

### Known issues

- **Windows (#719):** unchanged. lbug's CHECKPOINT can silently corrupt some STRING and INT8/UINT8
  data. The upstream fix shipped in lbug 0.23.0; lcg's upgrade to it (#930) is waiting on an lbug
  release that builds on Windows. `knowledge_rebuild_from_wal` restores a graph.
- **#778** stays open, as in 0.21.0.

## [0.21.0] - 2026-11-25

### Upgrading

- **A minor release for one breaking change: size limits on requests (#293).** A request line over
  16 MiB (`LCG_REQUEST_MAX_BYTES`) and a `knowledge_process_chunk` `chunk_text` over 512 KiB
  (`LCG_CHUNK_TEXT_MAX_BYTES`) are now refused. Send long texts to `knowledge_process_document`
  (capped by `LCG_DOCUMENT_MAX_BYTES`, 2 MiB by default). If you raised `LCG_DOCUMENT_MAX_BYTES`
  above about 2.7 MiB, also raise `LCG_REQUEST_MAX_BYTES` to at least
  `6 x LCG_DOCUMENT_MAX_BYTES + 64 KiB`, or startup fails and names both settings. An empty or
  invalid value of either new setting also fails startup.
- **Two new error codes.** `-32005` (`request_too_large`, #293) and `-32006` (`deadline_exceeded`,
  #914). The `deadline_ms` parameter and the in-flight join are additive.
- **No storage, schema or lbug change.** lbug stays 0.21.2, `PROTOCOL_VERSION` stays 1, and the MCP
  registry stays at 60 tools.

### Added

- **`request_size_limits` capability feature (#293).** Advertised by `knowledge_capabilities` so a
  client can detect the request-line limit and the `chunk_text` cap.
- **`deadline_ms` on `knowledge_process_chunk` and `knowledge_process_document` (#914, part 2 of #836).**
  An optional positive integer number of milliseconds, counted from when the service starts the
  request. A request that cannot reach commit in time is abandoned at its next cancellation point and
  returns a new error, JSON-RPC code `-32006` with `error.data = {"reason": "deadline_exceeded",
  "phase": …, "committed": false}`; nothing is written for a chunk (a document adds `"partial": true`:
  units already committed stay and nothing is retired). A deadline that passes once the commit has
  started does not interrupt it, and the success result carries `"deadline_exceeded": true`. Raw-socket
  clients: an unknown error code `-32006` is new, and the success key is additive; both are ignorable.
  Advertised as the `process_deadline` feature; both MCP tools list the parameter.
- **A duplicate in-flight `knowledge_process_chunk` joins the first instead of extracting again
  (#914).** An identical request (same text, attributes, origin, `source_file`, `doc_id` and
  `reference_time`) for a `(group_id, chunk_id)` that is already being ingested waits for it and
  returns the same result with `"joined": true`. If the first request is cancelled by a disconnect or
  its deadline, the joined ones are not: one of them restarts the ingest and the rest join it. A
  failure of the first request that is not a cancellation is shared, with its error code. Advertised as the `chunk_join_inflight` feature. Raw-socket clients that
  retried a timed-out chunk on a new connection and previously paid for a second extraction now get
  the first one's result.

### Changed

- **BREAKING: request lines over 16 MiB and `chunk_text` over 512 KiB are now refused (#293).**
  Affects raw-socket clients (the Electron app through `graphiti_service.py`, the attached
  `--connect` MCP client, and any other client that writes JSON-RPC lines to the socket or named
  pipe).
  - The socket read loop used to buffer a request line without bound. It now stops at
    `LCG_REQUEST_MAX_BYTES` (default 16 MiB, at most 2 GiB; a byte count or a `KiB`/`MiB`/`GiB`
    suffix) and answers with JSON-RPC error `-32005`, `id: null` and
    `error.data = {reason: "request_too_large", limit_bytes, setting}`. The line is refused before
    parsing, so no handler runs. The rest of the line is discarded without being kept and the same
    connection keeps serving; a line that runs past four times the limit closes the connection.
    The default carries a maximal 2 MiB `knowledge_process_document` after worst-case JSON escaping.
  - `knowledge_process_chunk` refuses a `chunk_text` over `LCG_CHUNK_TEXT_MAX_BYTES` (default
    512 KiB, at most 256 MiB, in UTF-8 bytes) with `chunk_text_too_large`, before any extraction or
    write. The `LCG_CHUNK_TEXT_ADVISORY_MAX_CHARS` warning is unchanged below the cap. Send long
    texts to `knowledge_process_document`.
  - Startup now refuses a configuration whose line limit cannot carry a maximal document:
    `LCG_REQUEST_MAX_BYTES` must be at least `6 x LCG_DOCUMENT_MAX_BYTES + 64 KiB`. Operators who
    raised `LCG_DOCUMENT_MAX_BYTES` above about 2.7 MiB must also raise `LCG_REQUEST_MAX_BYTES`;
    the error names both settings and the minimum. Invalid or empty values of the new settings are
    fatal, like `LCG_DOCUMENT_MAX_BYTES`.
- **Two identical resubmissions that arrive together no longer both extract (#914).** The earlier
  behaviour ([ADR-0858](docs/adr/0858-unchanged-chunk-resubmission-noop.md)) is superseded in part by
  [ADR-0914](docs/adr/0914-process-deadline-and-inflight-join.md). Not **BREAKING**: results gain only
  optional keys, and `protocol_version` stays 1.

### Response schemas

- **`knowledge_process_chunk` result gains optional `joined` and `deadline_exceeded` (#914).** Both
  are booleans that are present only when `true`; additional properties were already allowed.

### Documentation

- **Request limits (#293).** The IPC & MCP reference, integrator guide and configuration reference
  describe the limits, the `-32005` error and the post-refusal behaviour. ADR-0293 records the
  decisions.
- **Pipelining several requests on one connection was considered and declined (#914,
  [ADR-0914](docs/adr/0914-declined-pipelining-on-one-connection.md)).** The integrator guide and the
  IPC reference keep "open one connection per concurrent request" and now recommend `deadline_ms` and
  join for timeout-and-retry.

### Known issues

- **Windows (#719):** unchanged from 0.18.x. lbug's CHECKPOINT can silently corrupt some STRING and
  INT8/UINT8 data. The fix is merged upstream (LadybugDB/ladybug#1593) but isn't in an lbug release yet;
  it will arrive with the lbug upgrade (#718). `knowledge_rebuild_from_wal` restores a graph.
- **#778** stays open, as in 0.20.1: an identity removal made while both a group's stamp and its WAL
  ontology sidecar's `identity_types` are missing is not detected.

## [0.20.1] - 2026-11-25

### Upgrading

- **Nothing to do.** No schema, storage or lbug change, and the MCP registry stays at 60 tools. A
  group 0.20.0 refused this way is accepted on 0.20.1's first start: the refusal was never written
  to disk. Full notes: [`docs/releases/0.20.1.md`](docs/releases/0.20.1.md).

### Fixed

- **Ingest was refused after a restart in groups with asserted entity kinds (#919).** Since
  0.20.0, a group with entities created by `knowledge_assert_entity` with an explicit `kind` (for
  example `Conversation` or `File`) refused `knowledge_add_episode` with `-32003` after a restart
  when it had no identity stamp. That includes every group whose ontology has no `identity` type,
  and workspaces upgraded from 0.19.1 on their first ingest. The cause was 0.20.0's check of
  stored entity kinds (#778), which read an asserted kind as a removed identity flag. That check
  is withdrawn; the stamp restore from the WAL ontology sidecar stays.
- **`ontology.drifted` on a first ontology install is restored (#919).** When a group's first
  ingest came after an explicit-kind assert, 0.20.0 refused it, so no drift record was written and
  a later install reported `drifted: false`. 0.20.1 reports `drifted: true` ("ontology added: …")
  again, as 0.19.1 did.

### Known issues

- **#778 is open again.** An identity removal made while both the group's stamp and its WAL
  ontology sidecar's `identity_types` are missing is not detected, as in 0.19.1. A stamp that is
  present, or restorable from the sidecar, is still checked.

## [0.20.0] - 2026-11-24

### Upgrading

- **Source identity columns (#853), no storage-version change.** `Episodic` gains two nullable
  columns, `source_file` and `chunk_id`. Existing rows read them as NULL and are matched by the
  legacy rule; nothing is backfilled, so legacy episodes report neither field. A 0.19.1 binary
  still opens and operates on an upgraded database, but it cannot *rebuild* from a WAL this release
  wrote: the new `CREATE (:Episodic …)` statements fail to prepare on its schema and those episodes
  are dropped. The #752, #292 and #785 columns already carry the same limitation.
- **`knowledge_search_passages` result order changes by default** (#806): see *Changed*. Callers that
  rely on cosine `score` thresholds or on the old order should send `belief_aware: false` or set
  `LCG_PASSAGE_BELIEF_AWARE=off`.
- **Additive schema, no storage-version change.** `Episodic` gains six nullable columns
  (`revision_id`, `revision_committed_at`, `byte_start`, `byte_end`, `heading_path`, `chunk_hash`)
  and a `DocRevision` table appears. Existing rows read them as NULL; nothing is backfilled. Across
  the release the MCP registry grows from 52 to 60 tools and the IPC surface from 53 to 61 methods;
  the per-entry counts below are as of each change. lbug stays 0.21.2 and `PROTOCOL_VERSION` stays 1.
- **Moving a client to document mode re-extracts once.** The server's chunker will not match a
  client's own boundaries, so the first `knowledge_process_document` of a note re-extracts its
  sections. The change is additive (ADR-0705) and visible through
  `knowledge_get_correction_changes`; section names are stable from then on.
- **Source matching is exact (#829, #830, #853): BREAKING for raw-socket clients that relied on
  prefix or substring matching.** `knowledge_delete_by_source` and `knowledge_get_entities_by_source`
  match the stored `source_file` byte for byte, and entities-by-source counts live episodes only. See
  *Fixed*.
- **`knowledge_process_chunk` has a second result shape (#858): BREAKING for strict readers.** An
  identical resubmission returns `{"status": "unchanged", "episode_uuid": ...}` with none of the ingest
  counters. The published schema is now an `anyOf` of the two shapes; a reader that assumes the counters
  are always present must handle it. See *Added*.
- **A client that fully closes its connection mid-ingest now cancels the ingest (#861).** Before, a
  `process_chunk` or `process_document` request ran to completion after the client went away. A client
  that only half-closes its write side is unaffected. Keep the connection open until the answer arrives.
- **`LCG_DOCUMENT_MAX_BYTES` is now validated strictly at startup (#862).** An invalid value now
  **fails startup** with an error naming the variable and the value, where it used to log a warning and
  fall back to the default. Invalid means empty, non-numeric, `0`, negative, a decimal, `4MB`/`4m`
  (only a byte count or a `KiB`/`MiB` suffix is accepted) or above 256 MiB. **An empty
  `LCG_DOCUMENT_MAX_BYTES=` is fatal too**: unset the variable instead of exporting it empty. Check
  the environment your launcher or service manager passes before upgrading. Affects every deployment
  that sets the variable. The default
  rises from 512 KiB to 2 MiB, which refuses nothing that was accepted before.

### Added

- **`knowledge_capabilities` advertises eight capabilities from this release that shipped without
  a feature string (#885).** New `features` entries, all additive (`PROTOCOL_VERSION` stays 1, no runtime
  behaviour changes): `search_min_score_env` (#812, `LCG_SEARCH_MIN_SCORE` default floor),
  `ready_for_reads` (#809/#855, `health_check` field), `test_providers` (#851, built-in
  deterministic embedder/extractor mode; build support, not "active"), `exact_source_match` (#853,
  `knowledge_delete_by_source`), `episode_source_fields` (#853, stored `source_file` / `chunk_id`),
  `passage_legs` (#871, hybrid-only `legs`), `implicit_default_group_warning` (#856) and
  `zero_vector_record` (#808/#810, `knowledge_status`). `knowledge_reembed_missing` gets no string
  because it is already visible in `methods`. `docs/ipc-mcp-reference.md` now lists every feature
  string with the issue that introduced it (a test keeps it in sync with the registry), and the
  release runbook gains a feature-string coverage step.

- **`knowledge_retire_document`: retire a whole document without deleting it (#859, ADR-0859).**
  `{group_id, doc_id, effective_at?, origin?}` (write scope, gated by `--writable-groups`) supersedes
  every live episode of the document with the new reason `document_removed`. Nothing is deleted: the
  episodes stay listed by `knowledge_get_episodes`, belief-filtered reads stop returning facts only
  they support (a fact another live document asserts stays believed), and a rebuild from the WAL
  reproduces it. Idempotent: an already-retired (or document-superseded) document reports
  `superseded_count: 0` and writes nothing. An unknown `doc_id`, a missing `group_id` or an
  `effective_at` without a timezone is rejected with no side effects; a future `effective_at` keeps
  the facts believed and in force until then, while a past one behaves as "removed now". Adds the
  `retire_document` capabilities feature, `belief.supersession.cause: document_removed`, and one MCP
  tool (59 total, 19 write); the `empty_document` error now points at it.
- **Hard deletes report the entities they strand, and can prune them (#859, ADR-0859).**
  `knowledge_delete_by_source` and `knowledge_delete_chunk_episode` return `orphaned_entity_uuids`,
  `orphaned_entity_count`, `pruned_entity_count` and `pruned_edge_count`: the entities that lost a
  mention in the delete and are mentioned by no remaining episode (superseded episodes count as
  mentions). By default nothing extra is deleted. `prune_orphans: true` deletes those entities
  together with the edges left with no episodes, in the same call, group-scoped and reproduced by WAL
  replay. This is not a retention policy and does not replace `knowledge_delete_by_group`. An entity
  an asserted edge, or an edge a surviving episode cites, still touches is not an orphan. With
  `--writable-groups`, `prune_orphans: true` also requires the groups owning cross-group pointers into
  the targeted groups to be writable (the prune re-checks those pointers, only the ones that resolved
  to a pruned entity). A future-dated retire can be moved earlier by retiring again, does not block a
  correction of the document, and a no-op retire reports `existing_retirement_at`.

- **`knowledge_process_chunk` streams progress, and an abandoned ingest is cancelled before commit
  (#861, ADR-0861; part 1 of #836).** With `_progress_token`, `process_chunk` sends
  `{"type":"progress","phase":"embed"|"extract"|"commit"}` frames before its result (feature
  `chunk_progress`). When a client disconnects while a `process_chunk` or `process_document`
  request is in flight, the service cancels it at the next cancellation point before commit: no
  episode, no WAL record, locks released, and a retry on a new connection extracts once; a commit
  that has started finishes (feature `cancel_on_disconnect`). For `process_chunk` a cancel leaves
  no episode and no WAL record; a cancelled `process_document` keeps the unit episodes it had
  already committed (the revision itself retires nothing). The `commit` frame is sent once the
  write lock is held. **Additive**: no `protocol_version` bump and no new request or response
  fields. Behaviour changes for every client of these two methods, with or without a token, in one
  way only: a client that *fully* closes its connection mid-request now has the request cancelled
  before commit. A client that merely half-closes its write side after sending (`socat`,
  `nc -N`, `shutdown(SHUT_WR)`, `printf ... | nc -U`) is not affected: its request still runs and
  is answered. The attached MCP
  backend now requests progress frames for these methods (a streaming `process_chunk` or
  `process_document` caller also gets a `heartbeat` progress frame every 10 s while silent; a
  new `phase` value for existing `process_document` streaming clients), so ingests slower than its 30 s idle
  timeout are not dropped and cancelled. The IPC reference
  gains a "Connections, concurrency and timeouts" section: one request at a time per connection,
  use several connections for parallel ingest or reads alongside ingest, and timeout/retry
  guidance. `deadline_ms`, joining a duplicate in-flight resubmit and pipelining remain deferred.
- **`lcg-eval retrieval --ingest-concurrency N` (#900, ADR-0900).** Keeps up to N
  `knowledge_process_chunk` calls in flight during ingest, each on its own socket connection
  (default 1: behaviour, call order, metrics and digests unchanged; `report.json` `meta` gains the
  `ingest_concurrency` key). Per-chunk results are folded in
  manifest order, a failed chunk still names its note id and chunk index, and supersessions, the
  index build and the entity-link pass run after every chunk. `retrieval-score-probe` accepts it
  too. The value used is recorded in `report.md` and `report.json` `meta.ingest_concurrency`.
  **Cassette rule:** replay always runs at N = 1 (and says so); recording at N > 1 is allowed but
  warns and marks the cassette sidecar `order_dependent`, because its `consolidate_summary` /
  `judge_duplicates` keys depend on commit order (measured: 3 of 3 `consolidate_summary` misses on a
  four-chunk shared-entity corpus replayed sequentially). Live N > 1 graphs can differ from run to
  run (ADR-0029). A pool's per-call timeout scales with N (`900 s * ceil(N / 4)`); after a failed
  chunk the service is stopped with `knowledge_close` rather than killed mid-commit;
  `retrieval-score-probe` warns on an order-dependent cassette; a kept workspace's manifest records
  the concurrency when above 1.

- **`lcg-eval` verifies the ontology the service loaded, and reports that (#881, ADR-0881).**
  `knowledge_get_ontology` gains an additive `ontology_hash` (the semantic `content_hash` of the
  loaded ontology, `"none"` without one; independent of `include_asserted`). After startup,
  `lcg-eval retrieval --ontology` (and `graph-qa` on a workspace that has an ontology) queries it for
  the eval group and exits non-zero, before any ingest, when the service has no ontology, a different
  hash, or an older build that reports no hash — the error names both hashes. `report.md`,
  `report.json` (`meta.ontology_hash` is `"none"` for a free-form run, no longer `null`), the
  cassette `.meta.json` and the kept-workspace manifest now state the hash and mode the service
  reported rather than the staged file's.
- **`lcg-eval retrieval` input digests, `--compare`/`--strict`, and `--record-ranked` (#872, ADR-0872).**
  Two retrieval reports could be read against each other even when their inputs differed.
  - `report.json` gains an `inputs` block (schema 1) with full sha256 digests of the corpus,
    questions, variants file, cassette, embedder model (as the service reports it), extractor
    identity, service binary and effective `LCG_*` environment (credential-bearing names by name
    only); `none` when an input is unused, `unknown` when it cannot be identified. The Markdown
    report shows the first 16 hex and a `lexical (direct)` vs `paraphrase` nDCG@k summary.
  - `--compare <report.json>` prints per-config and per-category nDCG@k deltas. A different corpus,
    questions or `k`, or an earlier report with no `inputs` block, exits 2 with no deltas; a
    soft-input difference prints a banner (`--strict` refuses it). This run's report is written
    before the comparison is judged.
  - `--record-ranked` writes `ranked.jsonl` (passage-level `score`, `similarity`, `legs`) beside the
    report so dense and fused configs join on question id. Refused with `--private`.
  - A run without these flags is unchanged apart from the added `inputs` key.

- **`knowledge_status` per-group episode breakdown (#884, ADR-0884).** ADR-0828's reopening
  trigger "superseded : live episodes exceeds 2 : 1 in any group" could not be checked because
  `episode_count` is a total.
  - New opt-in `include_episode_breakdown: true` adds `episode_breakdown: {as_of_us, groups:
    [{group_id, live, superseded, pending, only_superseded_entities, only_superseded_edges}]}`.
    Liveness is `EpisodeSupersession::live_at` (pending revisions are counted separately); edges
    use the belief rule, entities need a superseded and no live `MENTIONS`. Opt-in because it scans
    every episode, `MENTIONS` edge and edge under the read lock. Without the flag the response is
    unchanged; when it cannot be computed it is `null` with `episode_breakdown_unavailable`.
  - `knowledge_capabilities` lists the new feature `status_episode_breakdown`. Read-only; no
    `PROTOCOL_VERSION` change.

- **`find_entities` `include_episodes`, and a `uuids` filter on `get_episodes` (#857, ADR-0857).**
  `knowledge_find_entities` returned `episode_uuids` and `source_descriptions` always empty while
  `get_entity_neighbors` and `get_entities_by_source` filled them, so the same field meant
  different things per method (#831).
  - New opt-in `include_episodes: true` fills each hit's `episode_uuids`, `source_descriptions`
    and a new `source_files` from the entity's live (not superseded) mentioning episodes, newest
    first, capped at 50 per entity, with `episodes_truncated: true` when the cap bites. It reuses
    the batched mention query behind `support`, so there is no extra query per hit; `support` is
    unchanged. Without the flag the response is byte-identical to before.
  - `knowledge_get_episodes` accepts `uuids: [...]` and returns exactly those episodes, still
    group-scoped; unknown uuids are absent, an empty array returns nothing.
  - `knowledge_capabilities` lists the new feature `entity_provenance`. The reference docs and MCP
    tool descriptions now say when the provenance fields are empty and when they are filled.

- **`knowledge_walk` `include_provenance`: producing episodes and source files on each edge
  (#860, implements #839).** An opt-in `include_provenance: true` makes every returned edge carry
  `episodes` (UUIDs of its **live** producing episodes only, at most 20), `episodes_truncated`
  (true when more than 20 live producers exist) and `source_files` (each live producer's
  `source_file`, or for a legacy episode its stored `source_description` unsplit; an edge with no
  recorded producers falls back to its legacy sources, capped at 20 — on that path
  `episodes_truncated` means sources were dropped, not that live producers exist), so a walk
  result can be turned into citations. Superseded or deleted episodes are never cited. Without the flag the response is
  byte-identical to before. `knowledge_capabilities` advertises the `walk_provenance` feature.
  The MCP tool schema, the IPC/MCP reference, `docs/llms-full.txt` and the README are updated.
- **`knowledge_process_chunk` no-ops on an identical resubmission (#858, ADR-0858).** When a
  resubmitted chunk matches the chunk's single live episode (text, attributes, origin,
  `source_file`, `doc_id` and any explicit `reference_time`), the call returns
  `{"status": "unchanged", "episode_uuid": ...}` with no embedder or extractor call and no WAL
  record, instead of re-extracting and superseding. Any difference takes the supersede path as
  before. The no-op is skipped while a document supersession is pending on the live episode, while
  another call for the same chunk is in flight, and (with a `doc_id`) where the document-origin
  guard would refuse. `knowledge_capabilities` `features` gains `unchanged_noop`.
- **Graph question answering eval: `lcg-eval graph-qa`, ontology ingest and kept workspaces
  (#821, ADR-0821).** E13's graph question-answering eval (#815) ran only as scratch Python, so
  none of its numbers could be reproduced and `knowledge_walk` (#820) had no regression check.
  - `lcg-eval retrieval --ontology <file> [--ontology-mode open|strict]` ingests under an ontology
    and records its hash and mode in the report. A recorded cassette gets a `<cassette>.meta.json`
    sidecar with the hash. Replaying it under a different hash fails before ingest, naming both
    hashes; a cassette without a sidecar is replayed with a warning.
  - `--keep-workspace <dir>` shuts the service down gracefully and keeps the ingested workspace,
    with an `lcg-eval-workspace.json` manifest, for `graph-integrity` and `graph-qa`.
  - The retrieval-v2 fixture gains `graph-questions.jsonl`, generated by `retrieval-gen` and checked
    by `--check`. It holds the 129 E13 questions, identical to the reference, with its seed-815
    67/62 dev/test split, plus 15 new inverse-direction questions. The fixture also gains
    `ontology-v3.1.yaml` and the recorded E13 route-v5 plans (`e13-v5-plans.json`).
  - `lcg-eval graph-qa --workspace <dir>` runs these runners: `passages`,
    `passages-belief-rerank`, `qmd`, `walk` (an LLM planner over `knowledge_get_ontology`, then
    `knowledge_walk`) and `route`. One reader prompt serves them all, and answers are scored as
    first-answer match, set F1 or exact in-order match. The report gives every number per shape,
    per family, for E13 and for all questions, and per dev/test half, with paired-bootstrap
    differences (seed 788). Recorded plans files and an on-disk response cache make reruns free.
    The workspace is copied and never modified.
  - The judge, planner and reader share one Anthropic-compatible provider configuration:
    `--anthropic-base-url` / `--anthropic-endpoint`, `ANTHROPIC_BASE_URL`, `ANTHROPIC_AUTH_TOKEN`.
    The subscription bridge therefore works without an API key.

- **Ontology extraction keeps literal-valued facts on the entity they describe (#823, ADR-0823).**
  Under an ontology, a fact whose object is a value ("Marlin Core has a monthly budget of $4,200")
  was often stored on an edge to an unrelated nearby entity (`Marlin Core HAS_MEASURE Tomas
  Kowalski`): 27 of 440 value facts on the v2 corpus under ontology v3.1, against 2 free-form. The
  cause was the edge contract: a value can never be an endpoint, and the prompt told the model to
  find a second entity for every fact. Under an ontology with an extractable relation type (strict
  and open), the edge prompt now asks for such a fact with both endpoints set to the one entity, and
  ingest stores it as a self-loop marked `literal_object` (`edges_literal_object`); no value node is
  created. Self-loops skip the direction check and survive merges, rebinds and the canonicalize
  repair. In every mode, an edge whose fact states a value but does not name both endpoints is
  stored with `suspected_misattachment` (`edges_suspected_misattachment`), never dropped. The
  free-form edge prompt is byte-identical. Existing graphs are not repaired. `knowledge_walk`
  returns these self-loops on the last hop of a value walk (`answer_type` `"value"` or absent), so
  value questions stay answerable by a walk. A self-loop never extends the frontier and is not a
  candidate on earlier hops (ADR-0820 amended). See `docs/ontology.md#literal-valued-facts`.

- **Test-providers mode: built-in deterministic embedder and fact-line extractor (#851,
  ADR-0851).** Consumers that run lcg in their own tests no longer need to fake its embedder and
  extractor (the fakes matched lcg's prompts, and one embedder fake returned one vector for every
  text, merging unrelated entities). `--embedder test` selects a deterministic, offline hashed
  bag-of-words embedder (unit length, `LCG_EMBEDDING_DIM` or 768, model `lcg-test-bow`, bit-identical
  across platforms); `--extractor test` extracts entities and edges only from fact lines,
  `SRC -> DST: fact` (`RELATED_TO`) and `SRC -[REL_NAME]-> DST: fact`, and never touches a prompt.
  Explicit flags only, never inferred from the environment; rejected with the matching real-provider
  flags, with `--connect` and (for the extractor) with the cassette variables. `knowledge_status`
  and `health_check` gain an additive `providers` object, and startup logs a `TEST PROVIDERS ACTIVE`
  line. The fact-line grammar and embedder guarantees are published in `docs/test-providers.md`, and
  every example there is executed by lcg's tests.

- **`knowledge_capabilities`: the socket describes itself (#854, ADR-0854).** A new read-scope
  method (IPC and MCP, no DB access, no lock, answers in degraded mode) returns `server_version`
  (the crate version), `protocol_version` (integer, `1`; bumped only on a breaking socket-protocol
  change), `features` (sorted stable feature strings, seeded with `process_document`,
  `chunk_supersede`, `walk`, `origin`, `lint`, `writable_groups`, `hybrid_passage_search`) and
  `methods` (sorted names of every method the dispatcher accepts, checked against the dispatcher by
  a test). `health_check` additionally reports `server_version` and `protocol_version` in all three
  states (additive; existing fields unchanged). The MCP registry grows from 57 to 58 tools and the
  IPC surface from 58 to 59 methods.

- **Ontology edge direction: define, validate and repair (#816, ADR-0816).** With an ontology, 34%
  of typed edges on known-true links on the v2 corpus pointed the wrong way (the extractor made the
  sentence's subject the source). Relation types now accept `source_type`/`target_type` as a name or
  a list (matching through `parent` ancestry), `inverse_aliases` (names that read the relation the
  other way, e.g. `APPROVED_BY`) and `symmetric: true`; all additive, existing ontologies load with
  an unchanged hash. The edge prompt defines direction in every mode and renders `(Person → any)`,
  `(Person | Team → Project | System)`, symmetric markers and inverse aliases. At ingest (strict and
  open), an edge that fits its signature only when reversed is swapped (`edges_swapped`), and one that
  fits neither way is stored unchanged with `signature_mismatch` in its `attributes`
  (`edges_signature_mismatch`); no edge is dropped. `knowledge_canonicalize_relations` applies the
  same rules to a stored graph without re-extraction, supports `dry_run`, is idempotent, and reports
  `swapped_count`, `signature_mismatch_count` and per-type `by_type`. An undeclared type in a
  signature logs a load warning and is ignored.

- **`lcg-eval graph-integrity`: score an extracted graph against the fixture skeleton (#819,
  ADR-0819).** Retrieval evals score passage ranking and never read an edge's type, direction or
  endpoints, so a badly wrong graph could score well (#816). The new subcommand is a deterministic
  report over an ingested workspace (no LLM, network or extraction provider; the workspace is read
  from a copy and never written): skeleton entities found, split and typed; true links per attribute
  present, with the expected relation type and in the right direction; value facts stated on an edge
  of the right entity and misattached to another skeleton entity; junk nodes named like note IDs;
  and `signature_mismatch` marks plus per-type fit / reversed / neither against the ontology's
  signatures. The entity-kind and relation mapping is data (`retrieval-v2/graph-mapping.json`).
  `--out` writes `report.md` and `report.json`; `--compare <report.json>` prints per-metric deltas.
  Measurement only; see `docs/graph-integrity-evaluation.md`.

- **`knowledge_walk` and `knowledge_get_ontology`: caller-planned typed relation walks (#820,
  ADR-0820).** `knowledge_walk` follows typed relations from a start entity along hops the caller
  plans (relation types, a ranking phrase and a direction per hop, plus an optional answer type),
  ranks each hop's edges by hop-phrase similarity to the edge fact (a soft or hard direction
  preference, a fixed 0.05 bonus), keeps the top 3 (or 10 in `list`/`history`) and returns the
  chosen edges with typed endpoints plus a deduplicated `facts_text` in the typed reader format.
  `knowledge_get_ontology` returns the effective ontology as the planning menu. Both are
  read-scope, read-only (no WAL writes) and exposed as MCP tools (56 tools; the read scope
  has 21). LCG makes no LLM call: the agent using LCG is the planner. E13 measured this walk at
  0.91 against 0.37 for the best passage search on the v2 graph questions.
- **`knowledge_reembed_missing`: repair zero-vector embeddings across all kinds (#809, ADR-0809).**
  An admin tool, `knowledge_reembed_missing(group_id, kinds?, dry_run?)`, re-embeds exactly the rows
  the zero-vector record (#808, `knowledge_status` `zero_vector_rows`) lists for a group — entity
  `name`, entity `summary`, relationship `fact` and episode `content`, default all — from their
  stored source text, with replay's retry/backoff policy and the document-role embedder. It returns
  per-kind `candidates`, `reembedded`, `failed` and `skipped_no_source`; a repaired row leaves the
  record (so the status count drops) and a failed one stays for a later retry. `dry_run` only counts.
  All embedding finishes before any vector index is dropped, and only the indexes of kinds with
  something to write are dropped and rebuilt; those indexes span every group, so writes are blocked
  and vector search waits while one is down. A failed rebuild is reported in `index_rebuild_errors`
  and the next search rebuilds automatically. Admin scope, group-scoped under `--writable-groups`
  (MCP tools: 56 → 57). The index drop/write/rebuild lifecycle is now shared with
  `knowledge_backfill_summary_embeddings`, which now restores the prior `indices_built` value
  instead of forcing it `true` and attempts its rebuild even after a failed write.
- **`LCG_SEARCH_MIN_SCORE`: configurable default `min_score` for `knowledge_search_passages`
  (#812, ADR-0812).** The default floor used when a request omits `min_score` was a hard-coded 0.5,
  which can let unrelated passages through for some embedders (#811). Operators can now set it per
  service. Unset keeps 0.5 and results are unchanged. Values outside 0.0–1.0 are clamped; an empty,
  non-numeric, `NaN` or infinite value fails startup. An explicit request `min_score` (including
  `0.0`) always wins, and it applies to both `vector` and `hybrid` modes. `knowledge_status` gains
  an additive top-level `search_min_score_default` field.

- **Replay embedding recompute retries transient embedder failures and records the rows it could
  not embed (#808, ADR-0808).** During WAL replay, a timeout, connection reset, HTTP 5xx/503 or 429
  from the embedder is now retried with exponential backoff and jitter instead of zero-filling a
  whole 64-row window; when retries are exhausted the window is split and the halves retried down
  to a single row, so one text the embedder cannot process fails only its own row. Non-transient
  errors (other 4xx, wrong dimension, non-finite values) are never retried. Bounded by
  `LCG_REPLAY_EMBED_RETRIES` (default 4; 0 disables retry and splitting),
  `LCG_REPLAY_EMBED_BACKOFF_MS` (500) and `LCG_REPLAY_EMBED_BACKOFF_MAX_MS` (10000), validated at
  startup (an invalid value is fatal and names itself), plus a per-window budget and a
  cross-window breaker so a dead embedder costs about one timeout per window after the first
  window (the first window of an outage can spend its whole budget, about 23 minutes at the defaults). Rows that still end
  up with a fallback zero vector are recorded durably per group, in the same transaction as the
  row, and `knowledge_status` reports `wal_groups.<gid>.zero_vector_rows`
  (`{"total", "by_kind": {name, fact, summary, content}}`, always present, exact, survives a
  restart). A full rebuild resets the record to its own failures. Additive; replay only — live
  ingest is unchanged. This reverses ADR-0510/0541's no-retry-on-timeout for the replay path only.
  See [operations](docs/operations.md#embedding-failures-during-replay-retry-and-the-zero-vector-record).
- **Hybrid passage search: `knowledge_search_passages` `mode` and `belief_aware` (#789,
  ADR-0789).** `mode: "hybrid"` fuses BM25 over episode text (the existing `episode_content`
  full-text index) with the vector ranking by *weighted* Reciprocal Rank Fusion (lexical weight 0.4,
  vector 1.0) and then, with `belief_aware` (default on in hybrid; on in vector too since #806), ranks a derived
  page below the primary note it cites and a superseded passage below its successor. The qmd-style
  top-rank bonus was dropped: it was indistinguishable from plain RRF. `mode: "vector"` with
  `belief_aware: false` is the previous behaviour. In hybrid mode `score` is the fused rank score and a new `similarity` field carries the
  cosine where the vector retriever matched; `min_score` floors only the vector retriever.
  `group_ids` and `origins` apply to both retrievers; a missing full-text index falls back to
  vector-only. **The default stays `vector`** (set `LCG_PASSAGE_SEARCH_MODE=hybrid` to opt in): the
  v2/v1 retrieval eval scored hybrid below vector on v2 (overall nDCG@10 0.527 RRF / 0.531 with
  bonus vs 0.568; paraphrase 0.150 to 0.070), so hybrid is opt-in only (see ADR-0789). New opt-in eval configurations
  `lcg-passages-hybrid`, `lcg-passages-hybrid-belief` and `lcg-passages-belief`. (Superseded by #806:
  belief-aware is the measured default, and `lcg-passages` tracks the shipped default.)


- **`knowledge_search_passages` accepts caller-supplied query variants (#802, ADR-0802).** An optional
  `queries` array (at most 5 non-empty strings, at most 2000 characters in total) carries rewrites of
  `query` that the calling agent writes itself: keywords the note would use, a likely name for the thing
  described, a one-sentence hypothetical answer. All queries are embedded in one batched call, and each
  runs the request's full pipeline concurrently (its `mode`, `group_ids`, `origins` and `min_score`; in
  `hybrid` a variant's keywords reach BM25). The per-query rankings are fused with weighted RRF: the primary
  query weighs 2 and the variants share a total weight of 1, so together they can never outweigh it
  (the primary keeps at least 2/3). Belief-aware ranking, where on, runs once on the fused list. With
  `queries`, `score` is the fused rank score, `similarity` the best cosine, and each passage carries
  `matched_queries`, the indices into `[query, ...queries]` that retrieved it. Without `queries` the response
  is unchanged. LCG runs no model for this. Eval: `lcg-passages-variants`, `lcg-passages-belief-variants`
  and `lcg-passages-hybrid-belief-variants` configs, the `query-variants.jsonl` fixture with a
  verbatim-leak check, `lcg-eval retrieval-variants` (offline `--export-prompts` / `--replies`), and a
  variants report section.
  **Known regression:** on the v2 eval, variants lower multi-hop nDCG@10 by 0.062 [-0.107, -0.026]
  (vector) and 0.059 [-0.097, -0.027] (hybrid), with the committed fixture. The five variants paraphrase each
  other, so their agreeing votes lift generic "other company's note" distractors above the primary's own top
  hits; variants that drop a question's named entity make it worse. They help passage lookups (+0.11) and, in
  hybrid mode, paraphrase (+0.082 [+0.017, +0.153]); overall is within noise. `queries` is opt-in. Callers
  should keep every named entity in each variant, send no placeholders, and skip variants for multi-part
  questions whose entities are explicit; entity-preserving variants are the planned mitigation (ADR-0802).

- **Optional rerank and query-expansion stages for `knowledge_search_passages` (#796).** New optional
  parameters `rerank`, `rerank_candidates` and `expand` (and `LCG_RERANK`, `LCG_RERANK_CANDIDATES`,
  `LCG_EXPANSION_*`, `--reranker-uds|http`, `--expander-uds|http`). Rerank rescores the top candidates with
  a local cross-encoder served by the CoreML sidecar's new `/v1/rerank` route and blends in belief and
  recency, so a superseded note does not outrank its replacement when both are among the reranked candidates; expansion rewrites the query with a local LLM
  and RRF-fuses the variants. Both are **off by default** (see ADR-0796 for the maintainer's v2/v1 measurements); the first stage under
  them is the belief-aware default of #806 unless a call says `belief_aware: false`. A call that opts in to neither is unchanged, and a stage that
  cannot run degrades to first-stage results with `applied: false`. `lcg-eval retrieval` gains
  `lcg-passages-rerank`, `lcg-passages-belief-rerank`, `lcg-passages-expand` and `lcg-passages-expand-rerank`.

- **Document mode: `knowledge_process_document` (write) and `knowledge_preview_chunks` (read)
  (#785, ADR-0785, slice 1 of #733).** Send a whole document as a completeness claim; the server
  chunks it by section, skips unchanged sections by content hash (an identical resubmission makes
  zero extraction calls), extracts changed ones with a `<DOCUMENT_CONTEXT>` block (title, heading
  path, origin, document map), and commits the revision in one step — superseding changed sections
  (`revision`) and retiring vanished ones (`chunk_removed`) without the client sending removals. A
  failed or cancelled call retires nothing; its pending episodes are never believed. Episodes carry
  the server-minted `revision_id` and their `byte_start`/`byte_end` span. The first document-mode
  ingest of a `doc_id` supersedes its chunk-mode episodes. New settings `LCG_DOCUMENT_MAX_BYTES`
  (default 512 KiB at the time; 2 MiB as released, #862) and `LCG_DOCUMENT_CHUNK_MAX_CHARS` (default 6000). `knowledge_process_chunk` is
  unchanged.

- **Embedder roles and instruction profiles (#790, ADR-0790).** Every embed call now states whether
  the text is a query (a search string) or a document (stored text), so asymmetric models (BGE,
  nomic, e5) can get the prefixes they were trained with.
  - `LCG_EMBEDDING_PROFILE` takes `none` (default), `bge-v1.5`, `nomic-v1.5`, `e5` or `embedder`;
    `LCG_EMBEDDING_QUERY_PREFIX` and `LCG_EMBEDDING_DOCUMENT_PREFIX` override one side each. An unknown
    profile fails startup and lists the valid names. With `embedder`, the embedder applies its own
    instruction when it advertises support (`input_type`), and a text never receives two instructions.
  - **With no configuration nothing changes:** under `none` every string sent to the embedder is
    byte-identical to before.
  - The document prefix is part of the workspace's embedding identity, so changing it reports
    `mismatch` until a rebuild records the new one; the query prefix is not, and needs no re-embed.
  - `knowledge_status` gains additive `embedding_instructions` and `embedding_doc_prefix` fields. The
    macOS sidecar accepts an optional `input_type` and reports its real model id
    (`coreml-<model file stem>`, still `coreml-bge-base-en-v1.5` by default).
  - See [configuration](docs/configuration.md#embedding-instruction-profiles).

- **Integrator guide and minimal client profile (#862, ADR-0862).** New
  [`docs/integrator-guide.md`](docs/integrator-guide.md), linked from the docs index and the README:
  the transport (socket, newline-delimited JSON-RPC, one request at a time per connection, timeouts),
  discovery with `knowledge_capabilities`, groups and their defaults, ingest / update / retire / delete
  side by side, search and neighbours with recommended parameters (`min_score`,
  `LCG_SEARCH_MIN_SCORE`, `include_episodes`), provenance and citations, and health checks. It
  defines a **minimal client profile** of nine methods whose names, required parameters, documented
  result fields and error codes are kept compatible across releases: `health_check`,
  `knowledge_capabilities`, `knowledge_process_chunk`, `knowledge_process_document`,
  `knowledge_retire_document`, `knowledge_delete_by_source`, `knowledge_search_passages`,
  `knowledge_find_entities` and `knowledge_get_entity_neighbors`. A test fails if one leaves the
  dispatcher or the MCP registry (bar `health_check`, which is not an MCP tool), if a required
  parameter changes, or if the guide's list and the test's disagree.
- **`document_max_bytes_env` capability feature (#862).** Advertised by `knowledge_capabilities`
  when the server has the 2 MiB default and the strictly validated `LCG_DOCUMENT_MAX_BYTES`.

- **Nine more `knowledge_capabilities` feature strings for this release's changes (#885 follow-up).**
  The release runbook's coverage step found changes that shipped with neither a string nor a stated
  reason. New `features` entries, all additive (`PROTOCOL_VERSION` stays 1, no runtime behaviour
  changes): `belief_aware_passages` (#806), `delete_orphan_prune` (#859), `embedding_profiles` (#790),
  `literal_object_edges` (#823), `ontology_edge_direction` (#816), `ontology_hash` (#881),
  `passage_expansion` and `passage_rerank` (#796), and `passage_query_variants` (#802). The IPC
  reference's "Changes deliberately not advertised" now lists the bug fixes and `lcg-eval` changes
  that need no string, and why.

- **`knowledge_move_document`: rename or move a document without re-extracting it (#903,
  [ADR-0903](docs/adr/0903-move-document-rekey.md), feature `move_document`).** A consumer that
  renamed a note had to remove it and ingest it again, paying for extraction twice on unchanged
  text. The new `write`-scope method re-keys a document's episodes from an old `doc_id` / source
  path to a new one (optionally rewriting chunk ids by prefix) with no extractor, LLM or embedder
  call; entities, relationships, embeddings, belief history and origin are untouched. `moves` is a
  batch applied all-or-nothing (a folder rename is one call). The destination must have no episodes
  or document state of any kind (no episode of any liveness at the new `doc_id`, path or chunk-id
  prefix, no revision or supersession record for the new `doc_id`); anything live in the way is
  `occupied_destination` (a merge, not a move), anything else `destination_has_history`. Also
  refused, with nothing changed and nothing logged: unknown source, cross-group, a chunk-id
  collision between moves of one batch, identical identity and batch conflicts.
  The batch is applied in one database transaction, so a failure part-way leaves nothing changed or
  logged and re-sending works; the refusals are also returned as structured `error.data.refusals`
  (`{index, code, message}`); and a move waits (up to 30 s) for an in-flight `knowledge_process_chunk`
  of the moving chunks.
  Re-keys the document-mode revision and document-supersession state too, so the next ingest at the
  new `doc_id` is still a no-op. Logged as fixed-valued, uuid-keyed updates, so rebuild, dump and
  overlapping replay agree. `dry_run` supported. MCP tool count 59 → 60, IPC methods 60 → 61.
  - Raw-socket clients: purely additive (a new method and the `move_document` feature string); no
    existing method's scope or response semantics change, so this is not breaking and
    `PROTOCOL_VERSION` is unchanged.

- **Changelog fragments: one file per PR instead of editing `CHANGELOG.md` (#904,
  ADR-0904).** Every PR used to add its entry to the same `## [Unreleased]` block, so concurrent PRs
  always overlapped and the merge train landed them one at a time. A PR now adds
  `changelog.d/<issue>-<slug>.md` using the usual `###` section headings, and the release PR runs
  `scripts/assemble-changelog.sh` before renaming `[Unreleased]`, which merges the fragments (and any
  entries already under `[Unreleased]`) into one grouped section and deletes them.
  - `scripts/assemble-changelog.sh --check` validates every fragment (known section, entries under
    every heading, file name) and runs on every PR, including docs-only ones.
  - The contract guard (#852) accepts a `changelog.d/` fragment as the changelog entry for a
    `contract/` change. Editing `CHANGELOG.md` directly still works during the transition.
  - The published `CHANGELOG.md`, the GitHub Release body and the release archives are unchanged.
  - The "CHANGELOG rules for raw-socket clients" in CONTRIBUTING apply to fragment text.

### Fixed

- **`find_entities` `include_episodes` no longer reports episodes of a pending document revision
  (#883, ADR-0857 addendum).** The entity provenance read used a supersession-only liveness check,
  so an episode written by an uncommitted `knowledge_process_document` revision was cited as a
  live mention while `knowledge_walk` `include_provenance`, search and belief treated it as not
  live. It now uses the belief/search predicate (`live_at`): the episode is absent before commit
  and present after. `support`, `corroboration` and edge `support` (plus the `origins` filter) on
  `find_entities` / `find_relationships` follow the same predicate, so **their values change while
  a document revision is pending** (pending content is not counted until it commits); nothing
  changes otherwise, and no response shape changes. The ingest veto for derived/answer content is
  deliberately unchanged. The reference now states why the per-entity cap (50) and the per-edge
  walk cap (20) differ.

- **`lcg-eval --ontology` never reached the spawned service (#881).** `spawn_service` staged
  `.lcg/ontology.yaml` but did not set `LIMINIS_WORKSPACE_ROOT`, the only way the service finds its
  ontology, so `retrieval --ontology` and `graph-qa` extracted free-form while the output claimed
  the ontology. The variable is now always set to the eval workspace, overriding any inherited
  value. Unreleased regression from #821 (#842); the service is unaffected.

- **`knowledge_dump_wal` no longer drops every native-ingest MENTIONS edge (#882, ADR-0882).**
  Native ingest creates MENTIONS edges without a `uuid`, and the dump skipped uuid-less rows, so a
  dump→rebuild had zero MENTIONS and entity→episode provenance (`episode_uuids`,
  `include_episodes`, `support`/`corroboration`) was lost. The dump now emits every MENTIONS edge,
  keyed on `(episode, entity, group_id)` rather than the edge uuid, so existing graphs need no
  backfill and replay stays idempotent (including legacy NULL-`group_id` edges, which are created
  only when no NULL-group edge exists for the pair, and stay NULL-group). Edge-dump paging (MENTIONS, HAS_EPISODE, HAS_MEMBER,
  NEXT_EPISODE) now orders by every dumped column, so a source with more than a page of edges can
  no longer lose or repeat edges across a page boundary. Parallel duplicate
  `(episode, entity, group_id)` edges collapse to one on rebuild.

- **`knowledge_delete_by_source` no longer deletes other sources' episodes, and
  `knowledge_get_entities_by_source` returns only the requested source's live entities** (#829,
  #830, #853). Both matched the composed `source_description = "<source_file>:<chunk_id>"`
  loosely: delete-by-source prefix-matched, so deleting `https://a.com` also **permanently
  deleted** every episode of `https://a.com:8443/...`; entities-by-source substring-matched, so
  `https://a.com/p` also returned `/page`, `?x=1` and `/sub` entities, superseded episodes
  included. Episodes now store `source_file` and `chunk_id` separately, and both operations match
  the stored `source_file` exactly, byte for byte. Episodes written before this change fall back
  to a safe legacy rule that derives the source from the episode's own name and never matches a
  different source. Entities-by-source now counts live (not superseded, committed) episodes only.
  `knowledge_mark_chunk_removed` and `knowledge_delete_chunk_episode` were checked: they match the
  chunk ID exactly and are unchanged. See [ADR-0853](docs/adr/0853-episode-source-identity-and-exact-source-matching.md).
  - **Behaviour change** for clients that relied on substring or prefix matching. In particular, a
    `knowledge_add_episode` row with `source_description = "file:section"` is no longer deleted or
    returned for source `"file"`; a raw episode matches only its exact `source_description`. Use
    `knowledge_delete_chunk_episode` for a legacy row the rule cannot attribute.
  - **Additive response fields:** `source_file` and `chunk_id` on `knowledge_get_episodes` items
    (projectable with `fields`), `knowledge_search_passages` passages and
    `knowledge_get_affected_work` candidates. They are omitted for legacy episodes. Request shapes
    are unchanged.
- The D1 identity-set guard now detects an identity removal when the group's stamp
  (`.lcg/identity-set/<group>.json`) is missing (#778). Previously a missing stamp read as the empty
  set, so removing `identity: true` from a group's only identity type compared equal and
  `knowledge_reload_ontology` / `knowledge_add_episode` were accepted while entities still carried
  `kind = <type>`. The stamp is now restored from the WAL ontology sidecar on first resolve (not only
  after a rebuild), and the stored entity kinds are checked against the current identity set.
  Operators may now see a `-32003` refusal for a group with a missing stamp and stale identity-kind
  data, where it was previously accepted.

- **Extraction no longer creates entities named after a note ID (#824).** Under an ontology with a
  `Document` type, extraction could return an entity that was really a note ID cited as a
  `[[wikilink]]` (`Sources: [[project-quill-core-1]]`), which absorbed edges that belonged to real
  entities and showed up in walks and entity search. The text prompt now says such citations are not
  entities, and an extracted entity whose normalised name equals the episode's own source ID is
  dropped. The host-asserted `Document` / `Source` entity is unaffected. Existing graphs are not
  repaired.

- **`knowledge_walk` no longer drops an answer reached on the previous hop through a sibling edge (#912).** A hop's candidate rule excluded every entity already visited, including the current frontier, so when hop 1 reached both a supplier and one of its projects, hop 2 could not take the `project -SUPPLIED_BY-> supplier` edge and the walk dead-ended or lost the answer (E17 graph-qa g116). From hop 2 on, only the start entities and entities of earlier hops are excluded, so walks still never cycle back. An edge between two frontier entities is now a candidate in both orientations, each scored against the hop's direction, and ranking keeps the better one so it takes one beam slot. This also fixes the latent wrong `direction_matched` for such edges on `in` hops. Affects `knowledge_walk` raw-socket clients and graph-qa; not BREAKING (no schema change), but `candidate_count` can be higher than before on hop 2 and later. Sideways edges (both ends in the frontier) rank below forward edges on equal score, are limited to the beam slots forward edges do not need (at least half the beam) while forward edges compete, carry both ends into the next frontier, and do not stop a `hard` direction hop from falling back.

### Changed

- **The edge extraction prompt changes in every mode (#816, ADR-0816).** It now defines `source_name`
  as the subject of the relation as its type name reads, and open-mode relation lists render declared
  signatures. This relaxes ADR-0310's byte-identical open-mode constraint for the edge prompt.
  **Recorded extraction cassettes hash the prompt, so any cassette with `extract` calls (including
  `crates/eval/fixtures/retrieval-v2/cassette.jsonl`) must be re-recorded to re-extract.**

- **Behaviour change: `knowledge_search_passages` is belief-aware by default (#806, ADR-0806).**
  A request that omits `belief_aware` now ranks a derived page below the primary note it cites and a
  superseded passage below its successor, in `vector` mode as well as `hybrid` (which already did).
  **Results are re-ordered by default** where a corpus has such pages or supersessions, and a
  demoted passage's `score` is lowered to just below the passage it ranks under, so the `score` can
  differ as well as the order. On the v2 retrieval corpus this is +0.081 nDCG@10 overall (0.568 to
  0.649) and +0.174 on temporal questions, with unchanged latency. The default mode stays `vector`.
  **To restore the previous ordering**, send `belief_aware: false` on the request, or set
  `LCG_PASSAGE_BELIEF_AWARE=off` for the service; either gives the pre-change output byte-for-byte
  in `vector` mode. An explicit request value wins over the environment switch. With the switch off
  `hybrid` yields weighted RRF without the rules, which differs from the old hybrid default.
  The eval's `lcg-passages` now means the shipped default; the new opt-in `lcg-passages-raw`
  (`belief_aware: false`) is the old baseline.

- **`knowledge_process_document` accepts documents up to 2 MiB by default (#862, ADR-0862).** The
  cap was 512 KiB, which refused real web pages of about 600 K characters. A larger document is
  still refused with `document_too_large` (the message names the cap and `LCG_DOCUMENT_MAX_BYTES`)
  and is never truncated. A 2 MiB document of mock-provider ingest peaked at about 0.6 to 0.7 GB
  RSS in a debug build and took 17 to 41 s; see the ADR for the measurements.
- **The oversize `knowledge_process_chunk` `warning` and tool description now point at
  `knowledge_process_document` (#862)** instead of telling the caller to split the input. The
  warning's `type` and fields are unchanged; only the `message` text changed.

- **`docs/llms-full.txt` is no longer committed (#904, ADR-0904).** `scripts/generate-docs-llms-full.sh`
  runs when the docs site is built and published, so the site still serves `llms-full.txt` at the same
  URL. The `docs-drift` check now runs the generator on each PR (it still rejects the same constructs)
  instead of diffing a committed copy, and a docs build fails if the file is missing rather than
  publishing without it. The raw `docs/llms-full.txt` link on github.com no longer resolves.

- **Graph-question gold answers include facts the v2 prose states (#907, ADR-0907).** The LLM-rendered
  corpus introduced two project owners the skeleton lacks, so a correct extraction was marked wrong
  (g109 scored 0.67 for `[Orbit Core, Telemetry clean-up]`). A new fixture
  `crates/eval/fixtures/retrieval-v2/prose-facts.json` records them; `retrieval-gen` folds a `stated`
  fact into the gold and lists an `ambiguous` one under a new optional, additive `optional_answers`
  field, which `lcg-eval graph-qa` excludes from both precision and recall for `set` questions.
  `graph-questions.jsonl` is regenerated: only g072, g109, i013 and i014 change (ids, text and splits
  do not), and the question-set version is now `meridian-questions-4`, so **graph-qa scores from
  before and after are not comparable on those four questions**. The corpus and cassette are
  unchanged. Optional answers match by normalised equality (a fragment such as "Routing" still costs
  precision), per-question graph-qa report rows list `optional_answers` where there are some, and
  `questions.meta.json` records a `prose_facts_hash` that `retrieval-gen --check` verifies.

### Response schemas

- **Published JSON Schemas for the responses consumers read (#852, ADR-0852).** Consumers knew lcg's
  method names but not the shapes of the results, and typed them by guessing: a notebook-health view read
  `knowledge_lint` details by the wrong keys (`details.derived_document`, the `causes` map and
  `finding.reason`) and shipped a bug that no lcg test could catch.
  - New `contract/<method>.schema.json` (JSON Schema draft-07, self-contained) for the result of
    `health_check`, `knowledge_status` (including `wal` and `wal_groups`), `knowledge_search_passages`,
    `knowledge_find_entities` (including the #857 provenance fields), `knowledge_find_relationships`
    (including `belief`), `knowledge_process_chunk` and `knowledge_lint` (per-category `details`).
    Every release attaches them, with a generated `contract-manifest.json` naming the lcg version, so a
    consumer fetches them at the pinned version like the binary and validates a recorded response or
    generates types with no running engine.
  - lcg's own tests validate real handler responses against the committed schemas, so renaming,
    removing or retyping a field fails lcg's CI first; a second test fails when the committed files are
    stale. A PR that changes a schema must update this changelog.
  - Compatibility policy, judged from the reader's side (the schemas describe what lcg emits): removing
    or renaming a field, widening a type (`T` to `T|null`), making an always-present field optional or
    adding a union alternative is **BREAKING**; adding an optional field, narrowing a type or making an
    optional field always present is not. Additional properties are allowed.
  - No wire change: handlers are untouched and the schemas were written against the real responses
    (the shapes pinned include `derived_document`, the `causes` map and `finding.reason`).
  - `contract/knowledge_status.schema.json`: describes the opt-in `episode_breakdown` block (#884,
    `include_episode_breakdown: true`) and `episode_breakdown_unavailable` as optional properties.
    Additive, not breaking.
  - `contract/knowledge_find_entities.schema.json`: describes the `include_episodes` provenance fields
    (`episode_uuids`, `source_descriptions`, `source_files`, `episodes_truncated`; #857, #883) as
    optional properties. Additive, not breaking.
  - `contract/knowledge_process_chunk.schema.json`: describes the optional `warnings` array (#856).
    Additive, not breaking.
  - `contract/knowledge_process_chunk.schema.json`: the result is now an `anyOf` of the ingested shape
    and the #858 unchanged-resubmission shape (`status: "unchanged"` with `success`, `chunk_id`,
    `source_file`, `episode_uuid`, `duration_seconds` and none of the ingest counters). Additive for
    readers of the ingested shape: that shape has no `status` key and is unchanged.
  - `contract/knowledge_search_passages.schema.json`: describes the optional `legs` and `lexical_score`
    passage fields (#871). Additive, not breaking.

### Documentation

- **`health_check` field semantics, and a new `ready_for_reads` field (#855, ADR-0855).** Since
  ADR-0628 (0.16.1, "0.16 era"), `healthy` means *idle and ready for writes*, not liveness: while any
  write holds or waits for the write lock, `health_check` answers `{ok: true, healthy: false,
  state: "busy"}`. Raw-socket clients written before then that read `healthy` as "LCG is up" will
  see LCG as unavailable during every ingest, although reads keep working. Use `ok` for liveness
  and the new additive `ready_for_reads` (`true` whenever the database is loaded, including while
  `busy`; `false` only when `degraded`) for read availability. `busy` still reports
  `healthy: false`. See the IPC reference's health check contract and
  [`docs/releases/0.16.1.md`](docs/releases/0.16.1.md).

### Known issues

- **Windows (#719):** unchanged from 0.18.x. lbug's CHECKPOINT can silently corrupt some STRING and
  INT8/UINT8 data. The fix is merged upstream (LadybugDB/ladybug#1593) but isn't in an lbug release yet;
  it will arrive with the lbug upgrade (#718). `knowledge_rebuild_from_wal` restores a graph.
- **Part 2 of #836 is not in this release:** `deadline_ms`, joining a duplicate in-flight resubmit and
  pipelining on one connection (#914).

## [0.19.1] - 2026-11-16

### Upgrading

- **Nothing to do.** No schema, storage or lbug change: storage stays 47, lbug stays 0.21.2, and the
  MCP registry stays at 52 tools. 0.19.0 opens a database 0.19.1 has written.
- A group that 0.19.0 refused after a rebuild into a fresh workspace (#775) is accepted on its next
  start or `knowledge_reload_ontology`, provided its data is consistent with its ontology.

### Fixed

- **A group rebuilt from its WAL into a fresh workspace root is no longer locked by the D1
  identity-set guard (#775, #776, ADR-0776).**
  - The guard used to count every entity whose labels mention a type. It now counts only entities
    whose `kind` would actually change under the new identity-bearing set. Replayed entities
    already carry their identity kinds, so a group with no `.lcg/identity-set` stamp (WAL-only
    hosts, fresh clones) accepts `add_episode` and `knowledge_reload_ontology` and writes its stamp.
  - A genuine flip on an established group is still refused with `-32003`: adding identity to a
    type whose entities have a different kind, or removing it from a type that some entity has as
    its kind.

### Changed

- **Identity flags on an ancestor type** no longer refuse because a descendant carries its label
  (#776). Kind is never inherited, so only entities whose own type is the flagged type count.
  ADR-0616's "flipping a flag on an ancestor is refused while any descendant carries its label" is
  superseded.
- **The WAL ontology sidecar (`.wal-ontology.json`) gains an optional `identity_types` field**
  (#776). `knowledge_rebuild_from_wal` restores a missing identity-set stamp from it and never
  overwrites an existing one. Sidecars written before 0.19.1 don't have the field and restore
  nothing; 0.19.0 ignores it.

### Known issues

- **Removing an identity flag while the stamp is missing isn't caught.** If a group's stamp is lost
  and identity is removed from a type before any rebuild, the change is accepted, as in 0.19.0. A
  rebuild from a WAL written by 0.19.1 restores the stamp and closes this gap (#778).
- **Windows:** unchanged from 0.18.x. lbug's CHECKPOINT can silently corrupt some STRING and
  INT8/UINT8 data (#719). The fix is merged upstream (LadybugDB/ladybug#1593) but isn't in an lbug
  release yet.

## [0.19.0] - 2026-11-16

### Upgrading

- **Schema additions on first start, no migration step and no storage-version change.** lbug stays
  0.21.2 and storage stays 47, so the database stays readable by 0.18.x.
  - Two nullable columns are added with `ALTER TABLE ... ADD`: `Episodic.origin` (#752) and
    `Episodic.write_path` (#292). There's no backfill, and NULL reads as before: origin `primary`,
    and today's name-based chunk supersede.
  - Two ART indexes, on `Episodic.name` and `Episodic.doc_id` (#291), are built over existing
    episodes on first open. It's a one-shot blocking step, and its duration on large graphs hasn't
    been measured.
- **Downgrade is possible.** 0.18.1 opens a database 0.19.0 has upgraded and written to, and
  rebuilds from 0.19.0's WAL with `knowledge_rebuild_from_wal`; it ignores the new fields.
- The MCP registry grows from 50 to 52 tools (`knowledge_lint`, admin `knowledge_stamp_origin`).

### Added

- **Episode origin** (#752, ADR-0752). Episodes carry a validated `origin`: `primary` (default),
  `external`, `derived` or `answer`. That stops an agent's own derived pages from corroborating
  themselves.
  - `knowledge_process_chunk` and `knowledge_add_episode` accept `origin`.
  - `knowledge_find_relationships` and `knowledge_find_entities` return additive `support` and
    `corroboration`.
  - `origins` filters `knowledge_find_relationships`, `knowledge_find_entities` and
    `knowledge_search_passages`.
  - A `derived` or `answer` write can't rewrite, revise or supersede primary or external content.
    It's refused with `origin_conflict:` before anything is written.
  - New admin method `knowledge_stamp_origin` labels existing episodes by path prefix or attribute
    kind. It supports `dry_run` and is idempotent.
  - Clients that never send `origin` see no change.
- **`knowledge_lint`** (#755, ADR-0755). A deterministic, read-only notebook health report that
  makes no LLM call. It's paged, with per-category counts and stable finding ids, and reports:
  - live contradictions on relations you declare single-valued;
  - stale derived pages whose primary evidence was corrected or superseded;
  - weakly supported facts;
  - orphan and near-duplicate entities;
  - unlinked mentions.

  Every finding cites its evidence.
- **Anthropic-compatible gateways** (#346, ADR-0346). The Anthropic extraction provider can target
  a proxy (OpenRouter, LiteLLM) or a Bedrock-style gateway: full invoke URL, token auth,
  `anthropic_version` in the body.
  - Configure it with `--anthropic-base-url` / `--anthropic-endpoint`, `ANTHROPIC_BASE_URL`,
    `ANTHROPIC_AUTH_TOKEN` and `LCG_ANTHROPIC_VERSION[_IN]`.
  - With none of these set, requests are byte-for-byte unchanged.
  - The startup log shows the endpoint (redacted) and the auth scheme, never credentials.
- **`lcg-eval retrieval`** (#754, ADR-0754). A retrieval-quality eval mode with qmd as an external
  baseline. It's a developer tool and changes nothing in the service. On Windows it reports that it
  isn't supported (#760).

### Fixed

- **`knowledge_process_chunk` no longer ends belief in an episode it didn't write** (#292,
  ADR-0292).
  - A chunk resubmission used to supersede every live episode in the group with the same name. That
    included a `knowledge_add_episode` row whose `name` happened to equal the `chunk_id`.
  - A revision now supersedes only `chunk`-marked rows and legacy NULL rows. It leaves any other
    same-named row alone, logs a `WARN`, and reports it in `left_alone_episode_uuids`.
  - **Caveat:** rows written before 0.19.0 are NULL and keep the old name-based behaviour.

- **`knowledge_add_episode` without `reference_time`** (#771). It's optional, and documented to
  default to now, but leaving it out failed with a TIMESTAMP conversion error, as it did in 0.18.x.
  A missing or blank value now means the current time, as for `knowledge_process_chunk`.

### Changed

- **Faster chunk and document lookups** (#291, ADR-0291). `knowledge_process_chunk`'s `chunk_id`
  lookup and the `doc_id` lookups use native ART indexes instead of scanning the group's episodes.
- **Release safety** (#725, ADR-0725). A tag run whose plan output is lost now fails instead of
  publishing an empty release, and `host` requires both build jobs to succeed.
- **CI**:
  - fixed an intermittent full rebuild of the lcg crates in the `test` job (build scripts now
    declare `rerun-if-changed`);
  - the FR-006 guard prints cargo's rebuild reasons (#764, #768);
  - Windows CI now lints `lcg-eval` (#760).

### Known issues

- **Windows:** unchanged from 0.18.x. lbug's CHECKPOINT can silently corrupt some STRING and
  INT8/UINT8 data (#719, upstream LadybugDB/ladybug#1447, microsoft/STL#6520).

## [0.18.1] - 2026-11-13

Full detail: [docs/releases/0.18.1.md](docs/releases/0.18.1.md).

### Upgrading

- **No migration.** No schema or storage change; storage stays 47 and lbug stays 0.21.2. Every new
  setting is opt-in, and with none set behaviour matches 0.18.0 except for the cross-group fix below.

### Added

- **`LCG_BUFFER_POOL_BYTES` and `LCG_MAX_THREADS`** (#737, ADR-0737): bound lbug's buffer pool
  (bytes, or `KiB`/`MiB`/`GiB`) and worker threads, for memory-limited containers where lbug's
  default (about 80% of system memory) led to OOM-kill loops during startup WAL rebuild. Unset keeps
  lbug's defaults. Invalid values are fatal at startup; there is no silent fallback.
- **Per-group write allow-list: `--writable-groups=<g1,g2,…>` / `LCG_WRITABLE_GROUPS`** (#742,
  implements #740, ADR-0742). Enforced in the daemon for IPC, standalone `--mcp-stdio` and attached
  `--mcp-stdio --connect` alike. A write to an unlisted group is refused with JSON-RPC `-32004`
  before any work is done. An omitted `group_id` is checked against the default group. Purges,
  rebuilds and rebinds also need every group that owns a cross-group pointer into the target.
  Whole-database operations need every present group listed. `knowledge_query_cypher` is refused
  outright while a list is set, reads included. Unset leaves every group writable.

### Fixed

- **Cross-group edges no longer go missing when groups are rebuilt in the "wrong" order** (#741,
  fixes #739, ADR-0741). Rebuilding the group that owns a cross-group edge before the group its
  pointer targets left the edge absent while `knowledge_status` reported the pointer `bound`, and no
  later rebuild repaired it. Every successful `knowledge_rebuild_from_wal` now demotes hop-less
  pointers to `unbound` and re-binds pointers into the rebuilt group, so the result no longer
  depends on rebuild order. `cross_group_rebind` is now non-null on every successful non-dry-run
  rebuild. An ordinary rebuild can now append rebind writes to *another* group's WAL stream, which
  previously happened only after a WAL reset.

### Changed

- **macOS release builds run on `macos-15`** (#735). GitHub retired `macos-14`; binaries still
  target macOS 11.0.
- Dependencies: `rmcp` 3.7.0 → 3.8.0 (#726); `swift-transformers` 1.3.5 → 1.4.0 in the local
  inference sidecar (#730); Astro and Starlight patch updates for the docs site (#729).

### Known issues

- **Windows: lbug's CHECKPOINT can silently corrupt some STRING and INT8/UINT8 data** (#719,
  LadybugDB/ladybug#1447). Unchanged from 0.18.0, and now reproduced on Windows x64 through lcg
  itself. Graphs can be restored from lcg's own WAL with `knowledge_rebuild_from_wal`. The fix
  needs an upstream lbug release; #719 tracks it.

## [0.18.0] - 2026-10-28

Full detail: [docs/releases/0.18.0.md](docs/releases/0.18.0.md).

### Upgrading

- **Re-ingest graphs written before this release** if you want belief time to cover them. Their edges
  have no producing episode and cannot be soundly backfilled (endpoint co-occurrence is not
  provenance, #404); they are treated as believed and reported as `legacy`
  (`knowledge_status.legacy_edge_count`). New nullable columns and the `DocSupersession` table are
  added on first start; existing rows are not rewritten. No storage migration: the storage version
  stays 47.
- **First start runs a one-time FTS index rebuild**, because lbug moved 0.21.1 → 0.21.2 and the #649
  marker records the exact lbug version. It is logged; a large graph starts slower that once. Later
  starts do not rebuild.

### Added

- **A new document can explicitly supersede an old one** (#707, ADR-0707). `knowledge_process_chunk`
  and `knowledge_add_episode` accept an optional `doc_id`; the new `knowledge_supersede_document`
  (write scope) records "A supersedes B, effective T" within a group. B's live episodes are
  superseded (`document` / `document_superseded`), ending belief at the recording instant (or at a
  future effective date), while the `belief` annotation reports `in_force` and a `supersession`
  (`corrected` vs `document_superseded`, with `in_force_until`) so a corrected fact and a replaced
  decision can be told apart. Rejected requests (same/unknown document, cycle, conflict) leave
  nothing behind. `valid_at` / `invalid_at` are never written. Graphs written earlier have no
  `doc_id`; re-ingest them.
- **Corrections end belief without deleting evidence** (#705, ADR-0705). Resubmitting a `chunk_id` to
  `knowledge_process_chunk` supersedes that chunk's earlier episodes in the same group once the new
  ingest has succeeded; `superseded_at` / `superseded_by` / `superseded_by_kind` /
  `supersession_reason` are recorded on the episode, in the WAL, and survive rebuild, recovery,
  checkpoint restore and dump compaction. `valid_at` / `invalid_at` are never written.
  Multi-unit chunks use `supersede: false` and `same_revision_episode_uuids`.
- **`knowledge_mark_chunk_removed`** (write scope): records that a chunk no longer exists, superseding
  its episodes with reason `chunk_removed`. `knowledge_delete_chunk_episode` keeps its
  explicit-deletion contract.
- **Edge provenance**: each extracted edge records its producing episode in `episodes`; edges with no
  producing episode carry a `warrant` (`assertion`, `cross_group`); extracted edges record whether
  `valid_at` came from the text or defaulted to `reference_time` (`valid_at_source`).
- **`believed_only` and `as_of`** on `knowledge_find_relationships`, `list_relationships`,
  `get_entity_neighbors`, `get_edges_by_group` and `get_edges_by_uuids`; opted-in reads add a `belief`
  object per edge. Default reads are unchanged.
- `knowledge_status.legacy_edge_count`.
- **`knowledge_get_correction_changes {episode_uuid}`** and **`knowledge_get_affected_work {edge_uuid}`**
  (#706, ADR-0706; MCP `read` scope): for a superseded episode, the facts it supported
  versus the facts its replacement supports; for a dropped fact, the episodes ingested inside its belief
  interval that mention either endpoint entity. Affected work is labelled `basis: entity_overlap`
  (candidates, not dependents) and non-closed intervals (`open`, `no_record`, `not_defined`) are named
  rather than returned as an empty list. Both are read-only and additive.
- **`LCG_EXTRACTION_API_KEY`** (#573, thanks @sedmondson): an optional key sent as a
  bearer token in the `Authorization` header on the HTTP extraction transport, for authenticated
  OpenAI-compatible proxies. Unset sends no header; never applies to `--extractor-uds`.
- The MCP registry is now 50 tools standalone (46 in 0.17.0): `knowledge_mark_chunk_removed`,
  `knowledge_supersede_document`, `knowledge_get_correction_changes`, `knowledge_get_affected_work`.

### Changed

- `knowledge_assert_relationship` never overwrites an extracted edge's `fact` (#405); it creates a
  separate edge with the `assertion` warrant.
- `Episodic.entity_edges` is documented as holding entity UUIDs, not edge provenance.
- **lbug 0.21.1 → 0.21.2** (#701, supersedes #693). Takes upstream's scan-correctness fix
  (`NodeGroup::scan` ran past a sub-node-group morsel's end) and buffer-manager race fix. Storage
  version stays 47.
- **Extension pins re-recorded** (#717, fixes #709). Upstream briefly served 0.22-built extensions
  from the `v0.21.0` path (LadybugDB/ladybug#1390) and then restored it from a fresh 0.21.2 build
  (#1403), so the bytes changed: `fts` on all four platforms and `vector` on Windows. The pin check
  (ADR-0593) failed release builds on the mismatch, as designed; the new bytes were verified to
  load and to create and query FTS and vector indexes before re-pinning. Still the `v0.21.0` path.
- **Release builds prefetch and cache the pinned prebuilt liblbug** (#700, #690), so one failed
  download no longer fails a release.
- Dependency updates, including `rustls` 0.23.46, the docs site's `vite` 8.3.5 and `undici` 8.12.3,
  and the Swift sidecar's `swift-transformers` 1.3.5.

### Fixed

- **Edge reads return `created_at`** (#722). `knowledge_list_relationships`,
  `get_edges_by_group`, `get_edges_by_uuids`, `get_entity_neighbors` and `find_relationships`
  returned `"created_at": ""` although the stored value was intact; the shared edge readers never
  selected the column. Read-only: no stored data was affected.

### Known issues

- **Windows: lbug's CHECKPOINT can silently corrupt some STRING and INT8/UINT8 data** (#719,
  LadybugDB/ladybug#1447). MSVC's vectorized `std::minmax_element` can return a wrong min/max for
  some byte arrays, so a column chunk is wrongly stored as a constant. It affects the prebuilt lbug
  0.21.2 that Windows builds link, so 0.17.x is affected too; macOS and Linux are not. The fix needs
  an upstream release; #719 tracks it.

## [0.17.0] - 2026-10-04

Full detail: [docs/releases/0.17.0.md](docs/releases/0.17.0.md).

### Upgrading

- **First start runs two one-time steps:** the `ingested_at` schema addition and backfill below, and an
  FTS index rebuild, because lbug moved 0.21.0 → 0.21.1 and the #649 marker records the exact lbug
  version. Both are logged; a large graph starts slower that once. Later starts do neither.

- **Existing graphs get an `ingested_at` backfill on first start** (#673, ADR-0673): from the `ts` of
  the WAL entry that created each record where the WAL still has one, otherwise from `created_at`.
  The `created_at` fallback is approximate (for pre-existing records it was the event time).

### Added

- **`ingested_at` on episodes, entities and edges** (#673, ADR-0673): the service-clock time the
  record was first written, kept separately from the caller-supplied event time (`reference_time` →
  `valid_at` / `created_at`). Never caller-supplied, set once, preserved across WAL rebuild, recovery,
  checkpoint restore and dump compaction. Returned on every episode/entity/relationship read and
  accepted in the `fields` projection of `knowledge_get_episodes` and `knowledge_list_entities`.
  Additive only; `created_at` / `valid_at` and all ordering are unchanged.

### Changed

- **lbug 0.21.0 → 0.21.1** (#676). Extensions unchanged (still the `v0.21.0` path, same pinned bytes);
  storage version stays 47.
- **MCP library `rmcp` 2.2 → 3.5** (#680). The MCP tool surface is unchanged.
- **Moved to the `liminisapp` org**: repository `liminisapp/liminis-context-graph`, docs at
  https://docs.liminis.app/liminis-context-graph/ (#682). Old URLs redirect.
- Dependency updates, including `quinn-proto` 0.11.19 (security advisory), `sha2` 0.11 and the docs
  site's Astro 7.

## [0.16.4] - 2026-10-02

Full detail: [docs/releases/0.16.4.md](docs/releases/0.16.4.md).

### Upgrading

- **Re-ingest graphs built by extraction on 0.16.3 or earlier** to remove endpoints already
  re-pointed onto the wrong entity and stored self-loops (#666); they are not repaired in place.

- **`knowledge_get_episodes` with no `group_id`/`group_ids` now returns episodes from every group**,
  not just `liminis` (#667, fixes #648). Pass `group_ids: ["liminis"]` (or `group_id`) to keep the
  old scope. `group_ids` is now honoured (it was silently ignored); `group_id` remains an alias.

### Added

- **Paging, projection and prefix filters on the two bulk reads** (#667, ADR-0667):
  `knowledge_get_episodes` and `knowledge_list_entities` accept `cursor` (send `""` to start; follow
  `next_cursor` until `null`), `fields` (return only the named keys; embeddings are never returned)
  and `name_prefix` (case-insensitive for entities). Absent all three, responses are unchanged.
- `knowledge_status.wal` carries `scope`, `default_group` and `see: "wal_groups"` when a WAL root is
  configured, so `exists: false` for a default group with no stream no longer reads as an error.

### Changed

- `knowledge_get_episodes` orders ties on `created_at` by `uuid` (descending) so paging is
  deterministic. Previously the order within a tie was arbitrary.

### Fixed

- **An edge endpoint that exactly matches a stored entity is no longer re-pointed onto a similar
  entity of the current chunk** (#666, remainder of #645, ADR-0666). Salvage now runs only for
  names with no exact stored match.
- **Edges whose two endpoints resolve to the same entity are dropped, not stored as self-loops**
  (#666). New additive `edges_dropped_self_loop` field on `knowledge_process_chunk`.
- **Extraction no longer merges distinct short all-caps codes** such as `ACDS` / `ACDM` (#666).
  **Behaviour change:** the identifier veto now also fires on mutually exclusive 2–6 letter
  upper-case tokens; acronym/expansion aliases still merge.
- Identity-kind (`identity: true`) fuzzy matching is intentionally unchanged; see ADR-0666.

## [0.16.3] - 2026-10-01

Full detail: [docs/releases/0.16.3.md](docs/releases/0.16.3.md).

### Upgrading

- **The first start rebuilds the three FTS indexes once** (logged; time proportional to corpus size).
  Nothing else to do. Pinned to 0.16.0–0.16.2? See the release notes for the manual workaround.
- **Re-ingest if your graph was built with ≤ 0.16.2 extraction.** Entities wrongly merged by the old
  dedup (e.g. `ADR 2018` = `ADR 2019`) and their concatenated summaries are not repaired in place.
- **`LCG_DEDUP_ADAPTER_URL` is ignored** (deprecated; it configured a protocol nothing implemented).

### Fixed

- **Databases built by 0.15.x or earlier: non-ASCII FTS terms were undeletable and silently
  unsearchable** after the lbug 0.20 → 0.21 upgrade (#649, fixes #646, ADR-0649). Rebuilt once on
  first start; a residual "inconsistent" error rebuilds all three and retries once.
- **Extraction no longer merges entities that differ only by a number or identifier** (#650,
  ADR-0650). **Behaviour change:** `Python 3` / `Python`-style pairs no longer merge by embedding.
- **Merged entity summaries are consolidated, not concatenated, and `summary_embedding` is
  re-embedded on every merge** (#651, fixes #647, ADR-0651). Uses the configured extractor; capped
  at 600 characters (bounded fallback without one); WAL replay never calls the LLM.
- CI no longer recompiles the workspace in the `test` job (~9 min per run; #657).

### Added

- **`LCG_DEDUP_LLM` now works** (#652, ADR-0652): opt-in LLM-verified dedup using the configured
  extractor, batched per chunk; any failure means "not a duplicate". `knowledge_status` reports
  `dedup_mode`; `knowledge_process_chunk` returns `dedup_paths` counts.

### Changed

- `LCG_DEDUP_LLM` values `0`/`false`/`off`/`no`/empty now mean off (previously any value enabled it).

## [0.16.2] - 2026-09-30

Full detail: [docs/releases/0.16.2.md](docs/releases/0.16.2.md).

### Added

- **Assert-only ontology types: `extract: false`** ([ADR-0637](docs/adr/0637-extract-false-assert-only-types.md),
  #637, implements #636). An entity or relation type marked `extract: false` is omitted from the
  extraction prompts and never accepted from the extractor — a stray extracted label is
  reclassified to `Unclassified` / `UNCLASSIFIED` (original label kept) in both strict and open
  mode and never receives the type's identity `kind` — while staying fully declared for
  `knowledge_assert_*`, the identity set and its `-32003` guard, ancestry and drift. Reprocess and
  canonicalize never retype into one. Defaults to `true`; an ontology without the flag renders
  identical prompts and hashes identically. See
  [docs/ontology.md](docs/ontology.md#assert-only-types-extract-false).

## [0.16.1] - 2026-09-30

Full detail: [docs/releases/0.16.1.md](docs/releases/0.16.1.md).

### Added

- **`knowledge_reload_ontology`** ([ADR-0627](docs/adr/0627-per-group-ontology-reload.md), #627,
  implements #611). An `admin`-scope IPC method and MCP tool that reloads **one group's** ontology
  without a service restart: it re-resolves the group through the normal precedence, honours the
  identity-set guard (a reload that would reinterpret existing entities is reported in
  `identity_refusal` and enforced as `-32003` on writes, and clears when the previous set is
  restored and reloaded), and returns `{group_id, previous_hash, new_hash, changed, drift,
  identity_refusal}`. An unchanged file is a no-op. Other groups and stored data are untouched.
  See [docs/ontology.md](docs/ontology.md#reloading-a-groups-ontology).
- **Relevance evidence and a similarity floor on `knowledge_find_entities` /
  `knowledge_find_relationships`** ([ADR-0629](docs/adr/0629-find-search-evidence-and-similarity-floor.md),
  #629, implements #613). Each result carries a `search` object — `rrf_score`, `text_match`,
  `bm25_score`, and per-path cosine similarities (`null` when that path didn't retrieve it) — and
  an optional `min_similarity` (clamped 0–1, no default) drops distant vector candidates before
  fusion; full-text hits stay eligible. Unset, results and order are unchanged.

### Fixed

- **`health_check` no longer blocks behind the write lock** ([ADR-0628](docs/adr/0628-health-check-busy-state.md),
  #628, reported in #612). While a write is pending or in progress — notably a long
  `knowledge_rebuild_from_wal` — it now answers immediately with `state: "busy"`,
  `ok: true`, `healthy: false` and an `activity` (`rebuilding` with `job_id` and `progress`, or
  `writing`), instead of queueing until the write finished. Supervisors with short probe timeouts
  no longer mistake a rebuilding daemon for a dead one and restart it mid-rebuild. The `healthy`
  and `degraded` responses are unchanged. Out-of-repo callers that treat any `ok: true` as ready
  should gate on `healthy` instead.
- The docs site now republishes automatically on release (#626); since 0.14.0 it had only been
  updated by manual dispatch.
- An episode whose extraction straddles an ontology reload no longer records its stale ontology
  hash in the group's drift sidecar or clears the reloaded group's drift.

## [0.16.0] - 2026-09-29

Full detail: [docs/releases/0.16.0.md](docs/releases/0.16.0.md).

### Upgrading

- **First start migrates entities (issue #615).** `Entity` gains a `kind` column and `lookup_key`
  becomes `group_id ␟ kind ␟ lower(name)`. A one-time backfill sets every existing entity to kind
  `Entity` and re-keys it (O(N), automatic). It also normalizes `labels` to put `Entity` first
  (e.g. `[Object, Entity]` → `[Entity, Object]`); the label set is unchanged. **Downgrade is
  unsupported:** a pre-#615 binary cannot replay a WAL written after this change (`lookup_key` is
  no longer written to the WAL).

### Added

- **Ontology-driven kind assignment** ([ADR-0616](docs/adr/0616-ontology-driven-kind-assignment.md),
  #616, follows #615). An entity type marked `identity: true` in the ontology is assigned as the
  `kind` of entities extracted with that primary type, so `Person "Aurora"` and `Technology
  "Aurora"` stay distinct; unflagged types (and every existing ontology) merge by name exactly as
  before. Per group, the identity-bearing set is recorded in `.lcg/identity-set/<group>.json`, and
  a change that would reinterpret existing entities (flag added or removed for a type the group
  already holds) is refused for that group's `knowledge_add_episode` with JSON-RPC `-32003` —
  restore the set or re-ingest from source. `knowledge_reprocess_entity_types` never changes kind
  and reports `kind_disagreements`; `knowledge_status` gains `group_identity_refusals`.
  Edge endpoints whose name is ambiguous across kinds are dropped rather than guessed.
- **Kind-scoped entity identity** ([ADR-0615](docs/adr/0615-kind-scoped-entity-identity.md), #615,
  implements #614). Same-named entities of different kinds now coexist instead of the second
  `knowledge_assert_entity` overwriting the first. `knowledge_assert_entity` takes `kind`
  (omitted ⇒ default kind `Entity` only — writes are scoped); `knowledge_assert_relationship` takes
  `source_kind`/`target_kind`; new read tool `knowledge_resolve_entity`; `kind` filter on
  `knowledge_find_entities`/`knowledge_list_entities`; `kind` on `knowledge_merge_entities`;
  `source_kind`/`target_kind` (stored as pointer `endpoint_kind`) on
  `knowledge_add_cross_group_edge`. A name-only resolution matching several kinds fails with
  JSON-RPC `-32002` and a candidate list. Merges never cross kinds. Every entity node now carries
  `kind` (additive).

### Changed

- **lbug 0.20.3 → 0.21.0, with version-matched `v0.21.0` extensions** (#619). Upstream's 2026-09-29
  republish of the `v0.20.0` extensions left 0.20.3 with no safe Windows fts pairing (see ADR-0593
  addendum). 0.21.0 extensions are published per-version and pinned in `LBUG_EXTENSION_HASHES`.
  Storage version stays 47: **no database migration.**
- Release builds verify the staged lbug extension bytes against pinned sha256 (#593); Windows CI
  now creates and queries vector/FTS indexes rather than only loading the extensions (#587).

- `lookup_key` is a derived value: stripped from WAL records on write, recomputed on replay; a
  literal `lookup_key` in an older WAL is ignored. Old WALs replay as kind `Entity`.

## [0.15.0] - 2026-09-15

lbug 0.18.1 → 0.20.3. **One-way storage migration (42 → 47) — read Upgrading.** No API changes.
Full detail: [docs/releases/0.15.0.md](docs/releases/0.15.0.md).

### Upgrading

1. **One-way migration.** A database at storage version 42 — written by 0.18.1, which is
   everything 0.14.x shipped — opens directly under the new binary, with no export and the WAL
   untouched. The first checkpoint rewrites it to storage 47, **after which an older binary will
   not open it**. To roll back: stop the service, move `.lcg/db/` aside, start the old binary; it
   rebuilds from the WAL.
2. No API changes and no other manual step.

### Changed

- **lbug 0.18.1 → 0.20.3.** Picks up the fixes the 0.18.1 rollback deferred — `ladybug#845` (FTS
  heap corruption under concurrent scan/write, a path this service exercises live), `#837`,
  `#864`, `#894`, `#884` — and `ladybug#883`, a SIGSEGV in the cached-prepared-statement path,
  fixed outright in 0.20.3 rather than merely mitigated. Also forward-fixes a stale-row bug on the
  cached-plan fast path (`ladybug#877`/`#878`) that 0.18.1 does not appear to exhibit.
- **0.20.3 rather than 0.20.4**, because lbug 0.20.4 crashes on Windows in the published
  `vector`/`fts` extensions. Upstream publishes those per *minor*, and the `v0.20.0/win_amd64`
  files are 0.20.2-era builds — ABI-compatible with a 0.20.3 core, not a 0.20.4 one. Reported
  upstream as [`LadybugDB/ladybug#971`](https://github.com/LadybugDB/ladybug/issues/971). Linux
  and macOS are unaffected by the choice.

## [0.14.3] - 2026-09-15

**Windows is now a supported platform**, and hybrid search returns results in ranked order rather
than insertion order. No migration; `lbug` stays pinned at 0.18.1.

### Added

- **Windows (x64) support.** `lcg-service` builds and runs on Windows, using a **named-pipe** IPC
  transport in place of the Unix domain socket. Every pipe instance carries a protected DACL
  granting only the service's own user and SYSTEM (the default pipe DACL grants Everyone read),
  refuses remote clients, and claims its name with `FILE_FLAG_FIRST_PIPE_INSTANCE`. The service
  writes the pipe name to `.lcg/service.endpoint` so clients in other languages can discover it,
  and Windows console-control events drive clean shutdown. (#581, #582)
- **A published Windows artifact**, `x86_64-pc-windows-msvc`, installable via a new PowerShell
  installer or the `.zip`. OpenSSL is linked **statically** into the executable — a deliberate
  Windows-only exception to ADR-0550's dynamic posture, since an archive cannot carry DLLs for one
  target and no Windows package manager would patch a DLL we shipped. The two OpenSSL DLLs that
  lbug's own extensions import are bundled beside them and resolved at load time. Consequence: an
  OpenSSL CVE fix requires a new lcg release on Windows, where macOS and Linux pick it up from the
  system. See [ADR-0581](docs/adr/0581-windows-static-openssl.md). (#585, #586)

### Fixed

- **`find_entities` and `find_relationships` returned results in insertion order, not ranked
  order.** Both fetch rows with a `WHERE uuid IN` lookup carrying no `ORDER BY`, so the RRF-fused
  ranking computed immediately beforehand was discarded — every hybrid search returned the correct
  top-k *set* in an arbitrary order. Rows now follow the fused ranking. (#584)
- **Bundled lbug extensions were not found when lcg was launched through a symlink.** On macOS and
  Windows `current_exe()` reports the path the process was launched as, so a stable symlink into a
  versioned install resolved the bundle against the link's directory, missed the `.lbdb` tree beside
  the real binary, and silently fell back to downloading from the CDN — voiding 0.14.2's offline
  guarantee with no error. The executable path is now canonicalized. (#583)

### Windows notes

- **Requires the Microsoft Visual C++ Redistributable (x64, 2015–2022).** It is not bundled and is
  present on most machines; without it the executable fails to start with a loader error.
- **Verified on Windows 11 x64.** Windows 10 and Windows ARM are untested; no Windows ARM build is
  published.
- **Downstream clients must read `.lcg/service.endpoint`** to locate the pipe. `orac` does; the
  Liminis app and `liminis-framework` do not yet.
- **`lbug` stays at 0.18.1.** The published Windows `vector` and `fts` extensions for the entire
  lbug 0.20.x line crash the process — a regression from 0.19.0, reproducible with LadybugDB's own
  CLI and unrelated to lcg. The lbug upgrade is deferred until that is fixed upstream, so all four
  platforms can move together. See [docs/releases/0.14.3.md](docs/releases/0.14.3.md).

## [0.14.2] - 2026-09-10

A maintenance release: the MCP front-end no longer hard-fails when the daemon is down, and a new
admin operation reclaims the dead weight a pre-0.14 WAL is still carrying. No migration, no API
changes.

### Added

- **`knowledge_strip_wal_embeddings {group_id, dry_run}`** reclaims the space a WAL written before
  0.14.0 still carries. 0.14.0 stopped *writing* embedding vectors to the WAL and made replay
  ignore any it finds, but left existing WALs untouched — on the reference corpus those vectors
  were **89.9% of WAL bytes**, parsed and discarded on every replay, rebuild and hydration. This
  rewrites each qualifying `.jsonl` in place to drop `params` entries keyed by an embedding column,
  leaving every other field, record ordering and sequence number alone. Because replay never reads
  a stored vector, it cannot change what a rebuild produces. Idempotent (a re-run is a zero-I/O
  no-op), crash-safe per file (tmp-then-atomic-rename), and `dry_run` reports what would change
  without touching anything. `admin` scope. See
  [ADR-0577](docs/adr/0577-strip-wal-embeddings.md) (#577).
- **`--connect-eager`** restores the pre-0.14.2 startup behaviour for `--mcp-stdio --connect` —
  dial at startup and exit if the socket is unreachable — for operators relying on that as a
  health-check signal (#575).

### Fixed

- **`--mcp-stdio --connect` no longer hard-fails when the daemon socket is unreachable at launch.**
  `initialize` and `tools/list` now complete immediately from the compiled-in tool registry without
  dialling; the first `tools/call` dials lazily, and an unreachable daemon returns a tool result
  with `isError: true` naming the socket rather than exiting. A later call succeeds once the daemon
  comes up, and a daemon restart that rebinds the socket is transparently re-dialled — both without
  any client-side reconnect. Previously the client cached the failed attach for roughly 15 minutes,
  leaving the reader showing *disconnected* long after the cause was fixed, and a restart orphaned
  live connections until a manual `/mcp`. Reported from downstream MCP use (#574). `--scope`
  enforcement is unchanged. See
  [ADR-0575](docs/adr/0575-lazy-connect-for-attached-mcp-stdio.md) (#575).

### Internal

- Corrected a false claim in the 0.14.0 release notes that lbug 0.18.1 carries `ladybug#845`,
  `#837` and `#864`. Those landed in 0.20.x, after 0.18.1 shipped; the document had said both
  things in different sections. `ladybug#845` is FTS heap corruption on a path this project
  queries concurrently, so the error understated a known risk. Moving to 0.20.2 is tracked in
  #561 (#569).

## [0.14.1] - 2026-09-06

A maintenance release: startup no longer depends on a third-party CDN, and two unbounded-wait
defects on the embedder path are fixed. No migration, no API changes.

### Added

- Bundled lbug vector/fts extensions: the release archive now ships the extension binaries for
  its target platform, so `Db::open` never needs to download them from
  `extension.ladybugdb.com` at startup — a fresh install on an air-gapped or
  egress-restricted host now works with zero prior cache and zero network access. Falls back
  to today's download-on-demand behavior when no bundle is found (e.g. running from source).
  `LCG_LBUG_HOME` lets an operator redirect resolution to a directory of their own. See the
  README's "Offline / air-gapped startup" section and
  [ADR-0559](docs/adr/0559-bundle-lbug-extensions.md) (#559).

### Fixed

- The UDS embedder transport had no timeout. `LCG_EMBEDDING_TIMEOUT_MS` (whole-request) and
  `LCG_EMBEDDING_CONNECT_TIMEOUT_MS` (acquiring a pooled connection) now bound it, with the same
  defaults and validation the HTTP transport already used. This is the unbounded hang #510 fixed
  for HTTP, still present on the **default** transport: a hung or unresponsive sidecar could
  stall an embed call indefinitely. See
  [ADR-0541](docs/adr/0541-uds-embedder-transport-timeouts.md) (#541).
- `state.write_lock` is no longer held across the embedder round trip. `knowledge_assert_entity`
  and `knowledge_assert_relationship` now resolve-and-update under the lock, release it for the
  embed, then re-acquire and re-resolve before inserting — falling back to the update path if a
  concurrent writer won the race. Unrelated writes are no longer serialized behind a slow
  embedder. See [ADR-0543](docs/adr/0543-narrow-write-lock-around-embedder-round-trip.md) (#543).

### Internal

- Closed a TOCTOU port race in `embedder_degraded_mcp.rs`'s test helpers that had caused a flaky
  `AddrInUse` failure, and made a lost race in the delayed-bind stub fail loudly rather than
  masquerading as an embedder-unreachable product failure (#560).
- The release runbook now requires the two sidecar-gated tests to be run and their figures
  recorded before a release — they skip silently when no sidecar is present, so a green board
  never proved they ran (#531, #566).

## [0.14.0] - 2026-09-02

lbug 0.17.0 → 0.18.1, the entity-name lookup moved from process memory to a database-native ART
index, embedder API keys, and structured metadata on episodes. **One-way database migration and one
breaking API change — read Upgrading.** Full detail: [docs/releases/0.14.0.md](docs/releases/0.14.0.md).

### Upgrading

1. **One-way migration.** A 0.13.x database (storage 41) opens directly — no export, WAL untouched.
   The first checkpoint rewrites it to storage 42, after which an older binary will not open it.
   Roll back by stopping the service, moving `.lcg/db/` aside, and starting the old binary; it
   rebuilds from the WAL.
2. **First start blocks on a large graph** while the new `Entity.lookup_key` ART index is built by a
   one-shot scan of every entity.
3. **Run `knowledge_backfill_summary_embeddings`** after upgrading, or summary semantic search
   returns nothing useful — existing entities are zero-filled at migration.
4. **BREAKING: `facts` is now `edges`** on `knowledge_find_relationships` and
   `knowledge_list_relationships`. A client still reading `facts` gets a silently empty list, not an
   error.

### Added

- Structured metadata on episodes: `attributes` on `knowledge_process_chunk`/`knowledge_add_episode`,
  returned by `knowledge_get_episodes`/`knowledge_search_passages` (#528)
- Embedder API-key support, so hosted providers work (#497, #509)
- Semantically searchable entity summaries (#470)
- Per-group ontology drift in `knowledge_status` (#451)
- MCP client configuration recipes for the embedder (#498)
- Docs site published from release tags (#477)

### Changed

- `NameIndex` replaced by a database-native ART index on `Entity.lookup_key` (#221)
- Embedding vectors no longer written to the WAL — they were 89.9% of WAL bytes (#526, #440)
- Embedding calls batched across ingest and WAL replay (#445, #486)
- **BREAKING:** relationship lists returned under `edges`, not `facts` (#524)
- lbug 0.17.0 → 0.18.1, which is what enables the ART index above (`ladybug#582`). 0.19.x/0.20.x
  were evaluated and rejected: 0.20.1 deadlocks under concurrent use (`ladybug#911`) and 0.20.2 ships
  no working extensions (`ladybug#903`). (#398, #529, #556, superseding #190/#220)

### Fixed

- Embedder HTTP request/connect timeouts, so a hung embedder cannot hold the write lock (#510)
- Bounded startup retry, and degraded start for `--mcp-stdio` instead of exiting (#499)
- Assert handlers no longer embed before checking existence (#444)
- Legacy WAL migration files its stream under the right group (#467)
- WAL rebuild reports its own backfill outcome separately (#491)
- Ontology drift clears are no longer overwritten by a stale insert (#495)
- Cross-group episode deletes attributed to the right WAL stream (#402)
- OpenSSL 3 is now required at runtime: `brew install openssl@3` (macOS), `apt install libssl3` (Linux)
- Forward-ported from 0.13.4: #410 and #451 (#494)

### Internal

- Cassette coverage for embedder API-key leaks (#509); Swift fixtures ship `weight.bin` (#518)

## [0.13.4] - 2026-08-24

A patch release on the 0.13 maintenance line, extending drift detection to cover the per-group
ontologies 0.13.3 introduced, and correcting a piece of public API documentation that claimed a
guarantee the code never made.

### Added

- **Ontology drift is now detected per group, not just workspace-wide.** 0.13.3 added per-group
  ontologies (`.lcg/ontology/<encoded_group_id>.yaml`, #446) but deliberately left drift detection
  workspace-scoped — ADR-0446 recorded this as a known v1 limitation, meaning a group governed only
  by its own ontology file got **no drift warning at all** when that file changed across a restart.
  Drift exists to catch one hazard: the ontology changed while the database still holds data
  ingested under the previous vocabulary. Per-group ontologies reintroduced that hazard without
  the corresponding alarm. Each group's ontology is now hashed against its own sidecar record and
  compared on first use, warning and recommending Recreate + re-ingest exactly as the
  workspace-wide check does. (#451)
- **`knowledge_status` reports a `group_ontology_drift` breakdown.** An array of
  `{group_id, drifted, drift_summary}`, one entry per group this process has resolved an ontology
  for. Drift is computed lazily on a group's first use, so a group this process has not touched is
  **absent from the array** rather than reported with `drifted: false` — "not yet computed" is
  deliberately distinguishable from "not drifted", so the field is never a false all-clear. The
  existing workspace-wide ontology and drift fields are unchanged. (#451)

### Fixed

- **Edge `episode_uuids` no longer documented as provenance.** The field's name and its MCP tool
  descriptions implied the episodes listed on a relationship edge were the evidence that produced
  that fact. They are not: `get_episode_info_for_entities` returns every episode mentioning
  **either** endpoint entity, deduplicated, regardless of whether it had anything to do with
  asserting the relationship — ADR-0012's deliberate either-endpoint semantics, accurately
  described in the function's own doc comment but never surfaced to callers. For a well-connected
  entity that can be most of the corpus. Consumers treating the field as evidence were drawing
  conclusions the data does not support.

  The behaviour is unchanged and intentional; the documentation now matches it. Tool descriptions
  for `knowledge_list_relationships` and `knowledge_get_entity_neighbors` state the either-endpoint
  co-occurrence semantics explicitly. Three further read paths —
  `knowledge_find_relationships`, `knowledge_get_edges_by_group` and `knowledge_get_edges_by_uuids`
  — never populate the field at all and now say so, rather than leaving callers to infer meaning
  from an empty array. A registry test asserts these descriptions stay accurate. (#410)

### Internal

- CI's `push` trigger now covers `maint/**`, so maintenance branches get the same post-merge signal
  `main` has. Fabrik's merge train is main-only (it pins `DefaultBaseBranch()`), so release-line
  fixes routed to a maintenance branch via `base:<branch>` are hand-landed and previously produced
  no post-merge run. GitHub runs a workflow from the pushed branch's own tree, so this line has to
  exist on each maintenance branch independently — adding it to `main` alone does not make it fire.
  (#484)

## [0.13.3] - 2026-08-22

A patch release closing the upgrade-path regression 0.13.2 introduced, scoping the last two
ontology-driven maintenance operations to a single group, and adding per-group ontologies. The group
boundary work that began in 0.13.0 is now consistent across reads, writes, deletes and maintenance:
**an operation names the group it acts on, and touches nothing else.**

### Fixed

- **`migrate_wal_root_if_needed` now stamps a generation for the legacy flat WAL it migrates.** A
  legacy flat WAL (`.lcg/wal/*.jsonl`, pre-0.13.0) predates generation identity (#387) entirely,
  and migration now *assumes* it is locally owned (an assumption, not a proof — see #431's
  Assumptions section), minting one for the destination group as part of the same relocation —
  the same act `WalWriter::new` performs for any other stream
  created with no prior content. This closes the gap without weakening #414's refusal for any
  other reason a stream might arrive with no generation (e.g. a publish step that dropped the
  dot-namespace): the new call is scoped strictly to the exact directory this migration just
  relocated content into, never a general sweep over every group. `knowledge_status` now reports
  a non-null `generation` and `generation_status: "known"` for a freshly migrated group. See
  [ADR-0414](docs/adr/0414-wal-generation-unknown-refuses-replay.md)'s amendment note. (#431)
- **`knowledge_rebuild_from_wal`'s unknown-generation refusal message now names both possible
  remedies.** The two situations that produce this refusal — a received stream whose sidecar was
  stripped, and a workspace migrated by a binary older than this fix — are indistinguishable on
  disk, so the message can no longer assume which one applies. It now states both: republish the
  stream's full directory if it came from a publisher, or hand-create `.wal-generation.json` for a
  local workspace with no publisher. (#431)
- **`knowledge_canonicalize_relations` and `knowledge_backfill_relation_types` now require a
  `group_id` and are fully group-scoped.** Both previously selected `RelatesToNode_` candidates
  database-wide with no group filter and flushed every mutation to the default group's WAL
  stream, regardless of which group's data they actually touched. On a multi-group workspace, the
  *correct, intended* use of either operation — canonicalizing the one group a node owns — rewrote
  every co-resident group's edges as a side effect and misattributed the resulting mutations to
  the default group's stream. This is the same failure class as #368/#406 (cross-group mutation)
  and #385 (WAL misattribution), previously left as a documented exception for these two
  operations. `group_id` is now required from the outset — omitted, `null`, or empty is rejected
  rather than falling back to a database-wide rewrite or the default group. No known deployment
  invoked either operation before this fix, so the required parameter breaks no existing caller.
  See ADR-0378's FR-004 section and ADR-0385's Context section, both amended by this issue. (#447)

- **The legacy `.graphiti` → `.lcg` workspace migration now honours `LCG_WAL_DIR` /
  `GRAPHITI_WAL_DIR`.** It always moved `.graphiti/wal` to a hardcoded `.lcg/wal`, so a workspace
  configured with a custom WAL root had its legacy content land somewhere the service would never
  read — the WAL was intact on disk and invisible to the process. The move now targets the resolved
  WAL root, handles a destination on a different filesystem (a custom root often is), and merges into
  a root that already has content rather than failing. (#442)

### Changed

- **BREAKING: `group_id` is now a required, non-empty parameter on
  `knowledge_canonicalize_relations` and `knowledge_backfill_relation_types`, on both the MCP and
  IPC surfaces.** The MCP tool schemas for both methods move `group_id` from optional into
  `required`. A caller that previously omitted `group_id` (absent, `null`, or empty) got a
  successful — and, per the `### Fixed` entry above, cross-group — rewrite; it now receives an
  error naming the missing parameter instead, and no rows are read or written. The remedy is to
  pass the caller's own group explicitly; there is no default to fall back to, because a silent
  default (the default group) is the defect this release fixes. Unlike #406's equivalent change,
  no known deployment invokes either operation today, so this breaks no existing caller in
  practice — see the issue's Release timing discussion. (#447)

### Added

- **Per-group ontology support.** A `group_id` can now have its own extraction/validation
  vocabulary, independent of every other co-resident group in the same workspace. Place a
  group-specific ontology at `{workspace}/.lcg/ontology/<group_id>.yaml` (using the existing
  ontology YAML format); a `group_id` unsafe as a bare filesystem path component is
  percent-encoded with the same bijective scheme already used for per-group WAL directory names.
  A group with no per-group file falls back to the existing workspace-wide `.lcg/ontology.yaml`,
  exactly as before this feature — a workspace that hasn't adopted per-group ontologies behaves
  identically to pre-0.14.0. The resolved per-group ontology governs, for that group only,
  extraction guidance, `mode: strict` validation, canonicalization, and reprocessing
  (`knowledge_reprocess_entity_types`, `knowledge_reprocess_relation_types`). A malformed or
  unreadable per-group file falls back to the workspace-wide ontology when one exists, or to no
  ontology otherwise (logged either way), rather than failing the group's extraction outright.
  Direct-assert
  (`knowledge_assert_entity`/`knowledge_assert_relationship`) is unaffected, as before. When a
  group's stream is published, the ontology that guided its extraction now travels alongside it
  as `.wal-ontology.json` — a new, purely informational addition to the publish contract (see
  [Operations](docs/operations.md)): a consumer can inspect it as documentation, but it is never
  applied to the consumer's own extraction, validation, canonicalization, or reprocessing, and its
  absence never affects replay or correctness. See [Ontology](docs/ontology.md#per-group-ontologies)
  for the full resolution/fallback contract. (#446)
- **`knowledge_status` reports a new `hydration_status` field**, alongside the existing
  `applied_seq`/`max_seq` values, in both the flat `wal` object and every `wal_groups[*]` entry:
  `"hydrated"` (the database is caught up with its WAL), `"wal_ahead"` (the WAL holds content the
  database has not applied — e.g. a wiped or fresh database beside a populated WAL directory), or
  `"not_applicable"` (the group has no WAL content at all). Previously, a genuinely empty group and
  a group whose WAL was simply ahead of the DB were indistinguishable unless a caller manually
  compared `applied_seq` against `max_seq` itself. Purely additive — `applied_seq`/`max_seq` are
  unchanged, and `health_check`'s `healthy`/`degraded` determination is unaffected. (#456)

### Internal

- **The required CI test gate could not fail.** The `test` job piped `cargo test` through `tee`
  without `pipefail`, so the pipeline reported `tee`'s status and a failing suite still went green.
  (#430)
- **Four tests that had been failing behind that masked gate were fixed** once it started reporting
  honestly — stale fixtures and drifted assertions, not new breakage. (#429)
- **Startup migration ordering is documented and regression-tested.** The `.graphiti` → `.lcg` move
  must precede the per-group WAL relocation, or a `.graphiti`-era workspace leaves its WAL files
  loose and invisible. The ordering was already correct via the call graph — it was diagnosed as
  broken from textual line order — so this hardens an implicit dependency with explicit
  preconditions and un-quarantines the regression test #430 had parked. (#437)
- **Socket-connectability is documented as *not* a readiness signal.** The socket binds before the
  database opens, deliberately, so recovery IPC stays reachable in degraded mode (ADR-0009); the
  correct signal is a `health_check` round-trip reporting `healthy`, which cannot be true until
  after migration. (#436)
- **`wal_root_migration`'s legacy-upgrade acceptance test now runs in CI.** It drives the real
  74MB/12,481-seq fixture through migration and asserts parity with 0.13.1's rebuild, and had run
  only when invoked by hand — while five defects accumulated on the path it guards. (#460)
- **The real-corpus fixture's `group_id` now matches the WAL directory it migrates into.** It was
  captured under a non-default group while committed in the flat pre-0.13.0 layout, so its content
  and directory disagreed — a shape no deployment has, which was nonetheless read as a product
  defect. (#469)

## [0.13.2] - 2026-08-16

A patch release hardening the group boundary in both directions. Deletes could reach across every
group when a caller omitted `group_ids`; reads returned nothing at all in the same situation. Both
are fixed: **an omitted `group_ids` now means all groups on every read tool, and the two episode
deletion tools require an explicit scope instead of defaulting to one.** Ingest is unchanged — a
`knowledge_process_chunk` or `knowledge_add_episode` call that omits a group still writes to the
default group (`"liminis"`), exactly as before. Alongside that, WAL stream generation identity stops
failing open — a stream whose generation cannot be verified is refused rather than replayed
silently — and `knowledge_process_chunk` reports what it dropped instead of only how much.

### Fixed

- **`knowledge_delete_chunk_episode` and `knowledge_delete_by_source` now require an explicit
  group scope.** Both matched `Episodic` rows by `name` or `source_description`/prefix without
  any group predicate whenever `group_ids` was absent, `null`, or `[]`, so the subsequent
  `DETACH DELETE` removed every matching row across every group in the database — reachable on
  every call the liminis app makes, since it never sends `group_ids` on this path
  (`indexing-queue.ts`'s `unlink` handling issues one unscoped delete per chunk on an ordinary
  heading rename). This is the same failure class as #368 (a write in one group destroying
  another group's data), which 0.13.0 treated as release-blocking (see ADR-0368, ADR-0371,
  ADR-0385). Both methods now reject a missing/null/empty `group_ids` with an actionable error
  naming the parameter, and `Conn::remove_episodes_by_chunk_id`/`remove_episodes_by_source` take
  a mandatory (non-`Option`) group scope, so an unscoped, all-groups query is no longer
  representable at the data-access layer, not merely blocked in the handler above it. A valid
  scope that matches nothing still returns a successful `deleted_count: 0`, unchanged. (#406,
  folds in #403)
- **`knowledge_rebuild_from_wal` now refuses to replay a group whose current on-disk generation
  is unknown, once a position has already been recorded for it.** ADR-0387's reset detection
  compares a group's recorded WAL stream generation against what's currently on disk
  (`.wal-generation.json`) to tell a genuine producer-side reset apart from ordinary forward
  progress — but a stream whose generation was never recorded (missing or corrupt sidecar, most
  commonly because a publish step globbed `*.jsonl` and silently dropped the dot-namespace) made
  that comparison permanently inert: every real hydrated stream reported `generation: null`, and
  reset detection never once had a value to compare. The call now fails outright with an
  actionable error naming the group, rather than silently proceeding as an ordinary incremental
  replay with no trace that the safety check couldn't run. Applies uniformly to `dry_run: true`;
  no configuration flag, environment variable, or request parameter bypasses it. Scoped to the
  affected group only — a sibling group sharing the same WAL root with a known generation remains
  independently replayable. A group's first-ever encounter (no position recorded yet) is
  unaffected and still adopts an unknown generation exactly as before. See
  [ADR-0414](docs/adr/0414-wal-generation-unknown-refuses-replay.md). (#414)
- **Every MCP read tool now means the same thing by an omitted `group_ids`: all groups.**
  `knowledge_find_entities`, `knowledge_find_relationships`, `knowledge_get_nodes_by_group` and
  `knowledge_get_edges_by_group` resolved an omitted `group_ids` to the single default group
  (`"liminis"`), while `knowledge_search_passages`, `knowledge_list_entities`,
  `knowledge_list_relationships` and the other read paths resolved it to all groups. On a
  multi-group graph — the arrangement 0.13.0 exists to support — a reader following the documented
  "query them all together with no filter" contract got **zero** entities and relationships back,
  with no error to indicate why, while passage search over the same query returned results
  normally. The four divergent tools now match the majority behaviour, and
  `knowledge_get_nodes_by_group` / `knowledge_get_edges_by_group` drop the `"required"` constraint
  their schemas advertised but their handlers never enforced. `knowledge_delete_by_group` is
  deliberately unchanged: `group_ids` stays genuinely required there. Every affected tool's schema
  now states per-tool what an omitted value resolves to, replacing the previous
  "(or the default group, depending on the tool)" hedge. (#413)

### Changed

- **BREAKING: `group_ids` is now a required, non-empty parameter on `knowledge_delete_chunk_episode`
  and `knowledge_delete_by_source`, on both the MCP and IPC surfaces.** The MCP tool schemas for
  both methods move `group_ids` from optional into `required` and add `minItems: 1`. A caller
  that previously omitted `group_ids` (absent, `null`, or `[]`) got a successful — and, per the
  `### Fixed` entry above, potentially catastrophic — delete across every group; it now receives
  an error naming the missing parameter instead, and no rows are deleted. The remedy is to pass
  the caller's own group explicitly; there is no default to fall back to, because a silent
  default (e.g. `DEFAULT_GROUP_ID`) is the defect this release fixes. This is shipped in a patch
  release deliberately: the alternative is leaving active cross-group data loss reachable on
  `main`. (#406)

### Added

- **`knowledge_process_chunk` now warns on oversized `chunk_text`.** Extraction quality degrades
  well before any context-window or output-token limit is reached, so the response gains an
  additive `warning` field — `{"type": "chunk_text_oversized", "chunk_text_chars", "recommended_max_chars", "message"}`
  — whenever `chunk_text`'s character count exceeds an advisory threshold (default 8,000
  characters, configurable via `LCG_CHUNK_TEXT_ADVISORY_MAX_CHARS`; an invalid value falls back to
  the default and logs a warning to stderr). Every successful oversized call also emits a
  `chunk_text_oversized` telemetry event, so oversized ingestion is visible in aggregate across a
  telemetry stream, not just in a single call's response. This is visibility only: nothing is
  truncated, split or rejected, the call still succeeds above the threshold exactly as it did
  before, episode counts are unchanged, and no existing response or tool schema field becomes
  required. The `knowledge_process_chunk` MCP tool description, README, and `docs/configuration.md`
  now document the recommended maximum and that splitting oversized input is the caller's
  responsibility. (#407)
- **`knowledge_process_chunk` now reports per-edge detail behind `edges_dropped_unresolvable`.**
  The response gains an additive `dropped_edges` field: a list with one entry per edge counted in
  `edges_dropped_unresolvable`, in extraction order, each carrying that edge's extracted
  `source_name`, `target_name`, `relation_type`, and `fact`, plus `unresolved_endpoint`
  (`"source"`, `"target"`, or `"both"`) naming which endpoint(s) failed to resolve. Previously the
  count was the only signal a caller had — the specific fact and endpoint that caused a drop were
  unrecoverable once logged. `dropped_edges` is always present, an empty list when nothing was
  dropped; `edges_dropped_unresolvable`'s existing meaning is unchanged. (#411)
- **`knowledge_status` reports a new `generation_status` field**, alongside the existing
  `generation` value, in both the flat `wal` object and every `wal_groups[*]` entry:
  `"not_applicable"` (no WAL stream yet), `"unknown"` (a stream exists but its generation is
  currently unrecoverable), or `"known"`. Previously, "never hydrated" and "hydrated but
  generation unknown" both collapsed indistinguishably to `generation: null`. Purely additive —
  `generation` itself is unchanged. (#414)

### Documentation

- **Clarified what "publishing a WAL stream" means** in `docs/operations.md`: copying a group's
  stream directory means copying the entire directory, dot-namespace included (`cp -R`/`rsync -a`
  with no include-filter, or `git add -A`) — never a `*.jsonl`/`wal/*` glob, which silently drops
  every dotfile while appearing to publish the complete stream. Documents which dot-namespace
  entries are load-bearing (`.wal-generation.json`, MUST travel), a safely-omittable cache
  (`.wal-bounds.json`), or local-only state (`.checkpoints/`). (#414)

### Internal

- **The multi-stream end-to-end test covers four more compositions.** `mcp_multistream_e2e`
  (added in 0.13.1) grew from nine phases to fourteen, adding an upstream stream reset under a new
  generation (#387), a cross-group merge asserting on disk that a merge in one group writes only to
  its own stream (ADR-0371), ambiguous endpoint resolution — a `binding_state` the suite had never
  once produced — and a stream arriving with no `.wal-generation.json` at all, which is the
  condition that reached a real deployment undetected and motivated #414. The merge phase runs
  before the purge/restore sequence so cross-group pointers start `bound` by construction rather
  than by accident. Still in the default `cargo test --release` pass, no network, corpus, or LLM.
  (#400)

## [0.13.1] - 2026-08-15

A patch release closing an integrity gap in 0.13.0's layered-graph model: a cross-group pointer
left broken by an earlier operation could not be repaired through the public API.

### Fixed

- **`knowledge_rebind_pointers` now repairs pointers it had recorded as broken.** Its staleness
  gate compared only WAL positions, so a pointer whose recorded `binding_state` was `unbound` or
  `ambiguous` was skipped whenever the source group's applied position happened to look unchanged
  — the tool declined to repair a fact it had written itself, and reported `checked: 0` as though
  there were nothing to do. This is reachable through a documented flow: purge a group (#361), then
  restore it to a checkpoint-bounded position (#365) matching where the pointers into it were
  originally bound. Every layer graph pointing into that group stayed permanently broken with no
  public repair. The gate now skips a pointer only when it is currently `bound` *and* its position
  looks fresh; `unbound`/`ambiguous` pointers are always re-resolved. The position-based
  optimisation is unchanged for pointers that are already correct, so a repeat call with no
  intervening change remains a no-op. (#392,
  [ADR-0392](docs/adr/0392-rebind-pointers-staleness-gate-binding-state.md))

### Changed

- **`knowledge_rebind_pointers` responses gain a `staleness_skipped` count**, distinguishing
  "examined and already correct" from "not examined because it looked fresh". A `checked: 0`
  result is no longer ambiguous about whether anything was actually looked at. Additive only —
  no existing field changes meaning. (#392)

### Added

- **An end-to-end multi-stream integration test** (`crates/service/tests/mcp_multistream_e2e.rs`),
  running in the default suite in a few seconds with no LLM, corpus or network. It drives a live
  MCP process across three groups — two sources and a layer graph — and asserts on the on-disk WAL
  layout as well as API responses, spanning per-group streams, positions, mutation attribution,
  checkpoints, group purge, cross-group pointers and rebind in one composition. It found the defect
  above, along with #383 and #385 during 0.13.0. (#394)

## [0.13.0] - 2026-08-13

A minor release making the graph genuinely multi-tenant. Groups become a real isolation boundary
rather than a filter applied by convention: each group gets its own WAL stream, merges can no
longer reach across groups, and cross-group references are expressed as resolvable pointers
instead of edges that silently break. Alongside that, the WAL gains the primitives needed to
treat it as a backup you can restore *from* — a replay upper bound, named recovery positions, and
a generation identity that lets a consumer tell an advance from a reset.

### Added

- **One WAL directory per group.** A group's mutations are written to its own WAL stream rather
  than a single shared log, so a consumer can hydrate, replay, or discard one group without
  touching another. This is the structural change the rest of the group work depends on.
  (#378, [ADR-0378](docs/adr/0378-multi-stream-wal-per-group-directory.md))
- **Generation identity on WAL streams.** A stream now carries an identity that distinguishes a
  forward advance from a reset, so a consumer can no longer mistake a rebuilt stream for an
  extension of the one it already replayed — previously indistinguishable, and silently corrupting
  for an incremental consumer. (#387, [ADR-0387](docs/adr/0387-wal-stream-generation-identity.md))
- **`knowledge_delete_by_group`** — a group-scoped purge that removes entities and edges, not just
  episodes. The pre-existing episode-deletion paths only `DETACH DELETE` the `Episodic` node,
  leaving the entity and edge data they created behind, so a graph could report zero episodes while
  still holding real content. (#361, [ADR-0361](docs/adr/0361-group-scoped-purge.md))
- **`knowledge_wal_mark_create` / `_list` / `_delete`** — named, retained WAL positions ("this
  graph was known-good here"), stored in a `.checkpoints/` subdirectory of the WAL directory
  rather than in the database, so they survive exactly the database loss they exist to recover
  from. `_list` reports whether each position is still reachable given the WAL content on disk.
  (#365, [ADR-0365](docs/adr/0365-wal-checkpoints-directory-per-name-store.md))
- **A `to_seq` upper bound on `knowledge_rebuild_from_wal`.** Replay previously accepted only a
  lower bound and always ran to the end of the WAL, so a bad mutation — itself recorded in the WAL
  — was replayed back on every restore. A bounded rebuild can now stop before it. Note this is not
  durable: entries beyond `to_seq` remain on disk unapplied, and a later unbounded rebuild will
  reapply them. (#362)
- **`knowledge_add_cross_group_edge` and `knowledge_rebind_pointers`** — cross-group references
  expressed as resolvable semantic pointers rather than raw edges. This supports a hub topology:
  N independently-hydrated source groups living in one database, with a separate *layer graph*
  carrying its own `group_id` whose edges connect entities across two source groups. A pointer
  survives its target group being re-ingested or re-canonicalised, where a raw edge would dangle.
  (#369, [ADR-0369](docs/adr/0369-resolvable-cross-group-pointers.md))
- **`knowledge_assert_entity` and `knowledge_assert_relationship`** — a direct assertion API for
  writing graph content without going through episode extraction.
  (#379, [ADR-0379](docs/adr/0379-direct-assertion-conventions.md))
- **A cached WAL seq-bounds manifest**, so establishing a stream's minimum and maximum sequence no
  longer requires scanning every file in the WAL directory — the operation sits behind reachability
  checks and status calls at deployments with tens of thousands of WAL files.
  (#375, [ADR-0375](docs/adr/0375-wal-max-seq-bounds-manifest.md))

### Fixed

- **Entity merge silently destroyed cross-group edges.** `has_directed_edge` and
  `get_full_edges_for_entity` were not group-scoped, so a merge in one group could consider — and
  destroy — edge data belonging to another. (#368,
  [ADR-0368](docs/adr/0368-group-scoped-edge-dedup-in-merge.md))
- **Merge could write another group's data.** Foreign-group edges encountered during a merge are
  now skipped and left for their owning group to re-bind, rather than being rewritten by a merge
  that has no authority over them. (#371,
  [ADR-0371](docs/adr/0371-merge-never-writes-foreign-group-data.md))
- **`delete_by_group` and `rebind_pointers` wrote other groups' mutations to the default WAL
  stream**, breaking per-group stream isolation for exactly the operations most likely to span
  groups. Mutations are now attributed to the group they belong to. (#385,
  [ADR-0385](docs/adr/0385-per-group-mutation-attribution-for-multi-group-writers.md))
- **`applied_seq` never advanced for `wal_flush_ungrouped` writes** — which is every write path
  except episode ingest. Harmless while episode ingest was the only writer, but with the assertion
  API (#379) and per-group positions (#378) both landed, it left the re-bind trigger inert for
  graphs built by any other path. (#383)
- **Semantically-empty required fields were persisted.** #342 (0.12.1) made extraction-response
  parsing tolerant of items that fail to *deserialize*, but an empty or whitespace-only string
  deserializes fine — so an edge whose `fact` was blank had no validation at any layer and could
  reach storage. Blank required fields are now rejected during item salvage, at parse time, across
  both the Anthropic and OAI-compatible paths, and counted in the existing drop counters. The eval
  path, which consumes extractor output directly, now sees the same filtered item set the ingest
  path would store. (#347,
  [ADR-0347](docs/adr/0347-reject-semantically-empty-required-fields-during-salvage.md))

## [0.12.2] - 2026-08-06

A patch release implementing a community-requested feature (#351): a reliable, cheap boot-time
check for whether a local DB is consistent with the WAL. Shipped as a patch alongside the
prerequisite `global_seq` re-derivation fix (#352) because the requesting deployment needs both
together.

### Added

- **`wal.applied_seq` and `wal.max_seq` in `knowledge_status`**, letting a client decide — from
  one call and an integer comparison — whether its DB already reflects the WAL, needs an
  incremental resume, or needs a full rebuild. `applied_seq` is a new piece of persisted DB
  state (survives restart, not cached in memory) recording the highest WAL `seq` whose
  mutations are committed in the current graph; `max_seq` is the highest `seq` actually present
  across the WAL files, read fresh on every call so an externally-updated WAL is observed
  immediately. `applied_seq` is `null` (unknown), `0` (nothing applied), or a positive integer
  (a known position) — see `docs/operations.md` for the full consumer decision table and a
  cross-language footgun around `null` in numeric comparisons. A pre-existing, populated DB that
  predates this feature backfills a usable position on first open via
  [ADR-0026](docs/adr/0026-episode-cursor-wal-resume.md)'s retroactive episode-cursor mechanism,
  rather than reporting `null` — except when that mechanism itself can't find the last episode's
  uuid in the WAL, the one case where `null` remains the correct, documented report.
  (#353, [ADR-0353](docs/adr/0353-persist-and-expose-applied-wal-seq.md))

## [0.12.1] - 2026-08-05

A patch release fixing a data-loss bug reported against 0.11.0/0.12.0 (#340): a single malformed
entity or edge in an extraction response could lose an entire chunk, and for a client that treats
a chunk-level error as fatal, an entire multi-chunk document.

### Fixed

- **A single malformed entity or edge failed the whole chunk.** `knowledge_process_chunk` returned
  a hard `-32000` error whenever the extraction LLM emitted one entity or edge missing its `name`
  (or, for an edge, `source_name`/`target_name`), even though every other item in the response was
  well-formed. The malformed item is now dropped and counted; the rest of the chunk's items are
  processed normally, and the chunk succeeds. A community report (#340) traced a ~40-chunk document
  lost in full to exactly this: one field-less item in chunk 13. (#342, [ADR-0342](docs/adr/0342-salvage-malformed-extraction-items.md))

### Added

- **`entities_dropped_malformed` / `edges_dropped_malformed` in `knowledge_process_chunk`'s
  response**, reporting how many entities/edges were dropped in that chunk for failing
  required-field validation during extraction-response parsing. Additive; existing clients are
  unaffected. (#342)
- **A `"salvaged"` `structured_output` telemetry outcome**, distinguishing "parsed successfully but
  one or more items were dropped" from `clean`/`recovered`/`malformed`/`schema_invalid`. Emitted by
  both the Anthropic and OAI-compatible extraction paths — the Anthropic path now emits
  `structured_output` telemetry on a successful call for the first time (previously silent on
  success). (#342)

## [0.12.0] - 2026-08-04

An extraction-quality release. Strict-ontology mode stopped destroying data it couldn't classify,
malformed model output stopped discarding whole chunks, and extraction failures became visible
instead of silent. Alongside that, two regressions reported by downstream consumers are fixed, and
the project gained a documentation site.

### Upgrade notes

- **Ingest output changes again.** Four separate changes alter what extraction produces (#306, #307,
  #310, #312). Re-ingesting a corpus will not reproduce a 0.11.0 graph. As with 0.11.0, nothing
  migrates automatically and existing data is untouched — but new ingest differs from old.
- **Strict-ontology users should re-read the ontology section.** Strict mode previously *deleted*
  entities and edges whose type fell outside the declared vocabulary. It now reclassifies them and
  preserves the original label. If you relied on strict mode as a filter, it is no longer one.
- **`knowledge_reprocess_relation_types` gained a response field.** Additive; existing clients are
  unaffected.
- **Read-only deployments no longer need an extraction provider.** If you were passing a placeholder
  endpoint to satisfy the 0.11.0 startup check, you can drop it.

### Added

- **Documentation site** at **<https://v3rv.com/liminis-context-graph/>** — getting started,
  configuration, IPC/MCP reference, telemetry, ontology, operations, and the ADR index, published
  from `docs/` on every merge. The README is now an overview that links into it rather than a
  950-line reference. Machine-readable `llms.txt` / `llms-full.txt` ship alongside, with a CI check
  that fails if they drift from source. (#295, ADR-0295)
- **`breakdown` in `knowledge_reprocess_relation_types`' apply response**, matching the shape the
  dry-run path already returned. Abstention is the headline behaviour of that method, and after an
  apply the `UNCLASSIFIED` count was previously unrecoverable — 500 confidently-classified relations
  and 500 abstentions both reported `reclassified_count: 500`. (#305, #332)
- **Extraction-failure capture**, recording failures whole rather than as a count, and surfacing
  truncation in the report. (#306)
- **Published extraction-quality evaluation** for 2026-07 — hosted vs local backends and the
  measured effect of an ontology. (#304, `docs/history/extraction-eval-2026-07.md`)

### Fixed

- **Strict ontology mode deleted out-of-vocabulary entities.** An entity whose type wasn't in the
  declared vocabulary was dropped entirely. It is now reclassified to `Unclassified` with the
  original type preserved in the entity's attributes — never deleted. Edges were already being
  preserved by #310; this closes the entity half of the same defect.
  ([ADR-0312](docs/adr/0312-entity-strict-mode-reclassifies-not-drops.md), #312)
- **Strict ontology mode dropped declared aliases and never told the model the constraint.** A
  declared alias like `LAUNCHED_BY` was destroyed rather than normalised to its canonical
  `LAUNCHED`, and the model was never informed of the vocabulary it was expected to honour.
  ([ADR-0310](docs/adr/0310-strict-mode-reclassifies-not-drops.md), #310)
- **A missing `summary` field discarded the whole chunk** and reported it as malformed JSON — so a
  single absent field lost every entity and relationship in that chunk, under a misleading
  diagnosis. (#314)
- **Token-budget policy and edge budget-exhaustion semantics** are now defined rather than
  incidental. ([ADR-0307](docs/adr/0307-token-budget-policy-and-edge-exhaustion-semantics.md), #307)
- **`lcg-service` refused to start without an extraction provider** — a 0.11.0 regression for
  read-only consumers, who never extract. Validation moved from startup to first use, so a reader
  serving `knowledge_find_*` and hydrating via `knowledge_rebuild_from_wal` needs no provider
  configured. Extraction calls without one still fail with the same actionable error.
  ([ADR-0331](docs/adr/0331-lazy-extraction-provider-validation.md), #330, #331)
- **`indices_built` was not set after a runtime recovery**, so `knowledge_status` under-reported
  readiness while the indices genuinely existed. (#297)
- **`knowledge_status` errored instead of reporting degraded state when a core table was missing** —
  the health-check endpoint failing at exactly the moment it is most needed. It now reports a
  `queryable` field distinguishing "graph not queryable" from "graph empty".
  ([ADR-0325](docs/adr/0325-knowledge-status-open-db-not-queryable.md), #325)

### Documentation

- The docs are now the published site above; `CONTRIBUTING.md` gained the ADR-numbering rule
  external contributors need, and `CLAUDE.md`'s long-running-command guidance was corrected. (#315)

### Internal

Not user-facing, but this cycle's development-loop work is why the above could be verified:
`real-corpus-e2e` now runs on every PR rather than only post-merge (#328, ADR-0328), failing
non-gating workflows file a tracking issue automatically (#298), docs-only PRs skip the Rust suite
(#322, ADR-0322), and the required CI check dropped from ~18 minutes to ~8–10 by fixing a Criterion
target-layout footgun (#316, ADR-0316).

## [0.11.0] - 2026-07-30

The first release driven substantially by outside bug reports. Six issues filed by
[@totalslacker](https://github.com/totalslacker) and [@bdueck](https://github.com/bdueck) against 0.9.0/0.10.0 —
[#201](https://github.com/verveguy/liminis-context-graph/issues/201), [#202](https://github.com/verveguy/liminis-context-graph/issues/202),
[#203](https://github.com/verveguy/liminis-context-graph/issues/203), [#204](https://github.com/verveguy/liminis-context-graph/issues/204),
[#205](https://github.com/verveguy/liminis-context-graph/issues/205), [#206](https://github.com/verveguy/liminis-context-graph/issues/206) —
account for most of what follows. Several were silent data-loss bugs that our own fixtures were too small to expose.

### Upgrade notes

- **Ingest output changes.** The entity/edge extraction prompts were rewritten (#281). Re-ingesting a corpus
  produces a different set of entities and edges than 0.10.0 did — more complete on the documents we have measured,
  but *different*, and graphs built before and after this release are not directly comparable. Nothing migrates
  automatically; existing data is untouched, but new ingest will not match old ingest. If you run a user-defined
  ontology, re-measure against your own corpus rather than assuming our figures transfer — they were taken with the
  built-in ontology.
- **`knowledge_backfill_relation_types` is deprecated** in favour of the new `knowledge_reprocess_relation_types`.
  It still exists, but its description now says not to use it. See below.
- **No schema change and no manual migration.** Vector/FTS indexes are now built eagerly at startup, so the first
  launch after upgrading may take slightly longer on a large graph.

### Added

- **Local / OpenAI-compatible extraction** (`OaiExtractor`): `--extractor-uds <path>` and `--extractor-http <url>`,
  plus `LCG_EXTRACTION_URL`, make the "fully local" claim true — extraction no longer requires `ANTHROPIC_API_KEY`.
  Selection is explicit: a reachable local sidecar is never silently preferred over a configured API key.
  ([ADR-0041](docs/adr/0041-local-openai-compatible-extraction-adapter.md), #201, #212)
- **`knowledge_reprocess_relation_types`** — fact-based LLM relation classification, replacing the string-prefix
  heuristic, with honest abstention when a fact maps to no declared type. Brings the MCP tool surface to 34.
  ([ADR-0037](docs/adr/0037-relation-classification-abstention-writes-unclassified.md), #204, #210)
- **`lcg-eval`** — a new workspace crate: an extraction-quality evaluation harness with replay support, ontology
  modes, and blind pairwise LLM-as-judge scoring, so model and prompt changes are measured rather than asserted.
  ([ADR-0048](docs/adr/0048-rust-extraction-quality-eval-harness.md),
  [ADR-0050](docs/adr/0050-blind-pairwise-judging.md),
  [ADR-0049](docs/adr/0049-bare-path-ontology-loader-and-cli-mode-override.md),
  #228, #263, #266, #269, #273, #279)
- **LLM cassette record/replay** (`LCG_RECORD_LLM` / `LCG_REPLAY_LLM`) — record an extraction pass once, replay it
  deterministically at zero API cost. Makes extraction-path tests reproducible and offline.
  ([ADR-0044](docs/adr/0044-llm-cassette-record-replay-seam.md), #232)
- **`--help` / `--version`**, and unknown flags are now rejected instead of ignored. (#198)
- **End-to-end MCP suites** over a golden real-corpus WAL fixture, covering the read, write/mutation, and
  admin/lifecycle paths. (#217, #234, #235, #236)
- **Published extraction-quality evaluation methodology and model rankings.** (#227)

### Fixed

- **Edges were silently dropped whenever an endpoint wasn't in the chunk's own extracted entity list.** This hit two
  ways. An edge referencing a recurring hub entity created by an *earlier* chunk was discarded even though the entity
  existed in the graph. And on long documents the extraction prompts worked against each other — the entity prompt
  forbade abstract concepts while the edge prompt was asked for facts between entities, so the natural hub of a
  document's facts was often never extracted, leaving every edge to it unresolvable.

  Endpoint handling was reworked end to end (#202, #209, #281):

  - The `extract_edges` tool schema now constrains `source_name`/`target_name` to an `enum` of the batch's entity
    names, so on the Anthropic path a compliant model cannot name an off-list endpoint at all. The local /
    OpenAI-compatible path has no tool schema to enforce, so it relies on the steps below.
  - The two prompts were reconciled, so the concepts edges hub on can be extracted as entities.
  - An off-list endpoint that does arrive is **salvaged** against the batch's entities rather than dropped outright.
  - The drop decision moved to the write-lock commit, where resolution falls back to the persisted `Entity` table
    scoped by `group_id` — so a cross-chunk endpoint resolves there. This replaced the earlier pre-lock lookup, which
    duplicated the same query less safely.
  - `knowledge_process_chunk` now reports `edges_dropped_unresolvable`, so remaining loss is visible in the response
    rather than only in a log line.

  ([ADR-0051](docs/adr/0051-edge-endpoint-salvage-and-deferred-drop.md))

  The long-document effect scaled with chunk size. Replaying the 0.10.0 prompts over one reporter's corpus discarded
  0% of extracted edges at ~4.8 KB, 5.6% at ~12.8 KB, and 45 of 46 edges on a single 257 KB article. **Those figures
  are from the default built-in ontology with the default extraction model, over three documents** — they illustrate
  the failure mode, they are not a benchmark. Behaviour under a user-defined ontology (where strict mode filters
  extracted entities by type) is not characterised yet; systematic measurement across ontology modes is in progress
  (#248, #266).
- **`entity_name_embedding_idx` went missing under sustained ingest**, breaking every subsequent query until the
  database was deleted. Indexes were built lazily and the dedup path queried one it never triggered a build for.
  They are now built eagerly after schema init — before the socket accepts requests — and after recovery, with the
  same missing-index auto-heal the search handlers use now extended to the dedup path.
  ([ADR-0036](docs/adr/0036-eager-index-build-at-startup.md), #203, #208)
- **`knowledge_backfill_relation_types` minted garbage pseudo-types** from fact prefixes. (#205, #211)
- **Attached-mode MCP (`--connect`)**: long whole-graph operations no longer false-timeout, and progress is
  reported for `reprocess_entity_types`. ([ADR-0040](docs/adr/0040-attached-mode-reconnect-retry-boundary.md), #206, #213)
- **WAL replay hardening**, across four issues:
  - Rebuild statistics were discarded, so a partial replay reported as clean, and files could replay out of
    sequence. ([ADR-0043](docs/adr/0043-wal-replay-seq-ordering-and-noop-accounting.md), #237)
  - The prepared-statement cache grew unbounded across a large rebuild.
    ([ADR-0045](docs/adr/0045-wal-replay-prepared-statement-cache-scope.md), #238)
  - One malformed template blinded the entire failure report, and `rebuild_from_wal` was not idempotent.
    ([ADR-0046](docs/adr/0046-wal-replay-failure-dedup-and-rebuild-idempotency.md), #239)
  - Replay now has defined transaction boundaries and a defined recovery state, rather than partial writes on
    failure. ([ADR-0047](docs/adr/0047-wal-replay-transaction-boundaries.md), #240)
- **Entity name lookup was a full table scan on every ingest**, now served by an in-process `NameIndex`
  ([ADR-0038](docs/adr/0038-in-process-name-index.md), #219) — with a bounded scan fallback so an index miss can no
  longer be mistaken for "this entity does not exist", which would silently drop an edge
  ([ADR-0283](docs/adr/0283-name-index-scan-fallback-for-endpoint-authority.md), #283).
- **Embedder and extractor UDS connections are pooled** instead of dialling, handshaking and tearing down per call.
  ([ADR-0039](docs/adr/0039-uds-embedder-connection-pooling.md), #229;
  [ADR-0042](docs/adr/0042-oai-extractor-uds-connection-pooling.md), #230)
- Service now logs the sender PID of a received `SIGTERM`, so unexplained shutdowns are attributable. (#247)

### Deprecated

- **`knowledge_backfill_relation_types`** — use `knowledge_reprocess_relation_types`. The tool description now says
  so; the method still works. (#211)

### Documentation

- Extraction claims corrected to match behaviour, and `canonicalize_relations` / recovery semantics documented. (#206, #214)
- ADR numbers are now issue numbers, ending a shared sequential counter that collided whenever two issues were in
  flight. (#289)
- Local verification given an explicit 10-minute budget, and the lbug build story corrected — it is a downloaded
  prebuilt bundle, not a source build. (#256)
- **Documentation drift accumulated over this cycle was audited and corrected** (PR #294). Several docs had gone from
  merely incomplete to actively wrong, which matters because this repo is built from source and read by coding
  agents: `docs/telemetry.md` described two events as "not yet emitted" that had been emitting for weeks, and
  documented a `wal_replay_complete` payload whose fields do not exist; the README undercounted the JSON-RPC surface
  and omitted six environment variables the code reads; and the MCP description for `knowledge_process_chunk` never
  mentioned `edges_dropped_unresolvable`, leaving the release's headline new signal invisible to the clients meant to
  act on it. All eleven telemetry events and all twenty-six environment variables are now documented, and
  `CONTRIBUTING.md` gained the ADR-numbering rule external contributors need.

## [0.10.0] - 2026-07-23

### Added

- **Native MCP-over-stdio transport** (`--mcp-stdio`): the binary can now run as a [Model Context Protocol](https://modelcontextprotocol.io) server over stdin/stdout (via `rmcp`), exposing the `knowledge_*` methods as MCP tools to any client — Claude Code, Claude Desktop, other agents — with no Electron/Node dependency. Per-scope tool gating via `--scope` (`read` / `write` / `cypher` / `admin` / `all`); standalone mode opens the database directly, `--connect <sock>` attaches to an already-running service instead. Long operations bridge to MCP progress notifications. See the README's "MCP-over-stdio transport" section and [ADR-0035](docs/adr/0035-mcp-stdio-transport.md). (#195)

### Fixed

- Attached-mode MCP calls (`--connect`) now fail with a clean timeout error instead of blocking forever if the remote service stalls mid-call, and the JSON-RPC response id is validated so a late/stale reply can't be misdelivered to the next call (idle-read timeout `LCG_ATTACHED_CALL_TIMEOUT_MS`, default 30s). (#196)
- MCP `tools/call` validates required arguments at the transport layer, so a call missing a required field returns a clean tool error instead of silently reaching the handler with an empty or default value. (#196)

## [0.9.0] - 2026-07-13

Initial public release: a local-first context graph engine combining property-graph storage, HNSW vector search, and full-text search in a single embedded service over LadybugDB, with a git-friendly JSONL write-ahead log as the source of truth and a 34-method JSON-RPC 2.0 surface over a Unix socket. See the [README](README.md) for the full feature set and architecture.

### Added

- Prebuilt binaries for `aarch64-apple-darwin`, `x86_64-unknown-linux-gnu`, and `aarch64-unknown-linux-gnu` now published as GitHub Release assets via `cargo-dist`. One-line install: `curl --proto '=https' --tlsv1.2 -LsSf https://github.com/verveguy/liminis-context-graph/releases/latest/download/lcg-service-installer.sh | sh`.

### Changed

- Bump lbug pin from 0.16.1 to 0.17.0 (see PR #127 for delta summary; new `SystemConfig` defaults: `throw_on_wal_replay_failure=true`, `enable_checksums=true`; also removes `LBUG_BUILD_FROM_SOURCE` — 0.17.0 prebuilt is a self-contained fat bundle).
