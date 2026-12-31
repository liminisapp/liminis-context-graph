---
layout: default
title: Operations
---

# Operations

## On-disk layout

Everything the service manages lives under `.lcg/` in the workspace:

```text
.lcg/
├── wal/                    # WAL root — one subdirectory per group_id (issue #378)
│   └── liminis/            # the default group's stream: *.jsonl, .checkpoints/, .wal-bounds.json,
│                            #   .wal-generation.json, .wal-ontology.json (issue #446)
├── db/liminis.db           # LadybugDB files — a derived index, rebuildable from the WAL
│                            #   (plus any files recovery set aside beside it, issue #1088)
├── ontology.yaml           # optional workspace-wide extraction vocabulary (yours to edit)
├── ontology/                # optional per-group extraction vocabulary (issue #446)
│   └── <group_id>.yaml      #   one file per group_id, overrides ontology.yaml for that group
├── ontology-hash.json       # workspace-level ontology drift sidecar (issue #83)
├── ontology-hash/            # per-group ontology drift sidecars (issue #451)
│   └── <group_id>.json      #   one file per group_id, drift state for its resolved ontology
├── identity-set/             # per-group identity-bearing type stamps (issue #616)
│   └── <group_id>.json      #   which entity types were `identity: true` when the group's
│                            #   entities were extracted; only written once a group uses the flag
├── service.sock            # JSON-RPC 2.0 endpoint while the service runs
├── service.token           # only with --listen-tcp: the TCP auth token, mode 0600 (issue #1042)
└── service.tcp.json        # only with --listen-tcp: bound address, port, token-file path; never the token
```

**The write-ahead log is the source of truth — and it's just JSON.** Every mutation is appended
to plain JSONL files in `.lcg/wal/<group_id>/` before it touches the database. The WAL is
human-readable, append-only, and git-friendly: check it into the same repository as your notes or
documents, diff it, and carry it across machines. The database is a derived index — delete it and
`knowledge_rebuild_from_wal` reconstructs the entire graph from the log.

**`.lcg/wal/` is a WAL root, not a single stream (issue #378).** Each `group_id` gets its own
subdirectory — its own `*.jsonl` files, its own `.checkpoints/` store, its own
`.wal-bounds.json` manifest, its own `.wal-generation.json` identity, and its own independent
`seq` numbering starting at 0. A group's subdirectory is created lazily on that group's first
write; a group that has never been written to simply has no subdirectory yet. A single-group
deployment (the common case — everything under the default `"liminis"` group, no caller ever
passing a different `group_id`) behaves exactly as a pre-378 deployment did: one subdirectory, one
writer, one recorded position. An **existing** pre-378 `.lcg/wal/` (loose
`*.jsonl`/`.checkpoints/`/`.wal-bounds.json` directly under `wal/`, no `liminis/` subdirectory) is
migrated automatically and idempotently on first boot under the upgraded binary — see
[ADR-0378](adr/0378-multi-stream-wal-per-group-directory.md) for the migration mechanics; no
operator action is required. As of issue #431, this migration also mints a
`.wal-generation.json` for the group it relocates content into: a legacy flat WAL predates
generation identity (issue #387) entirely, and migration *assumes* it is locally owned — this is
an assumption, not something provable from the directory contents alone (see issue #431's
`## Assumptions` for why it holds today and what would invalidate it) — rather than leaving it
with an unknown generation (see the unknown-generation refusal below, and
[ADR-0414](adr/0414-wal-generation-unknown-refuses-replay.md)'s amendment note). No operator
action is required for this either — it happens as part of the same migration.

**`.wal-generation.json` (issue #387) gives each group's stream a stable identity, distinct from
its `seq` numbering.** `seq` identifies a position *within* a stream; it says nothing about
*which* stream a position belongs to — so nothing distinguishes "the same stream, further along"
from "a different stream that happens to also number its lines from 0." A publisher can
legitimately reset a group's stream (re-extract a corpus and republish from `seq: 0` with
entirely different content and entity identities); the generation is what lets a consumer tell
that apart from ordinary forward progress. It is minted once, the first time a group's directory
is created with no prior content, and never changes for the life of that stream — appending never
changes it, and it is opaque (compared for equality only, never interpreted or ordered). The file
holds a single JSON object:

```json
{"generation": "3f9a1c2e-4b7d-4e21-9c8a-1a2b3c4d5e6f"}
```

Any string value works — lcg mints a UUID, but nothing requires that shape. **This file is
publisher-writable**: an external, non-lcg publisher (e.g. a distributed, git-published WAL model)
that creates a group's stream directory directly, without going through lcg, MUST write this file
itself (a plain `json.dump({"generation": <any unique string>}, f)` from Python is sufficient) for
`knowledge_rebuild_from_wal`'s reset detection (below) to work against that stream — lcg never
retroactively mints one into a directory it didn't create, and a directory with no
`.wal-generation.json` is treated as having an unknown generation (see `generation_status` in
[the generation-scoped `applied_seq` fields below](#knowledge_status-health-fields)). Whether that
is silently tolerated or an outright failure depends on whether a position for the group has
already been recorded — see issue #414 below. Like `.checkpoints/` and `.wal-bounds.json`, it is
invisible to every existing non-recursive `*.jsonl` scan.

### Publishing a WAL stream (issue #414)

**Publishing a group's stream directory means copying the entire directory, dot-namespace
included — never a `*.jsonl` or `wal/*` glob.** A shell glob does not match a leading dot by
default, so `git add wal/*`, `cp wal/*.jsonl`, `rsync --include='*.jsonl'`, and `tar wal/*` all
silently drop every dotfile in the directory while appearing to publish the complete stream. This
was confirmed as the root cause of a real-world reset-detection outage (issue #414): a publisher's
`*.jsonl`-only copy step dropped `.wal-generation.json` on every publish, so every consumer that
hydrated from it reported `generation: null` forever and `knowledge_rebuild_from_wal`'s reset
detection never once had a generation to compare.

Use a whole-directory copy instead — `cp -R`/`rsync -a` with no include-filter, or `git add -A` —
and know what each entry in the dot-namespace costs you if you omit it anyway:

| entry | requirement | consequence if dropped |
|---|---|---|
| `.wal-generation.json` (issue #387) | **MUST travel** — load-bearing | reset detection can never run for this stream again; every consumer that already recorded a position for this group starts hard-failing `knowledge_rebuild_from_wal` (issue #414, below) until the stream is republished with its generation intact |
| `.wal-bounds.json` (issue #375) | MAY be omitted | not wrong, just slow — a cache; the consumer regenerates it by rescanning every `*.jsonl` file on next read |
| `.wal-ontology.json` (issue #446) | MAY be omitted — provenance plus an identity-set baseline | not wrong, not slow either — replay and correctness are entirely unaffected; the consumer loses the ability to see what vocabulary produced this group's graph, and a rebuild can no longer restore the group's identity-set stamp from the file's `identity_types` (the kind-aware identity check still covers the group, so it stays writable; issue #776). The vocabulary is never applied to the consumer's own extraction, validation, canonicalization, or reprocessing even when present (see [Ontology](ontology.md#per-group-ontologies)) — it is provenance, not policy |
| `.checkpoints/` (issue #365) | MAY be excluded | local-only recovery state — omitting it is a legitimate choice, but make it an explicit, stated decision rather than an accident of the same glob that drops generation |

Only `.wal-generation.json` is load-bearing — every other entry is safe to omit deliberately, but
never safe to omit *by accident* as a side effect of a glob pattern that was only ever meant to
select `*.jsonl` files. `.wal-bounds.json` and `.checkpoints/` degrade performance or local
recovery convenience if dropped; `.wal-ontology.json` degrades only documentation and the identity-set
stamp restore — a stream published with it present must never have its vocabulary change the
consumer's own behavior (issue #446).

**A published stream carries no embedding vectors (issue #526).** Every `*.jsonl` record's source
text (`name`, `fact`, `content`, `summary`, ...) still travels; the vector each of those texts
produced at write time does not. Hydrating a published stream into a database — via
`knowledge_rebuild_from_wal` or any other replay path — always recomputes every vector locally
from that source text, which requires a reachable embedder. This is not an extra prerequisite:
every lcg instance has one already (an unreachable embedder is fatal at startup), so a consumer
that can run the service at all can hydrate any published stream, including one written under a
different embedding model than the consumer's own (the result is a database entirely in the
consumer's model — see [ADR-0526](adr/0526-vectors-are-a-local-cache.md) for the full model). This
also means publishing carries no write-time embedding-model diagnostic any more: issue #440's
`.wal-embedding-model.json` sidecar and its replay-time `[WAL WARN] embedding-model mismatch: ...`
check are both gone (issue #526) — there is nothing left for a WAL-side stamp to govern once no
stored vector is ever bound. The one surviving model-identity signal is `knowledge_status`'s
`embedding_model_status` (below), which compares the *graph's currently-applied* vectors against
the running embedder — a database-side check, not a property of the WAL or the publish step.

## WAL administration

- **Rebuild** one group's data from its own WAL directory with `knowledge_rebuild_from_wal
  {group_id, ...}` (`group_id` defaults to `"liminis"`, so a single-group deployment needs no
  change). A `from_seq: 0` (default) rebuild against a *group* that already has data in it fails
  fast with an explicit error instead of silently producing a duplicate-key failure per node —
  pass `force_clear: true` to clear that group's data automatically first (issue #378: this
  clears only the target group via the same primitive `knowledge_delete_by_group` uses, not the
  whole database file), or clear it yourself with `knowledge_delete_by_group` before calling
  rebuild. Rebuilding one group never touches another group's `WalPosition`, WAL directory, or
  data. A successful non-dry-run rebuild automatically rebuilds the entity/relationship search
  indices, so `knowledge_find_entities`/`knowledge_find_relationships` are immediately queryable
  afterward — `knowledge_build_indices` is not normally required.
- **Unknown-generation refusal (issue #414).** Before comparing anything, `knowledge_rebuild_from_wal`
  checks whether the group already has a previously recorded position (`applied_seq` not null —
  note a `knowledge_status` call can itself cause this to become true via its own backfill, so
  this can trip on what looks like the first explicit rebuild call ever made against a group) and
  whether the group's current on-disk generation is unknown (missing or corrupt
  `.wal-generation.json` — the two are indistinguishable by design, see below). If both hold, the
  call fails outright with an explicit error naming the group and pointing at the publish contract
  above — replay does not proceed, `from_seq`/`to_seq`/`force_clear` are not applied, and this
  applies uniformly to `dry_run: true` as well (there is nothing safe to preview). No
  configuration flag, environment variable, or request parameter bypasses this check. The refusal
  is scoped to the affected group only — a sibling group sharing the same WAL root whose own
  generation is known remains independently replayable in the same or a later call. A group with
  no previously recorded position is unaffected: it performs ordinary first-time adoption, including
  adopting an unknown generation, exactly as before this issue. See
  [ADR-0414](adr/0414-wal-generation-unknown-refuses-replay.md) for the full rationale.
  A workspace migrated from a legacy flat WAL by a binary containing issue #431's fix does not
  hit this refusal — migration itself stamps a generation, so the group's current on-disk
  generation is never unknown afterward (see the migration paragraph above). If it still fires,
  the error message gives two possible remedies, since the two situations that can produce this
  state are indistinguishable on disk: republish the stream's full directory if it was received
  from a publisher (above), or — for a local workspace with no publisher, e.g. one migrated by a
  binary older than issue #431's fix — create `.wal-generation.json` in the group's WAL directory
  by hand with any unique string value, `{"generation": "<any unique string>"}`, as a one-time,
  deliberate assertion of ownership.
- **Reset detection (issue #387).** Once the check above has passed, `knowledge_rebuild_from_wal`
  compares the group's recorded generation against what's currently on disk
  (`.wal-generation.json`). If they differ (both known and unequal — see `wal.generation_status`
  below for the unknown-generation case, handled by the refusal above instead), the caller's
  `from_seq`/`to_seq`/`force_clear` are overridden
  entirely: this is always a full, automatic self-heal — purge the group, replay it from scratch
  against the new generation, then re-bind any cross-group pointers into it — rather than
  silently replaying new-generation mutations on top of old-generation data (the corruption this
  issue exists to prevent; the two do not reconcile, since the native write path emits `CREATE`
  rather than `MERGE`). The result reports `reset_detected: true`, `previous_generation`,
  `generation` (the generation just replayed) on both the streaming response and the background-job's
  polled `result`, so a caller can tell this apart from an ordinary incremental replay.
  `cross_group_rebind` (the same counts `knowledge_rebind_pointers` reports) is no longer
  reset-only: since issue #741 it is reported on **every** successful rebuild, because every
  rebuild re-binds cross-group pointers into the rebuilt group (and first demotes pointers on
  edges it owns whose hop could not be created), making the final graph independent of the order
  groups are rebuilt in. A
  `dry_run: true` call against a mismatched group reports the same `reset_detected`/
  `previous_generation`/`generation` fields but purges and replays nothing — report-only, like
  every other dry-run path in this codebase.
- **Bounded rebuild** with `to_seq`: pass an inclusive upper bound (`from_seq <= seq <= to_seq`)
  to exclude a known-bad mutation and everything after it — e.g. recovering from an operator
  mistake that is itself recorded in the WAL. `knowledge_rebuild_from_wal {from_seq: 0,
  to_seq: <seq before the bad mutation>, force_clear: true}` rebuilds the graph as it stood just
  before the mistake. This is **not durable**: WAL entries beyond `to_seq` are left on disk,
  unapplied — they are not truncated or archived. A later unbounded rebuild, or a `from_seq`
  resume that covers the excluded range, reapplies everything that was excluded, including a
  previously-excluded bad mutation. Durable rollback (truncating/archiving the WAL tail) is not
  provided by this primitive.
- **Dump** the database back to a compacted log with `knowledge_dump_wal` — this is also the
  way to take a restore-point snapshot before a large or destructive operation, since WAL replay
  is forward-only. The output directory starts with no checkpoints: any WAL marks (below)
  recorded against the source directory are not carried forward, since dump_wal renumbers
  sequence numbers and a copied mark's `seq` would be meaningless against the new numbering. For
  the same reason, the output always gets a freshly minted generation (issue #387) — never the
  source's: it is a new stream, not a copy of the source's identity, so a consumer must not treat
  it as "the same stream" it was tracking before.
- **Strip embedding vectors from a pre-0.14 WAL** with `knowledge_strip_wal_embeddings
  {group_id, dry_run}` (issue #577). 0.14.0 stopped *writing* embedding vectors to the WAL and
  made replay ignore any vector it finds in an older WAL (see above) — this operation reclaims
  the space a WAL written before that change is still carrying, by rewriting every qualifying
  `.jsonl` file in place to remove `params` entries keyed by an embedding-column name
  (`name_embedding`, `fact_embedding`, `content_embedding`, `summary_embedding`), leaving every
  other field, record ordering, and sequence number untouched. Because replay never reads a
  stored vector regardless of whether it's present, this is pure reclamation: it cannot change
  what a rebuild produces. `group_id` scopes the operation to one group's own WAL directory;
  omit it to process every group directory under the WAL root plus any legacy flat-layout files
  at the root itself. Idempotent: re-running against an already-stripped WAL (or one that never
  had vectors, i.e. anything written entirely by 0.14.x) is a zero-I/O no-op — no file is opened
  for writing, so bytes and mtime are left exactly as they were. Crash-safe per file: each file
  needing a rewrite is written to a temporary file in the same directory and atomically renamed
  over the original only once fully flushed, so an interrupted run leaves every already-rewritten
  file replaced, the in-flight file's original intact, and a subsequent run resumes cleanly. A
  record whose embedding-vector value is malformed (not a well-formed JSON array of numbers) is
  reported as a per-file error — that file is left completely untouched, and every other file is
  still processed. Pass `dry_run: true` to preview the same statistics (files that would be
  rewritten, bytes that would be reclaimed, records that would be touched) without modifying
  anything. Reachable even when the database is degraded or unavailable, since it only touches
  the WAL directory on disk. Deliberately out of scope: a vector inlined as a raw Cypher literal
  rather than a `params` entry (see [ADR-0526](adr/0526-vectors-are-a-local-cache.md)'s
  externally-produced-content edge case) has no `params` key to remove and is left as-is. See
  [ADR-0577](adr/0577-strip-wal-embeddings.md) for the full design.
- **Name a known-good position** with `knowledge_wal_mark_create {name, group_id}` (`group_id`
  defaults to `"liminis"`) — a lightweight alternative to a full `knowledge_dump_wal` snapshot
  when all you need is a durable pointer back to "this group's stream was good here," not a
  materialized copy. A `name` must be 1-200 characters of `[A-Za-z0-9_-]`, because it becomes a
  single directory name under that group's own `.checkpoints/`. It records the target group's
  current `applied_seq`, **and the group's current generation (issue #387)**, under
  `<wal_root>/<group_id>/.checkpoints/`, is O(1) (no WAL scan or replay), and fails if the
  position is unknown (`applied_seq` is `null`) or the name is already in use by an active mark
  **within that group** — two different groups may each have an active mark of the same name,
  since each group's checkpoint store is independent. `knowledge_wal_mark_list
  {group_id}` (also defaulting to `"liminis"`, and always scoped to exactly one group — there is
  no cross-group aggregate listing) lists every active mark in that group with its `seq`, its
  `generation`, its `wal_min_seq`/`wal_max_seq` (the bounds of that group's WAL content currently
  on disk), and whether it is currently `reachable`: this requires both the existing bounds check
  (`wal_min_seq == 0` — the WAL's own prefix has not been externally truncated, e.g. by routine
  retention deleting old WAL files — and `seq <= wal_max_seq`) **and**, independently, that the
  mark's recorded `generation` matches the group's current on-disk generation whenever both are
  known (issue #387, FR-007) — a mark taken against a generation that has since been reset is
  never reachable, even when its `seq` still falls comfortably inside
  `[wal_min_seq, wal_max_seq]` (exactly the "looks like forward progress, isn't" case issue #387
  exists to close). Separately, on the bounds side, a mark whose `seq` merely falls inside
  `[wal_min_seq, wal_max_seq]` is still reported unreachable if `wal_min_seq > 0`, since a restore
  would silently omit everything before it. Neither check detects a gap in the *middle* of that
  range. `knowledge_wal_mark_delete {name,
  group_id}` removes a mark from that group (recording a tombstone, never rewriting the original
  record) and frees the name for reuse within that group. To restore: `knowledge_rebuild_from_wal
  {group_id, from_seq: 0, to_seq: <seq>, force_clear: true}` for a mark with an integer `seq`, or
  `knowledge_delete_by_group {group_ids: [group_id]}` for a mark with `seq: null` (a genuinely
  empty group) — or `knowledge_clear_all` if you mean to reset every group, not just one. These
  tools are unrelated to `knowledge_prepare_checkpoint` below — they name a WAL position, not
  flush a writer — and each group's `.checkpoints/` store lives in its own subdirectory precisely
  so it is invisible to the WAL file scans that discover `.jsonl` mutation files
  (`knowledge_dump_wal` and the replayer among them), and so it travels with that group's WAL
  directory itself when checked into git. Exactly-one-wins under concurrent `create` for the same
  name (within one group) relies on exclusive file creation (`O_EXCL`), a local-filesystem
  guarantee — not reliable on an NFS-mounted WAL directory (see
  [ADR-0365](adr/0365-wal-checkpoints-directory-per-name-store.md)).
- **Checkpoint** before backups with `knowledge_prepare_checkpoint` — this rotates and flushes
  every group's live WAL writer (issue #378: an instance-wide operation now spans however many
  groups this process has written to, not one writer) so pending mutations are on disk before an
  external filesystem backup. It shares the word "checkpoint" with `knowledge_wal_mark_*` above
  by coincidence, not by relation, and takes no `group_id` — it is always whole-instance.
- **Rotation.** `LCG_WAL_MAX_BYTES_PER_FILE` (default 5 MB) and `LCG_WAL_MAX_EVENTS_PER_FILE`
  (default 10000) bound each WAL file's size; rotation fires when either threshold is reached
  and emits a `wal_rotated` [telemetry event](telemetry.md#wal_rotated).
- **Failure reporting.** Failure reports from replay dedupe by `(template, error)`, so a schema
  gap on one mutation type can no longer hide an unrelated failure category behind a wall of
  identical samples. Use `LCG_REPLAY_FAILURE_SAMPLES` to control how many distinct failing
  lines are retained per replay.

See [Configuration](configuration.md#environment-variables) for the full set of `LCG_WAL_*`/`LCG_REPLAY_*` environment
variables, and [IPC & MCP Reference](ipc-mcp-reference.md#mcp-over-stdio-transport) for the
`knowledge_rebuild_from_wal` non-empty-database refusal behavior in detail.

## Self-healing and degraded mode

The service binds its socket **before** opening the database, so a corrupted store leaves it
reachable in degraded mode rather than dead ([ADR-0009](adr/0009-degraded-mode-startup-recovery.md)).
Legacy `.graphiti/`→`.lcg/` workspace migration runs *before* the bind; the issue #378 WAL-root
relocation (`migrate_wal_root_if_needed()`) runs *after* the socket is already bound, in the same
pre-`Db::open()` window as the DB open itself. Autonomous startup recovery ([ADR-0027](adr/0027-autonomous-wal-startup-recovery.md))
then reopens at the last good checkpoint, replays the WAL tail, and rebuilds indices without
intervention. Recovery progress is observable via the [`wal_auto_recovery` telemetry event](telemetry.md#wal_auto_recovery),
whose `phase` field steps through `corruption_detected` → `checkpoint_drop_complete` →
`cursor_derived` → `replay_complete` → `index_build_complete` → `recovery_complete` (or
`fallback_triggered`, when the database cannot be reopened and is rebuilt from the WAL). A
`files_set_aside` event accompanies every move of a database file. If recovery fails, the service
stays in degraded mode for `knowledge_recover`/`knowledge_recover_full`.

### A frozen log without its shadow file (upgrades from 0.25.0 and earlier)

If lcg 0.25.0 or earlier was killed in the last moments of a checkpoint (for example while shutting
down), it can leave `liminis.db.wal.checkpoint` with no `liminis.db.shadow`. The data is all there,
but the current engine refuses to open it with
`Cannot recover committed checkpoint: shadow file … is missing`. The service recovers from this by
itself at startup: it moves **only** that frozen log to
`liminis.db.wal.checkpoint.set-aside-<YYYYMMDD-HHMMSS>`, keeps and replays an active
`liminis.db.wal`, opens the database, and runs the usual catch-up replay from the workspace WAL,
starting just past the position the database records. That position can trail the data (after a
kill between a write and its position update, or on a database from before lcg recorded positions
that has not been written since), and the relationship lines in between are then applied a second
time. It logs one line saying what it moved and where. `knowledge_recover_full` does the same for a
degraded service. `knowledge_recover {"strategy": "drop_lbug_wal"}` moves and opens the same way but
runs no catch-up. A frozen log in any other state still holds data the engine needs, and is left in
place.

If the workspace WAL has been reset since that position was recorded (another generation), the
catch-up replays nothing from it and says so in the log; `knowledge_rebuild_from_wal` with
`force_clear` rebuilds from the new stream. Check this before writing to the group: a write records
the new generation, and the reset is no longer reported after it.

**An interrupted or failed recovery is not resumed.** Nothing records that the catch-up is still owed.
If the service is killed, or the replay or index build fails, after the log was moved (at startup: the
log has the `moved …` line but no `startup self-recovery complete`), the next start opens the database normally
and replays nothing from the workspace WAL. [Catch up by hand](#catching-up-by-hand) before anything
writes.

If the database file itself is missing while its logs remain (0.25.0's failed
`rebuild_from_workspace_wal` can leave that), the service does not open an empty database: it sets
the leftover files aside and rebuilds every group from the workspace WAL.

### Set-aside files: what recovery keeps, and what you may delete

Recovery, rebuild and restore never delete a database file or a log
([ADR-1088](adr/1088-set-database-files-aside-and-recover-a-frozen-log-without-its-shadow.md)). They
move it, beside the database, to a name that never overwrites an earlier one:

| Name | What it is | Left by |
|---|---|---|
| `liminis.db.wal.checkpoint.set-aside-<ts>` | the frozen log | startup recovery, `knowledge_recover_full`, `drop_lbug_wal` |
| `liminis.db.wal.corrupt-<ts>` | a damaged active log | the same three |
| `liminis.db.set-aside-<ts>/` | the whole old database: `liminis.db` and its companion files (including any [`.lcg-orig` log copy](#upgrading-over-a-service-that-did-not-close-cleanly)), under their original names | a full rebuild (automatic or `rebuild_from_workspace_wal`), `restore_from_backup` |

A full rebuild that fails part-way puts the old files back and says so in its error. That includes
the logs the automatic recovery moved aside just before it, unless the database file has changed
since (replaying them over it could apply changes twice): then they stay where they are and the
error names them. A failed `drop_lbug_wal` leaves what it moved aside, and its error names the
files. Nothing is moved while another process has the database open. If the service is **killed** during a rebuild,
nothing is put back, and the next start may open an empty or partial database: the old files are in
the set-aside directory, and `knowledge_recover {"strategy": "rebuild_from_workspace_wal"}` builds the
database again.

**You may delete any of them** once the service is healthy and you have checked that your data is
there; nothing reads them again. Until then they cost disk space, and a rebuild needs room for both
the old and the new database. `knowledge_clear_all` erases the current database and its companion
files, but not these.

**To go back to a set-aside database**, stop the service, move the current `liminis.db` and every
`liminis.db.*` companion file out of the way, then move the contents of the
`liminis.db.set-aside-<ts>/` directory back into `db/` and start the service. A set-aside log
belongs to the database it was moved from; do not put it back beside a newer one. The database you
put back is older than the workspace WAL, and starting the service does not replay what it is
missing: keep writers stopped and [catch up by hand](#catching-up-by-hand) first.

### Catching up by hand

A healthy start replays nothing from the workspace WAL, and neither do `drop_lbug_wal` and
`restore_from_backup`. When the database is behind the log, do this **before anything writes to the
graph**: a write records a later position, which skips the gap for good.

1. Call `knowledge_status` and read each group's `applied_seq` and `max_seq`: `wal` for the default
   group, `wal_groups.<group_id>` for the others.
2. For each group whose `applied_seq` is above `0` and below its `max_seq`, call `knowledge_rebuild_from_wal
   {"group_id": "<group_id>", "from_seq": <applied_seq + 1>}`. If the group's log has been reset since
   the position was recorded, this purges the group and replays it from the start instead
   ([reset detection](#wal-administration)).

If a write has already happened, or `applied_seq` is `null` or `0`, rebuild the group in full with
`{"from_seq": 0, "force_clear": true}`. This keeps only what the group's WAL still holds.

**Readiness: a successful connect is not readiness.** Because the socket is bound before the
database opens, a bare `connect()` to `.lcg/service.sock` can succeed while the service is still
relocating the WAL root or replaying WAL — before it has started actually serving graph requests.
(The process's own accept loop, in `run_socket_service`, only starts after `bootstrap_app_state()`
resolves, so a request sent on such a connection queues in the kernel and is not read until
startup work has already finished — it does not race migration and get served with stale state.
The actual risk is a client that treats the `connect()` succeeding as sufficient evidence of
readiness by itself — e.g. proceeding to inspect on-disk WAL state, or reporting "ready" in its
own UI — without waiting for a `health_check` round-trip.) The correct readiness signal is a
`health_check` request/response round-trip reporting `"healthy"`: `handle_health_check` can only
return `healthy` once `Db::open()` has succeeded, which is after both legacy-workspace migration
(which completes before the bind) and WAL-root migration (which runs after it) have finished.
Poll `health_check` until it reports `healthy` (or `knowledge_status` until `connected` and
`queryable` are both `true` and `initializing` is `false` — `knowledge_status` has no `healthy`
field of its own) before treating the service as ready.

**`busy` is alive, not dead.** `health_check` never waits on the write lock: while a write is
pending or in progress — above all a long `knowledge_rebuild_from_wal` — it answers immediately
with `{"ok": true, "healthy": false, "state": "busy", "ready_for_reads": true,
"activity": "rebuilding" | "ingesting" | "writing"}`, and for a rebuild job also `job_id` and
`progress` (mutations replayed, WAL files processed/total, elapsed seconds). A detached ingest job
(`knowledge_process_batch` with `detach: true`, #1039) reports `activity: "ingesting"` with its
`job_id` and `progress` (`done`, `total`, `elapsed_seconds`) for the whole run, which can last
hours, even while it is only extracting and the write lock is free; `knowledge_status` shows the
same fields. Keep polling on `busy`;
**do not restart the service** — a restart mid-rebuild
discards the replay and starts it over, so on a large corpus the rebuild never completes (#612). A
restart also loses a detached ingest job (its committed items stay; the host resubmits the same
batch and sees `job_not_found` for the old id).
Supervisor liveness probes should treat any response with `ok: true` as alive, gate write readiness
on `healthy: true`, and gate read availability on `ready_for_reads: true` (which stays `true` while
`busy`, because reads do not take the write lock). The four outcomes are: `busy` = alive, reads
served, not ready for writes; `healthy` = alive, ready; `degraded` = alive but unusable
(`ready_for_reads: false`); no answer = dead or wedged. See
[ADR-0855](adr/0855-health-check-ready-for-reads.md). Full contract:
[IPC reference: Health check contract](ipc-mcp-reference.md#health-check-contract).

**Loopback TCP shares these semantics.** With `--listen-tcp`, the TCP listener is bound just
before the socket, also before the database opens, so an authenticated TCP client reaches
`health_check` and the recovery methods while the service is degraded, and its requests also queue
until startup work has finished. Poll `health_check` over TCP the same way.

## Upgrading over a service that did not close cleanly

A service that was killed or crashed leaves an lbug log (`<db>.wal`, or `<db>.wal.checkpoint`) that
records loading its own extension files. Before opening the database, the service makes lbug skip
any such record for another extension version, so upgrading needs no manual step and the old files
are left in place ([ADR-1087](adr/1087-neutralise-old-extension-log-records.md)). It logs one line
per skipped file:

```text
liminis-context-graph: not loading an lbug extension built for another version, named in the database log: /opt/lcg/.lbdb/extension/0.21.0/linux_amd64/vector/libvector.lbug_extension
```

lbug then prints `Warning: skipping WAL replay of LOAD EXTENSION '….lcg_skipped___'` and an
`Error:` line for the same file. Both are expected, and may repeat on later starts until the log is
checkpointed.

When a log is rewritten its original is kept beside it as `<db>.wal.lcg-orig` (or
`<db>.wal.checkpoint.lcg-orig`), and removed once the database has opened.

- **A file that remains means a start did not complete.** Start the service again; do not delete it
  first.
- **To roll back to the older version instead,** first copy the database files aside. Rename a
  `.lcg-orig` file back over its log only if that log is still there and there is no `<db>.shadow`
  file; the older version cannot open a rewritten log. **If the log is gone, do not rename the
  backup back:** the new version has already checkpointed those changes into the database, so
  replaying them would apply them twice, and the older version can no longer open the database
  (the storage upgrade is one-way).
- **`Could not set lock on file`** at startup means another process, often the older service, still
  has the database open. Stop it and start again.

## Windows: non-ASCII database paths are refused

On Windows, lcg refuses to open a database whose absolute path contains any non-ASCII character,
for example `C:\Users\José\…` or a folder named `データ`. The service exits at startup, before it
creates, moves or deletes anything, and does not enter degraded mode. The log line is:

```text
liminis-context-graph: FATAL unsupported database path C:\Users\José\project\.lcg\db\liminis.db: it contains non-ASCII characters, which lbug cannot handle on Windows (checkpoints fail and the database may not reopen). Use a workspace or database path with only ASCII characters. See https://github.com/LadybugDB/ladybug/issues/1553
```

The cause is an open bug in LadybugDB,
[LadybugDB/ladybug#1553](https://github.com/LadybugDB/ladybug/issues/1553): the database opens and
accepts writes, then the checkpoint fails, the database refuses further writes and it may not
reopen. Every non-ASCII character is refused, including those in your system's code page. macOS and
Linux are not affected ([ADR-1080](adr/1080-refuse-non-ascii-database-paths-on-windows.md)).

**Troubleshooting.** The message names the path that was refused.

- **Move the workspace to a folder whose whole path is ASCII.** The database is judged after it is
  made absolute, so the default relative path `.lcg/db/liminis.db` is refused when the working
  directory is non-ASCII.
- **Or keep the workspace and move only the database:** set `LCG_DB_PATH` to an absolute ASCII
  path. If a database already exists, stop the service and move every file whose name starts with
  the database file name (`liminis.db`, `liminis.db.wal` and any others) together. If you move the
  whole workspace, the WAL directory (`.lcg/wal`, or `LCG_WAL_DIR`) goes with it.
- **A legacy `.graphiti/` workspace must be moved.** `LCG_DB_PATH` does not help while its migration
  is pending, because migration validates the database at `.lcg/db/liminis.db` under the working
  directory.
- **`lcg-eval graph-integrity`** opens a copy of the database in the temporary folder, which is
  under your user profile by default. If your user name is non-ASCII, set `TMP` to an ASCII folder
  (it takes precedence over `TEMP`).

## Loopback TCP listener: threat model

`--listen-tcp` (issue #1042, [ADR-1042](adr/1042-opt-in-loopback-tcp-listener-token-auth.md))
exists for clients the Unix socket cannot serve, above all sandboxed macOS apps, and replaces the
hand-made `socat` bridge such apps needed. Turning it on changes who can reach the service:

- **Whoever can read the token file can connect, with the full method surface.** Any local
  process, under any user, can open a loopback TCP port; the token is the only gate. An
  authenticated connection can call every method a socket client can (reads, writes, admin,
  `knowledge_query_cypher`, `knowledge_close`). There is one token per service and no per-client
  identity. Restrict it the same ways as the socket: `--writable-groups` applies to TCP clients
  identically, and a client that should only read should go through an MCP helper with
  `--scope=read`.
- **The socket's filesystem check does not apply to TCP clients.** The socket is protected by the
  permissions of `.lcg/`; a TCP client is not. Keep the token file `0600` and in a directory only
  the intended users can read. The service refuses to start with a token file that other users can
  read, and never tightens it for you, because it may already have been read.
- **No TLS.** The listener accepts only loopback addresses (`127.0.0.0/8`, `::1`) and never binds
  a wildcard or a network interface, so traffic never leaves the machine. Remote access is not
  supported.
- **Browsers and DNS rebinding are refused.** A web page can make a browser send a request to
  `127.0.0.1:<port>`, including through a DNS-rebinding hostname. The first line of every TCP
  connection must be a JSON `auth` request carrying a proof made with the token, which a page
  cannot read, so a browser's `POST / HTTP/1.1` or `GET /` is refused (`-32008`) and the connection
  closed before anything runs.
- **The token never crosses the connection, and clients authenticate the service.** The
  handshake is a mutual challenge-response (see
  [IPC reference: Loopback TCP](ipc-mcp-reference.md#loopback-tcp-issue-1042)). The server sends a
  fresh nonce. The client answers with an HMAC-SHA256, keyed with the token, of the port it
  dialled and both nonces. The server answers with its own HMAC over its own bound port and both
  nonces, which the client checks before sending any request. So:
  - **A port squatter cannot learn the token or relay a session.** While the service is
    not running (stopped, crashed, or not yet started), any local process can bind its loopback
    port. On its own, a squatter cannot produce a valid server proof, so a client that connects
    to it sends neither the token nor any request, and fails with "endpoint … is not the lcg
    service holding the token". What it sees, a client nonce and a proof bound to its own nonce,
    cannot be turned into the token or replayed, since the service greets every connection with a
    fresh nonce. **Both proofs also cover the port.** The client uses the port it dialled, the
    service its own bound port. So a squatter that relays the handshake to the real service on
    another port fails: the service refuses the client's proof (`auth_failed`), and a proof from
    the service would not match the port the client dialled. The usual way this would arise is a
    port-`0` service that crashed and was restarted on a new port, while a client still dials the
    old port from a stale endpoint file; that client now gets an authentication failure, not a
    relayed session. **Residual:** only the port is bound, not the address. A relay on the same
    port at another loopback address (a stale file naming `127.0.0.2:P` while the service now
    listens on `127.0.0.1:P`) is not detected. A fixed address and port, as recommended for
    sandboxed apps, rules this out; with port `0`, re-read the endpoint file before every dial.
  - **What remains.** A squatter can still make a client fail to connect while it holds the port.
    It can also observe that a client tried to connect. A fixed port or a stale endpoint file
    makes the port easy to find, so running the service under a supervisor that restarts it at
    once (a LaunchAgent or systemd unit) still keeps the port from being free for long.
  - **The service holds the token itself.** It needs the token to compute HMACs, so it keeps it
    in memory for its lifetime (never logged, never sent). Anyone who can read the daemon's
    memory can already read its token file.
  - **Requests after the handshake are not encrypted or MAC'd.** The handshake authenticates the
    peer at connect time, not each message. Apart from the residual relay case above, only a process that
    can read loopback traffic or the service's memory could see or alter later traffic, and such
    a process can already read the token file.
  - **Clients must check the server proof.** The bundled attached helper (`--connect tcp://…`)
    does. A hand-written client that skips the check also sends its *requests* to a squatter that
    answers by itself; it still never sends the token. A client that proves for a port other than
    the one it dialled loses the relay protection.
- **Unauthenticated connections are bounded, which lets a local process block the listener.**
  Before authenticating, a connection may send one line of at most 4096 bytes, within 10 seconds,
  and at most 64 connections may be waiting at once (more are closed at accept and logged as
  `auth_backlog`). The cap is one pool for the whole listener, so any local process, under any
  user and without the token, can hold all 64 slots by opening idle connections and reopening
  them every 10 seconds. While it does, every other TCP client, including the intended app and
  its MCP helper, is refused at accept. It cannot read or change anything, and the listener
  recovers when it stops; the Unix socket is unaffected. A run of `auth_backlog` lines in the log
  is the sign. A wrong token closes the connection. Retries are not rate-limited; a generated
  token carries 256 random bits, so guessing it is not a practical attack (a hand-written token
  should be as long and random).
- **Refusals are logged, never the token.** Each refused connection is logged as
  `tcp connection from <peer> refused: <reason>` (`auth_required`, `auth_failed`, `auth_timeout`,
  `closed_before_auth`, `auth_backlog`). Neither the expected nor a presented token is ever logged,
  put in an error, or written to the endpoint file.
- **The refusal log is rate-limited.** Any local process can open and close connections in a
  tight loop without the token, so the daemon logs at most 10 refusal lines per 10-second window.
  The rest are counted by reason and reported as one summary line
  (`further tcp connection refusals not logged individually … auth_backlog=N …`) at the first
  refusal of a later window. A flood therefore cannot grow a file-backed stderr log at the
  attacker's connection rate; a summary line is itself the sign of one. The counts are not
  flushed on a timer or at shutdown: if a flood stops and no later refusal arrives, its
  suppressed refusals are never logged, so ten refusal lines in one window can be the only trace
  of a larger flood.

**Rotating the token.** The token is read once at startup and kept across restarts. To rotate:

1. Stop the service.
2. Delete the token file (a new one is generated at the next start), or write your own:
   `umask 077; openssl rand -hex 32 > .lcg/service.token`.
3. Start the service, and give clients the new token (they re-read the file; an attached
   `--connect tcp://…` helper re-reads it on every dial).

Connections authenticated before the restart are closed by it; after it, the old token is refused
with `auth_failed`. The service does not watch the file: replacing it while the service runs has
no effect until a restart.

**Confirming it is off.** Without `--listen-tcp` and `LCG_LISTEN_TCP`, the service binds no TCP
port and creates no token or endpoint file. The startup log has a `listening on tcp …` line only
when the listener is on, and `.lcg/service.tcp.json` exists only while it runs. The
`tcp_listener` feature in `knowledge_capabilities` reports that the build supports the listener,
not that it is enabled.

**A machine-wide service for several clients.** Run one daemon from a fixed location rather than a
per-project working directory, so every client finds it:

```sh
export LCG_SOCKET_PATH="$HOME/.lcg/service.sock"     # socket
#  → token file    $HOME/.lcg/service.token          (beside the socket by default)
#  → endpoint file $HOME/.lcg/service.tcp.json       (always beside the socket)
liminis-context-graph --listen-tcp 127.0.0.1:44100
```

The database and WAL still default to `.lcg/` under the working directory, so also set
`LCG_DB_PATH` and `LCG_WAL_DIR` (or start the daemon from the directory that holds the workspace).
Use a **fixed port** when a client cannot read the endpoint file (a sandboxed app) or is an
attached MCP helper (`--connect tcp://127.0.0.1:44100`), since port `0` changes on each restart.
To let a sandboxed app read the token, put the token file where the app may read it with
`--tcp-token-file` (see the [integrator guide](integrator-guide.md#sandboxed-macos-apps-replacing-a-socat-bridge)).
Supervising the daemon (a LaunchAgent, a systemd user unit) is up to you; a LaunchAgent's
`ProgramArguments` would carry the same flags and its `EnvironmentVariables` the same variables.

## Memory sizing in containers

By default lbug sizes its buffer pool at roughly 80% of system memory and its worker count from the
host's CPUs. On a dedicated machine that is fine; in a memory-limited container that also hosts an
embedder sidecar and the host application it leaves too little for everything else. The pool grows
with the working set, so the failure is latent: a deployment can run for weeks and then be
OOM-killed once the graph is big enough — most visibly during a full WAL rebuild on first start.
Because every restart begins the rebuild again, the service never becomes ready and
`health_check` reports `busy` / `rebuilding` indefinitely (see
[`busy` is alive, not dead](#self-healing-and-degraded-mode) and #612). Quadrupling the container
memory only moves the failure point; bounding the pool fixes it.

Set [`LCG_BUFFER_POOL_BYTES`](configuration.md) (and optionally `LCG_MAX_THREADS`) to bound lbug:

```sh
LCG_BUFFER_POOL_BYTES=2GiB LCG_MAX_THREADS=2 liminis-context-graph ...
```

- **Sizing.** Start with a container limit of **pool size + about 1.5 GB**, e.g. a 2 GiB pool in a
  3.5 GB container. That headroom is a starting recommendation, not a guarantee: the real figure
  depends on your embedder sidecar and host application. A graph larger than the pool still
  rebuilds — more slowly, because pages are evicted and re-read — but without growing past the
  bound.
- **Verify.** The startup log shows what was applied: `lbug buffer pool: 2.0 GiB (...)`. It says
  `default (lbug auto: ~80% of system memory)` when the variable is unset.
- **The memory peak is the first start after an lbug version change.** That start rebuilds the
  full-text-search index and is the most memory-hungry operation the service performs. Size (or
  temporarily raise) the container for it before upgrading, not after the first OOM.
- **Invalid values are fatal.** A mistyped value (`2 gigs`, `0`, empty) exits at startup, before
  any database is opened. It does not fall back to the default, which would reintroduce the
  failure this setting exists to prevent.
- **Too small a pool.** lbug enforces its own minimum; if it refuses to open, the error names
  `LCG_BUFFER_POOL_BYTES` and the configured value. Raise or unset the variable.
- **It applies everywhere the DB is opened**, including recovery, rebuild, `knowledge_clear_all` and
  the validation open performed by workspace migration — a very small pool can therefore also fail
  a migration.

## `knowledge_status` health fields

Beyond the [ontology summary](ontology.md#knowledge_status-summary), `knowledge_status` reports:

**`episode_breakdown`** (opt-in, issue #884, [ADR-0884](adr/0884-status-episode-breakdown-opt-in.md)) —
call `knowledge_status` with `{"include_episode_breakdown": true}` to get, per group, the `live`,
`superseded` and `pending` episode counts and the `only_superseded_entities` / `only_superseded_edges`
counts (the part of the graph a future prune could reclaim). To evaluate the first
ADR-0828 (superseded-episode retention) reopening trigger, read
`episode_breakdown.groups[]` and compute `superseded / live` for each group: above `2` the
question of pruning superseded episodes is reopened. It is off by default because it scans every
episode, `MENTIONS` edge and edge under the read lock (writers wait); use it for a periodic check,
not in a polling loop. `null` with `episode_breakdown_unavailable` means it could not be computed
(degraded, not queryable, or a scan error). See the
[reference](ipc-mcp-reference.md) for the field semantics and caveats.

**`dedup_mode`** (string, always present, including when degraded) — what protects the graph from
wrong embedding-path merges during extraction, beyond the cosine threshold (issue #652,
[ADR-0652](adr/0652-llm-verified-extraction-dedup-via-extractor.md)). `"veto-only"`: the
deterministic identifier-mismatch veto ([ADR-0650](adr/0650-identifier-mismatch-veto-for-extraction-dedup.md))
is the only check, so any candidate that passes it merges. `"llm-verified"`: the configured
extractor additionally judges each surviving candidate (`LCG_DEDUP_LLM`, off by default). If
`LCG_DEDUP_LLM` is on but no extraction provider is configured the field reads `"veto-only"` and
startup logged a warning. The same mode is logged once at startup as `dedup: mode=…`; per-chunk
path counts are on `knowledge_process_chunk`'s `dedup_paths`.

**`consolidation_concurrency`** (integer 1–32, always present, including when degraded) — the
effective `LCG_CONSOLIDATION_CONCURRENCY` (issue #1012,
[ADR-1012](adr/1012-concurrent-consolidation-of-distinct-entities.md)): how many summary
consolidations for different entities one unit's resolution step runs at once. It is read when
the status call runs, the same way the next unit will read it, so it confirms what a change to the
variable will do. The graph never depends on it. If consolidation calls per minute stay flat on a
rebuild while units merge into several entities, check this first; if the backend is
throttling (429/503/529), the extractor retries with backoff (`LCG_EXTRACTION_RETRIES`) and reports each
retry as an `llm_retry` event ([Telemetry](telemetry.md#llm_retry)); a steady stream of them, or any
`give_up`, means lowering this or `LCG_EXTRACTION_CONCURRENCY`, since a consolidation that still fails
after its retries falls back to the bounded merge.

The veto also keeps distinct short all-caps codes apart (issue #666,
[ADR-0666](adr/0666-exact-graph-match-and-uuid-self-loop-guard.md)): `ACDS` / `ACDM`, `UK` / `USA`
and `US Army` / `UK Army` never merge by embedding. A token counts as a code when it is 2–6
uppercase letters (not a Roman numeral) in the name as written, and the veto fires only when
*each* name has a code the other lacks, so acronym/expansion aliases (`IBM` /
`International Business Machines`) and case variants (`NASA` / `nasa`) still merge. Known gaps,
left to the embedding and `LCG_DEDUP_LLM`: a shout-case name against a lone mixed-case one
(`Acme` vs `ACDM`) and codes longer than six letters.

**`indices_built`** (boolean) — whether the entity/relationship FTS + HNSW search indices are
currently built and reflect the graph's current contents. The service builds these indices
**eagerly at startup** — immediately after schema init on a fresh DB, or as part of
self-recovery after a WAL-corruption auto-heal — before the socket accepts any request, so
`indices_built` is normally `true` from the very first `knowledge_status` call onward (see
[ADR-0036](adr/0036-eager-index-build-at-startup.md)). A genuine build failure during that eager
startup build fails startup outright rather than silently leaving indices unbuilt.

A runtime recovery — any `knowledge_recover` strategy (`drop_lbug_wal`,
`rebuild_from_workspace_wal`, `restore_from_backup`) or `knowledge_recover_full` — also leaves
`indices_built` correctly `true` on success: `drop_lbug_wal`/`restore_from_backup` reopen an
already-indexed checkpoint or backup, while `rebuild_from_workspace_wal`/`knowledge_recover_full`
explicitly rebuild the indices before reporting success. Every strategy first closes the live
database, waiting up to 10 seconds for reads in flight (it reports failure rather than move files
under them), and reopens it if the strategy fails. While it waits and works, other requests are
refused as if the database were unavailable, including when the strategy then gives up because the
database stayed busy, so run a recovery against a healthy service when it is idle. Failure handling differs by strategy:
`rebuild_from_workspace_wal` and `knowledge_recover_full` invalidate indices as part of the
attempt, so a failure that aborts before the rebuild completes leaves the flag `false` rather than
reporting stale readiness; `drop_lbug_wal` and `restore_from_backup` never touch indices, so a
failed call leaves the flag at whatever it was before the attempt.

`indices_built` still goes back to `false` in narrower, later situations: after
`knowledge_clear_all`, or if a post-rebuild index build genuinely fails (as opposed to the
common, harmless "already built" case). In those cases `false` does not mean search or ingest
is broken — `knowledge_find_entities`/`knowledge_find_relationships`, and the ingest
hybrid-dedup path used once a `group_id` passes the dedup threshold, all auto-heal by
transparently rebuilding indices and retrying on their first call after a `false` state. The
field exists so a caller can *observe* readiness proactively instead of discovering it only via
a search or ingest attempt. The same field appears on `knowledge_rebuild_from_wal`'s result (and
on `knowledge_rebuild_status`'s `result` for the background-job path) for the specific rebuild
that produced it; it is omitted from dry-run rebuild results, since a dry run never touches
indices.

**`lookup_key_backfill_ok`** (boolean, issue #491) — appears alongside `indices_built` on the
same two rebuild result shapes (`knowledge_rebuild_from_wal`'s result and
`knowledge_rebuild_status`'s `result`), also omitted on dry-run for the same reason. It reports
whether *that specific rebuild's* `Entity.lookup_key` backfill succeeded — independently of
`indices_built`, which tracks only the FTS/HNSW index build and never reflects a backfill
failure (see `name_index_trusted` below for why that scoping is deliberate). A rebuild can report
`indices_built: true` and `lookup_key_backfill_ok: false` in the same result: the index build and
the backfill are separate steps, and one can succeed while the other fails. Use this field to
learn a given rebuild's backfill outcome directly from its own result, without a follow-up
`knowledge_status` call; use `name_index_trusted` (below) for the current global/cumulative
backfill health, independent of any specific rebuild.

**Key format and the kind migration (issue #615).** `Entity.lookup_key` is `group_id ␟ kind ␟
lower(trim(name))` (U+001F separators; `kind` defaults to `Entity`), so same-named entities of
different kinds coexist ([ADR-0615](adr/0615-kind-scoped-entity-identity.md)). It is a *derived*
value: it is stripped from every WAL record at write time and recomputed on replay, and any
`lookup_key` in an older WAL is ignored. On the first start after upgrading, `schema::migrate` adds
`Entity.kind`, and a one-time backfill (persisted under the `SchemaState` key
`entity_kind_lookup_key_v2`) sets every existing row's kind to `Entity` and re-keys it — an O(N)
pass, one statement per row. The post-replay backfill after every rebuild/recovery covers
`kind IS NULL OR lookup_key IS NULL`. **Downgrade is unsupported:** a pre-#615 binary cannot replay
a WAL written after this change.

**The aliases column and downgrade (issue #959).** On the first start after upgrading to the release
that ships entity aliases (a minor release), `schema::migrate` adds the nullable `Entity.aliases`
column with the same probe-then-`ALTER` step as the other additive columns. There is no backfill:
NULL reads as an empty list, so an existing database opens and every entity reads `aliases: []`,
and a WAL written before the change replays with empty aliases. An entity with aliases is logged
with a statement that names the column; an entity without is logged exactly as before, so a graph
that never gets an alias keeps a WAL an older binary can rebuild from. **Once any alias exists,
downgrade is unsupported:** an older binary cannot rebuild from that WAL or from a
`knowledge_dump_wal` of the graph, because the `CREATE`/`MERGE` naming `aliases` fails to prepare
and batched replay drops every row sharing the template (the same property as the `source_file` and
`origin` columns, [ADR-0853](adr/0853-episode-source-identity-and-exact-source-matching.md) §7). Rebuilding from a WAL that
predates the aliases is safe. See [ADR-0959](adr/0959-entity-aliases.md).

Per-chunk alias resolution is visible in `knowledge_process_chunk`'s `dedup_paths.alias` and
`dedup_paths.alias_ambiguous`. A rising `alias_ambiguous` means two entities hold the same alias;
find them with `knowledge_list_entities` (`fields` includes `aliases`) and merge the duplicates with
`knowledge_merge_entities`.

Concurrent ingests re-check new entities under the write lock at commit
([ADR-1005](adr/1005-commit-time-exact-name-re-resolution.md)). `dedup_paths.commit_rebind` counts
new entities bound to an entity a concurrent ingest had just created, so no exact-name duplicate was
made; it is `0` for one request at a time. A non-zero `dedup_paths.commit_rebind_ambiguous` means
two or more committed entities already hold the name or alias (existing duplicates): nothing was
bound, a further entity was inserted, and the duplicates are worth merging with
`knowledge_merge_entities`. Near-duplicates that only embedding similarity or the LLM judge would
catch can still be created by concurrent ingests.

**`name_index_trusted`** (boolean) and **`name_index_fallback_scans`** (integer) — field names
kept for wire compatibility, but re-backed by the `Entity.lookup_key` secondary ART index
([ADR-0221](adr/0221-secondary-art-index-for-entity-name-lookup.md), which supersedes the
in-process `NameIndex` accelerator these fields originally described
([ADR-0038](adr/0038-in-process-name-index.md))). Case-insensitive entity name lookups are now
served directly by the database, so there is no in-process copy to rebuild — a raw-Cypher
mutation via `knowledge_query_cypher` no longer affects either field, unlike the pre-#221
design. `name_index_trusted` instead reports whether the one-shot `lookup_key` backfill migration
completed without error (`schema::migrate`, and the equivalent post-WAL-rebuild/recovery backfill
passes); it is `true` by default (nothing to migrate on a fresh database) and only goes back to
`true` once a subsequent migration/backfill attempt succeeds. `name_index_fallback_scans` keeps
its prior meaning exactly: it counts how many times an endpoint-existence lookup (the "does this
entity exist anywhere in the group" check used during edge-endpoint resolution) missed the index
— now specifically signaling a `lookup_key` value that is NULL or stale, most likely from an
out-of-band write via the `cypher` MCP scope or a second process — and fell back to a bounded
database scan, which also self-heals the row's `lookup_key` on a hit. Both fields are `null`
while the service is degraded (no connected database). A rising `name_index_fallback_scans`
count, or a `name_index_trusted: false` that doesn't clear on its own, signals `lookup_key`
staleness worth investigating — see
[ADR-0221](adr/0221-secondary-art-index-for-entity-name-lookup.md) for the mechanism.

**`fts_repair_count`** (integer) and **`fts_last_repair_unix_ms`** (integer or `null`) — how many
times, since this process opened the database, a write hit a stale-index error and the service
rebuilt all three FTS indexes and retried that statement once, and when the last such repair
finished (Unix ms; `null` if none). The error reads `Detected a stale string primary-key hash index
entry (issue #1092) …` on lbug 0.23 and later, and `FTS index '<idx>' is inconsistent` on older
versions. Both are `null` while the service is degraded. A
non-zero count means a residual FTS inconsistency that the startup marker did not catch was
detected and repaired (the classifier matches the error text, not its cause, so it does not by
itself identify a version mismatch); it normally does not recur. The one-time startup rebuild (marker `fts_built_by_lbug` in
`SchemaState`) is *not* counted here; it is logged on stderr
(`rebuilding full-text (FTS) indexes: they were not built by this lbug version`) and its time is
proportional to corpus size. See
[ADR-0649](adr/0649-fts-index-rebuild-on-lbug-version-change.md).

**Troubleshooting `Detected a stale string primary-key hash index entry (issue #1092) …` and
`FTS index '<idx>' is inconsistent`.** Both are raised by a delete/update on a row whose non-ASCII
term is missing from an FTS index built by lbug 0.20 (0.15.x and earlier): the first wording comes
from lbug 0.23 and later, the second from older versions. The first can also name a table that is
not an FTS index; rebuilding the FTS indexes does not help there, so the service returns the
engine's error after its one retry, and the message says what to recreate. Releases after
0.16.2 rebuild the indexes automatically on first start. On 0.16.0–0.16.2, drop **all three** (not just
the named one) with `CALL DROP_FTS_INDEX('Entity','node_name_and_summary')`,
`CALL DROP_FTS_INDEX('RelatesToNode_','edge_name_and_fact')` and
`CALL DROP_FTS_INDEX('Episodic','episode_content')`, then call `knowledge_build_indices`.

**`wal_groups`** (issue #378) — an additive map, keyed by `group_id`, of every group that
currently has a WAL directory, each entry shaped like the flat `wal` object below
(`{applied_seq, max_seq, generation, generation_status, hydration_status, embedding_model,
embedding_dim, embedding_model_status, zero_vector_rows}` — the embedding fields added by issue
#440, mirroring each group's own embedding identity the same way `generation` is already mirrored
per group, and `zero_vector_rows` by issue #808, see
[below](#embedding-failures-during-replay-retry-and-the-zero-vector-record)). This is
the multi-group view; the flat
`wal.applied_seq`/`wal.max_seq`/`wal.generation`/`wal.generation_status`/`wal.hydration_status`/`wal.embedding_model`/`wal.embedding_dim`/`wal.embedding_model_status`
fields described next remain present and
**pinned specifically to the default `"liminis"` group**, unchanged in meaning from a pre-378
single-group deployment — a caller that only reads the flat fields (e.g. an existing integration
written before this issue) needs no change. If the default group has no WAL directory at all
(e.g. a pure replica that has only ever hydrated non-default groups), the flat fields report
`null`/absent rather than an error — a documented signal that this instance has no default group,
not a broken or un-hydrated instance. Do not confuse "not in `wal_groups`" with "at position 0": a
group present in the map with `applied_seq: 0` has a directory and a known position; a group
absent from the map entirely has no WAL directory yet.

**`wal.applied_seq`** and **`wal.max_seq`** (issue #353; scoped to the default group by issue
#378) — let a caller decide, from a single `knowledge_status` call and an integer comparison,
whether its local DB is already consistent with the default group's WAL, needs an incremental
resume, or needs a full rebuild. `wal.applied_seq` is read from a persisted DB row on every call —
never cached in memory, so the value survives a service restart. `wal.max_seq` always reports the
true highest `seq` actually present on disk for the default group (or
`None`/`null` if the WAL is empty or unconfigured); an externally-updated WAL (e.g. a distributed,
git-published WAL pulled by another process) is observed on the very next call, at worst after one
reconciling full scan (issue #375). In the common case it's computed from a small manifest sidecar
(`<wal_dir>/.wal-bounds.json`) rather than by rereading every `.jsonl` file in the WAL directory on
every call — see [ADR-0375](adr/0375-wal-max-seq-bounds-manifest.md) for the caching mechanism and
why an earlier "never cached" design was revised. The same manifest and fast path also back
`wal_min_seq`, so `knowledge_wal_mark_list`'s reachability check (below) does not scale with WAL
file count either.

**`wal.generation`** (issue #387; also scoped to the default group, and mirrored per-group inside
`wal_groups`) — the group's current **on-disk (source-side)** generation, read from
`.wal-generation.json` alongside the same `wal_max_seq` machinery above, so reporting it costs
nothing beyond what `applied_seq`/`max_seq` already pay (no new full-directory scan). This is
deliberately the on-disk value, not lcg's own DB-recorded consumer-side position — an external
consumer (e.g. orac) compares this against its *own* bookkeeping to answer "is this the same
stream I was tracking?", the same on-disk-authoritative role `max_seq` already plays. `null` means
the stream currently has no generation recorded — its own `generation_status` (next) says whether
that is "no stream yet" or "unknown" (both used to collapse indistinguishably to this same `null`,
issue #414). Opaque: compare for equality only, never interpret or order it. lcg's own
internally-recorded generation (paired with its own `applied_seq`, and what
`knowledge_rebuild_from_wal`'s reset detection actually compares against) is not surfaced by
`knowledge_status` at all — it is a purely internal bookkeeping value with no separate
consumer-facing use.

**`wal.generation_status`** (issue #414; also scoped to the default group, and mirrored per-group
inside `wal_groups`) — a sibling string field alongside `generation`, classifying why `generation`
reads the way it does, since `generation: null` alone cannot distinguish "no stream" from "stream,
but generation unknown." Pure classification of `max_seq`/`generation`, no new I/O:

| `generation_status` | meaning |
|---|---|
| `"not_applicable"` | no WAL stream exists yet for this group (no `*.jsonl` content, no generation record) |
| `"unknown"` | a stream exists (`*.jsonl` content is present) but its generation is currently unrecoverable — missing or corrupt `.wal-generation.json`, most commonly because a publish step dropped the dot-namespace (see [Publishing a WAL stream](#publishing-a-wal-stream-issue-414) above) |
| `"known"` | a stream exists with a recorded generation — including a freshly-minted, still-empty stream (`max_seq: null`, `generation` non-null) |

`generation_status: "unknown"` is exactly the condition that makes `knowledge_rebuild_from_wal`
refuse once a position has been recorded for that group (see Unknown-generation refusal above) —
checking this field before calling rebuild lets an operator see the condition coming rather than
discovering it as an abrupt failure.

**`wal.hydration_status`** (issue #456; also scoped to the default group, and mirrored per-group
inside `wal_groups`) — a sibling string field alongside `applied_seq`/`max_seq`, classifying
whether the group's database contents are caught up with its WAL, so a caller no longer needs to
compare the two fields itself to tell "genuinely empty" apart from "not yet hydrated." Pure
comparison of `applied_seq`/`max_seq`, no new I/O — an absent or never-backfilled `applied_seq` is
treated as `0` for the comparison:

| `hydration_status` | meaning |
|---|---|
| `"not_applicable"` | the group has no WAL content at all (`max_seq` is zero or absent) — there is nothing to be behind on, regardless of `applied_seq` |
| `"wal_ahead"` | the WAL holds content the database has not applied (`max_seq` is nonzero and exceeds the effective `applied_seq`) — this is the state that motivated the issue: a wiped or fresh database beside a populated WAL directory must not be mistaken for an authoritative empty corpus |
| `"hydrated"` | the database is caught up with its WAL (`applied_seq >= max_seq`, and `max_seq` is nonzero) — this includes `applied_seq > max_seq` (e.g. following a generation reset elsewhere), which is deliberately classified as caught-up rather than as a distinct anomaly state |

**Known narrow limitation**: `max_seq` is 0-indexed (a group's very first WAL write has `seq: 0`),
so a group whose entire WAL history is exactly one entry has `max_seq == 0` — indistinguishable,
via `max_seq` alone, from "no content at all," and reported as `"not_applicable"`. This is the one
case where a wiped-DB-beside-a-populated-WAL condition (the state this field exists to surface) can
go unreported; it resolves itself once the group's WAL receives a second write. See the
`wal_hydration_status` doc comment in `handlers.rs` for why this can't be resolved by classifying
`max_seq == 0` as content-bearing instead — `applied_seq == 0` is itself an overloaded sentinel for
both "nothing ever applied" and "genuinely caught up through seq 0," so doing so would trade this
narrow false `"not_applicable"` for an equally narrow but more actively misleading false
`"hydrated"` in the same colliding case.

`hydration_status` does not change `health_check`'s `healthy`/`degraded` determination in any
way: a `wal_ahead` group is a normal, fully-queryable state from the process's own point of view
(it can still serve reads over whatever content it does hold) — the hydration question is per-group
data state, not process health, and is answered here rather than by `health_check`.

**`wal.embedding_model`, `wal.embedding_dim`, and `wal.embedding_model_status`** (issue #440;
scoped to the default group, and mirrored per-group inside `wal_groups`) — report the embedding
model identity under which the group's *currently-applied* vectors were computed, alongside
`applied_seq`/`generation` in the same `WalPosition` row (no extra query). This is distinct from
replay reconstructing a graph from a WAL captured under a different embedder: replay
(`knowledge_rebuild_from_wal`, `knowledge_recover` with any strategy that replays WAL content, and
startup WAL-corruption self-recovery) always **recomputes** each embedding vector from its
co-located source text (`name`/`fact`/`content`/`summary`) using the *currently running* embedder
— it never binds a value found in the WAL record (issue #526), even for an older WAL captured
before this change: the presence of a stored vector in an older record changes nothing, since
replay never reads it. This is what makes upgrading the embedder self-healing (rebuild, and search
stays consistent) and a published stream's vectors irrelevant to hydrating it (see "Publishing a
WAL stream" above).

A record with no co-located source text to recompute from — the one open gap this model
identifies explicitly rather than papering over (issue #526's FR-005) — is handled one of two
ways, depending on the record's shape: a mutation that exists for no purpose other than writing
that one vector (a "vector-only `SET`") is skipped entirely, preserving whatever the entity's own
create record already computed for that column, since overwriting it with a placeholder would only
degrade it (counted in `ReplayStats::embeddings_skip_rows`); any other record — most commonly the
node/edge's own creation, which must still happen — gets a same-dimension zero vector instead, so
the entity is never silently dropped from the rebuilt graph. Recomputation failing for a record
that *does* have source text (embedder unreachable, or a recomputed vector whose length or
finiteness makes it unbindable) is treated the same way as missing text: skip-or-zero-fill per the
same rule. Both the no-text and the recompute-failure cases are counted in
`ReplayStats::embeddings_recompute_skipped_no_text`/`embeddings_recompute_failed` respectively, so
each is distinguishable from the other and from an ordinary clean recompute.

`embedding_model_status` classifies the comparison between the recorded identity and the
*currently running* embedder's own `(embedding_model, embedding_dim)` (the top-level fields also
present on `knowledge_status`) — independent of whether a replay has happened in this session, so
a restart under a different embedder is caught regardless of whether the group has ever been
rebuilt. `WalPosition.embedding_model`/`embedding_dim` are re-derived from the running embedder
and re-stamped on **every** successful WAL-position advance — a full replay/rebuild, and every
ordinary write (`add_episode`, assertion/merge/rebind/correction handlers, backfill, canonicalize,
reprocess) alike — the same "re-derived and persisted on every write" treatment `generation`
already gets, not something limited to replay call sites. This is a best-effort marker, not a
full-graph audit: a write stamps the identity of the embedder that *ran* it, not a claim that
every vector currently in the group was computed under that identity — a group that changed
embedders mid-life without an intervening full rebuild can still carry some stale, un-recomputed
vectors from before the change even while `embedding_model_status` reads `"match"` (the status
reflects the most recent write's embedder, and a delete/correction/relabel write stamps the
running identity the same way a content-embedding write does, even though it touched no vector
itself). The one case still uncovered is genuinely fresh: a group with an `applied_seq` recorded
before this issue shipped (or via a caller with recompute unavailable) shows `"unknown"` until its
next write or an explicit rebuild — never a false `"match"`.

| `embedding_model_status` | meaning |
|---|---|
| `"not_applicable"` | nothing has ever been applied for this group (`applied_seq` itself is `null`) |
| `"unknown"` | a position is recorded, but no embedding identity was recorded alongside it — a pre-#440 write, or a rebuild whose recompute attempts failed |
| `"match"` | the recorded identity equals the running embedder's `(model, dim, document prefix)` |
| `"mismatch"` | the recorded identity differs from the running embedder's — by model name, by dimension (e.g. a `LCG_EMBEDDING_DIM` override under the same model name still counts), by **document prefix** (issue #790), or any combination |

**Document prefix (issue #790).** The identity also records the *document* prefix of the
[instruction profile](configuration.md#embedding-instruction-profiles) (`wal.embedding_doc_prefix`,
also per group in `wal_groups`; `knowledge_status.embedding_instructions` shows the profile and
both prefixes in effect). An absent recorded prefix — every row written before #790 — is read as
the empty prefix, so upgrading under profile `none` is a `"match"`. The *query* prefix is not part
of identity: changing it never produces a mismatch and needs no re-embed. Unlike model name and
dimension, a recorded document prefix is **not** re-stamped by ordinary writes: after
`none` → `nomic-v1.5` the status stays `"mismatch"` through live writes until a rebuild
(`knowledge_rebuild_from_wal` / `rebuild_from_workspace_wal`) recomputes every vector under the new
prefix and records it, so old- and new-prefix vectors are never silently reported as one
consistent index. The same holds for a group with applied content but no recorded identity (pre-#440,
or cleared by a replay whose recompute failed): its vectors can only have been produced unprefixed,
so a live write does not claim a non-empty document prefix for it either.

A `"mismatch"` is never a hard failure — it is deliberately self-healing, the same way a
`generation` mismatch triggers a full replay rather than refusing outright: the fix is to rebuild
(`knowledge_rebuild_from_wal`), which recomputes every vector it can under the now-running embedder
and updates the recorded identity to match — but only if no recompute *attempt* actually failed
during that rebuild (e.g. the embedder was unreachable partway through); if one did, the identity
is left unstamped (`"unknown"`) rather than persisted as a `"match"` it can't back up, so a rebuild
that didn't fully succeed never reports a false confirmation. **This remedy applies to a
same-dimension model-name change only.** `knowledge_rebuild_from_wal` operates against the
already-created schema, so when the running embedder's dimension genuinely differs from the one
the database was built with, a recomputed vector's length won't match the stored one, and the
rebuild keeps the stale, wrong-dimension vector (counted under `embeddings_recompute_failed`)
rather than fixing it — it will never report `"match"` for a real dimension change. For that case,
use `knowledge_recover` with `{"strategy": "rebuild_from_workspace_wal"}` instead, which recreates
the database schema at the new dimension before replaying; see
[MCP client config recipes](configuration.md#mcp-client-config-recipes) in Configuration for the
full explanation and worked examples. A row with no co-located source text to recompute from
(`embeddings_recompute_skipped_no_text`, issue #526's FR-002/FR-005) does *not* by itself block the
`"match"` write — that outcome is normal, ongoing WAL shape (e.g. a targeted `SET` that updates
only a vector field, skipped rather than executed so it can't overwrite a real vector with a
placeholder), not evidence the rebuild failed. Until a mismatch is resolved, it is a live signal
that vector search results may be degraded — the previously-active vectors were computed under a
different model than the one now serving queries.

This database-side comparison is the *only* embedding-model-identity mechanism as of issue #526:
an earlier, WAL-side sidecar (`.wal-embedding-model.json`, mirroring `.wal-generation.json`'s
pattern) and its own replay-time `[WAL WARN] embedding-model mismatch: ...` check existed
alongside it (issue #440) but were removed once replay stopped ever binding a stored vector — a
WAL's own claimed write-time identity has nothing left to govern once its stored vectors are never
read. `embedding_model_status` above, comparing the graph's *currently-applied* vectors against
the runner, is what remains; there is no longer a separate way to flag a mismatch at the
write-stream level, independent of whether that stream has actually been replayed into a
database (see "Publishing a WAL stream" above for what this means for a published stream).

The consumer decision, comparing the two fields — check both for `null` before any numeric
comparison. `hydration_status` above is a documented shortcut for the common case, but it treats
an absent/never-backfilled `applied_seq` the same as `0` (per FR-001(b)); it does not distinguish
that from the `applied_seq: null` "position unknown, full rebuild required" row below, which is a
more serious, overriding condition. A caller that needs to detect the unknown-position case
specifically must still check `applied_seq` for `null` itself — `hydration_status` alone is not a
complete substitute for this table:

| `applied_seq` | `max_seq` | Meaning | Action |
|---|---|---|---|
| `null` | any | position unknown | full rebuild |
| any | `null` | WAL empty or unconfigured | nothing to resume from; treat like an empty WAL |
| `N` | `N` (equal) | DB is caught up | none |
| `N` | `M > N` | DB is behind, as a forward extension | incremental resume from `applied_seq + 1` (not `applied_seq` — replay's `from_seq` filter keeps lines with `seq >= from_seq`, so resuming *at* `applied_seq` would re-replay the last-applied line) |
| `N` | `M < N` | DB has advanced beyond what the currently-visible WAL contains (e.g. a corpus reset, or a stale copied-back WAL) — not a forward extension | full rebuild |

A bounded rebuild (`to_seq` set — see [WAL administration](#wal-administration) above) is one
deliberate way to land in the "DB is behind, as a forward extension" row: `applied_seq` reports
the bounded landing point (`<= to_seq`), while `max_seq` still reflects the WAL's true, unbounded
on-disk maximum. This is expected, not a fault to recover from automatically — an incremental
resume covering the gap (or a later unbounded rebuild) reapplies everything the bounded rebuild
excluded, including a previously-excluded bad mutation.

**`applied_seq` has three distinct values, not two — treat them as different types, not points
on a number line:**

- **`null`** — unknown position. Reported when a pre-existing DB has no recorded position and
  the one-time backfill (below) fails to derive one: either a populated DB (has `Entity` or
  `Episodic` content) whose last episode's uuid isn't found in the WAL, or a DB with no
  `Episodic` nodes but surviving `Entity`/relationship content (episode deletion removes only
  the `Episodic` node, never the entities it created, so a graph can be non-empty with zero
  episodes — there is nothing left to derive a position from, but real content to lose track
  of). The documented action is always a full rebuild.
- **`0`** (integer) — a known position: nothing has been applied yet. Reported for a
  fresh/cleared DB (including a pre-existing DB with *no* `Episodic` nodes **and** no
  `Entity`/relationship content either — genuinely nothing to derive a position from and
  nothing to lose track of, so the backfill writes `0` directly without a WAL scan), or
  immediately after `knowledge_clear_all`.
- **A positive integer** — a known, applied WAL position.

Do not treat `null` as if it sorted below `0`. **This distinction is not just a Rust/Python
concern — it changes behavior across languages.** `null < 5` throws or is a type error in Rust
and Python (arithmetic on `null`/`None` isn't defined), which tends to surface the bug
immediately. But in JavaScript, `null < 5` coerces to `true` — a naive port of the "if behind,
resume" comparison silently takes the *incremental resume* branch on an *unknown* position,
skipping the full rebuild the `null` state actually calls for. The same footgun applies to a
`null` `max_seq`: `5 < null` coerces to `false` in JavaScript, so a check written only as
`applied_seq < max_seq` silently falls through neither branch when the WAL is empty or
unconfigured. Check both fields for `null` explicitly, before doing any numeric comparison, in
every client language.

**Upgrading an existing deployment**: a DB populated before this feature existed has content but
no recorded position on its first boot under the new version. Rather than reporting `null` for
that (indistinguishable from a genuinely unknown position, and prone to a client either skipping
a needed rebuild or being unable to tell "empty" from "unknown"), the service backfills a
conservative position on first open, derived from the last `Episodic` node's location in the WAL
(the retroactive episode-cursor mechanism from
[ADR-0026](adr/0026-episode-cursor-wal-resume.md); see [ADR-0353](adr/0353-persist-and-expose-applied-wal-seq.md)
for why this issue persists a cursor for the fast path in addition to ADR-0026's own recovery-time
use of the same mechanism). This backfill runs once at startup and is a no-op on every subsequent
boot once a position is recorded.

### Embedding failures during replay: retry and the zero-vector record

*(Issue #808, [ADR-0808](adr/0808-replay-embed-retry-and-zero-vector-record.md).)* A row whose
embedding could not be computed during replay is stored with a same-dimension **zero vector** and
is invisible to vector search. Two mechanisms limit and expose that:

**Retry with backoff (replay only).** Replay's embedding recompute retries a *transient* embedder
failure — a timeout, a connection reset or broken pipe, HTTP 5xx (including 503) or HTTP 429 —
with exponential backoff and jitter. It never retries a non-transient error (another 4xx, a
wrong-dimension or non-finite vector). When a multi-row window exhausts its retries it is split in
half and the halves retried recursively, so one text the embedder cannot process costs only its
own row. Tune with `LCG_REPLAY_EMBED_RETRIES` (default 4), `LCG_REPLAY_EMBED_BACKOFF_MS` (default
500) and `LCG_REPLAY_EMBED_BACKOFF_MAX_MS` (default 10000); see
[configuration](configuration.md). Live ingest (`add_episode`) does not use this: it has no
zero-vector fallback, an embedder failure fails the ingest.

**Worst-case time.** Each attempt is bounded by `LCG_EMBEDDING_TIMEOUT_MS` (default 30 s). One
request costs at most `(retries + 1) × timeout + Σ backoff`, with the defaults about 150 s + 10 s.
Splitting does not multiply that: a window may spend at most
`(retries + 1) × (depth + 2) + depth` *transiently failing* calls across its whole retry tree,
where `depth = ⌈log₂ rows⌉` (46 for a 64-row window at the defaults; successful and
permanently-failing calls are not counted). When the budget is spent the rest of the window fails
without further calls. If an entire window fails transiently (the embedder is down) the next
window gets one attempt with no retry or split (a permanent error such as a 4xx still splits, to
isolate a poison text), until a window succeeds again, so from then on a dead embedder costs about
one timeout per window — what it cost before #808. The **first** window of a dead-embedder run, and
the first window after each recovery, is not covered by the breaker: it can spend its whole
transient-call budget, up to `budget × LCG_EMBEDDING_TIMEOUT_MS` (46 × 30 s, about 23 minutes, for a
64-row window at the defaults). An intermittent outage can pay that again after every recovery.
Lower `LCG_REPLAY_EMBED_RETRIES` or `LCG_EMBEDDING_TIMEOUT_MS` to shrink it. A cancel or shutdown
during a backoff aborts the window within about 100 ms.

**`wal_groups.<gid>.zero_vector_rows`.** `knowledge_status` reports, per group, how many rows are
currently stored with a fallback zero vector because the embedder failed, with a breakdown by the
column that is zero:

```json
"zero_vector_rows": { "total": 25, "by_kind": { "name": 25, "fact": 0, "summary": 0, "content": 0 } }
```

The field is always present (all zeros when nothing failed), exact however many rows failed (the
per-row log stops after 10), and survives a restart. A non-zero total means vector search is
missing those rows; it does not change `embedding_model_status`, and a later clean run can stamp
the embedding identity while old entries remain — treat `zero_vector_rows` as the authority on
degraded rows. Rows with no source text, and vector-only updates that were skipped (issue #526),
are not counted: they are not failures.

The record is a database table (`EmbeddingZeroRow`), written in the same transaction as the rows
it describes, so it cannot name a row that was rolled back or miss one that was stored. A full
rebuild (`knowledge_rebuild_from_wal` with `force_clear`, or `knowledge_delete_by_group`) resets
it to that rebuild's own failures. An incremental replay that later embeds a recorded row
successfully, or deletes it, clears its entry. "Deletes it" covers a replayed delete that names
the row by a `uuid` param or a `uuids` list, and a replayed group purge (a `gids` list), which
clears the entries of those groups that live on the purged table (an `Episodic` purge clears
`content`, an `Entity` purge `name` and `summary`, a `RelatesToNode_` purge `fact`) and leaves the
other tables' entries alone; a delete of a relationship hop only (`RelatesToNode_` hop
deletes) removes no row, so it leaves entries alone, and a delete by any other shape (for example a
free-form `knowledge_query_cypher` mutation) is not recognised and can leave a stale entry, which
the repair tool removes.

**Repairing them: `knowledge_reembed_missing`.** Once the embedder is healthy again, run
`knowledge_reembed_missing` for the group (admin scope; see the
[tool reference](ipc-mcp-reference.md#repairing-zero-vector-rows-reembed_missing) and
[ADR-0809](adr/0809-reembed-missing-zero-vectors.md)) instead of a full rebuild. It re-embeds
exactly the recorded rows from their stored text, for any of the four kinds, removes each repaired
row from the record, and leaves a failed row recorded so you can run it again. A suggested routine:

1. Read `zero_vector_rows` in `knowledge_status` to see which kinds are affected.
2. Run it with `"dry_run": true` — it reports per-kind `candidates` and does nothing else.
3. Run it for real, at a quiet time. All embedding happens first with the service unaffected; then
   the vector indexes of the affected kinds are dropped, written and rebuilt. Those indexes span
   **all** groups, so for that window writes are blocked everywhere and vector search for every
   group waits for the rebuild — repairing one group is not isolated to that group. A group with
   nothing to repair costs nothing: no index is dropped and no repair write lock is held (removing
   stale record entries takes the write lock only briefly).
4. Check `zero_vector_rows` again. It should be `0`, or equal to the `failed` count if the embedder
   is still flaky.

If an index rebuild fails the result says so (`index_rebuild_errors`) and the next search rebuilds
every index automatically, which takes time proportional to database size. The retry policy is the
`LCG_REPLAY_EMBED_*` settings above. `--writable-groups` applies: an unlisted group is refused.

## Streaming progress

Long operations accept a `_progress_token` and stream progress frames before the terminal
result — see [Progress notifications](ipc-mcp-reference.md#progress-notifications) for the MCP
bridge and the list of operations that support it.

## Recovery and export tools

`knowledge_dump_wal`, `knowledge_strip_wal_embeddings`, `knowledge_prepare_checkpoint`,
`knowledge_wal_mark_create`, `knowledge_wal_mark_list`, `knowledge_wal_mark_delete`,
`knowledge_rebuild_from_wal`, `knowledge_recover`, and `knowledge_recover_full` are all
`admin`-scope IPC/MCP tools — see
[Scopes](ipc-mcp-reference.md#scopes) for the full admin-scope list and the MCP `--scope` flag.
