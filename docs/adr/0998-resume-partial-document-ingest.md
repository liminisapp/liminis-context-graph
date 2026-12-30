# ADR-0998: Resuming a Partial Document Ingest — Adopt Matching Pending Units, Reclaim the Rest at Commit

**Status**: Accepted
**Date**: 2026-12-02
**Issue**: #998 (implements community report #996)
**Amends**: [ADR-0785](0785-document-mode-revisions-and-commit-boundary.md) ("Abandoned attempts are not cleaned up", for documents that are resubmitted) and the "units already committed stay in place" wording of [ADR-0914](0914-process-deadline-and-inflight-join.md)

## Context

A `knowledge_process_document` call that hits `deadline_ms` (or is cancelled) leaves the units it
already extracted **pending**: written, stamped with a revision that never commits. The next call
for the document builds its baseline from *committed* episodes only and mints a new revision, so it
extracts every added or changed unit again. A document that cannot finish inside one deadline
therefore never finishes, however often it is retried, and every attempt leaves another set of
pending episodes, nodes and edges that nothing reclaims. #996 measured it on a real Recreate (~2,400
notes, strict ontology): ten 9–19 KB documents failed all 20 retries over 10.2 hours, each attempt
rewrote 14–17 pending episodes at the same byte offsets, and `knowledge_status` showed 17,020
relationships and 3,379 episodes, mostly abandoned pending rows.

## Decision

A retry **adopts** a pending unit instead of extracting it when every input that shaped its
extraction is unchanged, and the commit **reclaims** the pending rows of earlier attempts it did not
adopt.

### The adoption key

A pending episode of the same `(group_id, doc_id)` is adopted by a unit when all of these match:

| Input | Compared as |
|---|---|
| Unit text | byte-for-byte against the stored `content` |
| Chunk hash | against the stored `chunk_hash` |
| Everything else | one stored hash, `Episodic.extraction_fingerprint` (below) |

The fingerprint is `sha256` over length-prefixed fields: an adoption-format tag and the service
release (`CARGO_PKG_VERSION`, because prompts and extraction logic change between releases); the
**rendered `<DOCUMENT_CONTEXT>`** (title, source path, origin, heading path, document map, part,
table header — the stored columns are not enough to recompute it, which is why it is folded in
rather than compared); the request `attributes` (stamped on every episode); `reference_time` **only
when the client supplied it**; the **ontology** in force (`ontology::content_hash`, `"none"` for no
ontology, so none ↔ some changes it); the **extraction identity**
(`Extractor::extraction_identity`: `anthropic:<model>`, `oai:<model>`, `router:<primary>|<fallback>`
as configured, `test`, `cassette-replay`; a default of `None` for anything that cannot name its
model); and the **embedding identity** (model, dimension, document prefix — the stored
`content_embedding` came from it, ADR-0790).

A pending row with a NULL fingerprint — written before this release, or by an extractor with no
identity — is never adopted, but is still reclaimed. A unit whose current extractor has no identity
has no fingerprint to compare and is always extracted.

**Storage**: one nullable `Episodic.extraction_fingerprint STRING`, added by `schema::migrate`'s
probe-then-`ALTER` list and the `CREATE` DDL (ADR-0959 pattern: nullable, no backfill, **minor**
release, no storage-version bump). Only the document-mode `CREATE` template names it, so chunk-mode
WAL lines stay byte-identical (ADR-0785 FR-019). `dump.rs` carries it appended last, and a rebuild
from a pre-#998 WAL simply has NULLs.

**Why one hash and not columns or an attempt table.** One equality check covers every input, and one
column is the smallest migration. Separate columns would multiply the dump, schema and replay
surface; a per-attempt record cannot exist, because `DocRevision` is written only at commit.

### Why `reference_time` is in the key only when explicit

The handler defaults an omitted `reference_time` to "now", which differs on every call; folding it in
would make a retry that omits it never adopt — exactly #996's client. So the key includes it only
when the client sent one. **Consequence**, accepted: for a client that omits it, an adopted unit keeps
the *first attempt's* `created_at` and `valid_at` (and its edges' default `valid_at`), not the
committing call's. The `ingested_at` of an adopted row is likewise the first attempt's.

### Why adoption is safe

An adopted unit is byte-for-byte the work a fresh extraction would redo under identical inputs: same
text, same context, same ontology and model, same embedder. It was written through the ordinary
per-episode pipeline, so its entities, edges, `MENTIONS` and embedding are already in the graph and
**later units resolve against them exactly as if this call had extracted it** (cross-chunk dedup is a
graph-level Phase B decision, not in-memory state). Adoption is keyed on the unit's own inputs, not
on the baseline, so a document whose committed content moved between attempts adopts correctly: the
commit computes supersession from the *new* baseline.

Honest limits: (1) an adopted unit was extracted *without* the entities units later in the document
contributed in a clean run; Phase B resolution absorbs this, as it already does for any ordering of
units. (2) A Merge decision overwrites `Entity.summary` / `summary_embedding` on a pre-existing
entity; reclaiming the abandoned episode does **not** roll that back, so a summary can differ from
a clean single-attempt ingest. Counts and reads are unaffected. (3) `LlmRouter`'s identity is the
configured `primary|fallback`, not its runtime latch: a retry under the same configuration has the
same chance of being served by the fallback, so a unit the fallback extracted is adoptable.

### The mechanics

- **Plan before writing.** After the baseline read (under the per-document lock) the ingest reads
  the document's pending rows once, then plans every unit of every non-`unchanged` chunk: renders
  its context, computes its fingerprint and takes at most one matching candidate from a pool keyed
  `(chunk_hash, content, fingerprint)`. Candidates are ordered `ingested_at DESC, uuid DESC` — the
  proxy for "most recent attempt", since `revision_id` is a random UUID and an abandoned attempt has
  no `DocRevision` row — and are *removed* when taken, so no episode is adopted twice and identical
  repeated units each consume a distinct one. The plan fixes `total_units`, `units_adopted` and
  `units_to_extract = total − adopted` before the `chunked` frame is sent.
- **The `unchanged` fast path keys on `total_units == 0`**, not on `units_to_extract == 0`: a
  document whose every unit is adoptable still has a revision to commit.
- **Fingerprint written where it is true.** `add_episode_with_opts` completes the stored fingerprint
  against the ontology and extractor *that call extracts with*, so an ontology reload landing
  mid-ingest cannot stamp a fingerprint the unit was not made under.
- **Re-stamp at commit, not at adoption.** An adopted row is untouched until the commit step, so a
  crash leaves it a pending row of the old attempt, adoptable again. At commit it gets a fixed-value,
  uuid-keyed `SET` of `revision_id`, `byte_start`/`byte_end`, `heading_path` and the name-derived
  columns (`name`, `chunk_id`, `source_description`, `source_file`) — an `added` chunk is minted a
  new name on every attempt, so the old one would not match the revision's manifest. Replay is
  idempotent.

### Reclaim: a hard delete, not a supersession

When a revision commits, every pending episode of the same `(group_id, doc_id)` that existed when
the call read its baseline and was not adopted is reclaimed **in the same commit transaction**, with
the ADR-0859 rule: the episodes are `DETACH DELETE`d; an entity survives while any surviving episode
mentions it or any surviving or asserted edge supports it; edges left with no surviving episode, and
edges hopping to a pruned entity, go with them; a surviving edge that cited both a reclaimed and a
surviving episode has the reclaimed uuids stripped from its `episodes` (a fixed-value `SET`).

**Why not supersede with a new reason (`abandoned`).** `knowledge_status` counts are raw
`MATCH … count(*)` over every row, superseded included, so a superseded abandoned row would still be
counted: the acceptance criterion "counts match a clean single-attempt ingest" cannot hold without a
delete. ADR-0785 said pending rows "stay visible to default reads, like superseded episodes"; the
reclaimed ones are now simply gone, and a row that was never believed leaves no belief history to
preserve. The existing `delete_episodes_per_group` body is extracted into a transaction-less helper
(`delete_episodes_in_group`) the document commit calls inside its own `BEGIN`/`COMMIT`; the
hard-delete handlers are a thin wrapper around the same helper.

**The commit's mutations are bucketed by group.** The document group's statements go out as one WAL
chunk in statement order. Pruning an orphan re-checks cross-group pointers
(`rebind_pointers_to_entities`), which writes *other* groups' WAL streams; those are flushed per
owning group, as the hard-delete handler does, and are the reason `--writable-groups` must allow them.
That needs a pruned entity that another group points at, which a pending orphan seldom is.

### Concurrency (FR-010): no in-flight attempt can be reclaimed

`lock_document` is a per-`(AppState, group_id, doc_id)` async mutex taken **before** the baseline
and pending reads and held through the commit and report. So when the pending rows are read, no other
`knowledge_process_document` for the document is in flight in this process, and the rows read are
exactly the earlier attempts'. A client that disconnected is still serialized: a unit in Phase C runs
to completion inside the lock holder. The call's own rows do not exist yet when the set is read, so
they cannot be in it. The lock is in-process; the service is single-process per database. Chunk-mode
writes to the same `doc_id` are not excluded but carry no `revision_id`, so are never pending and never
reclaimed.

### Failure table (extends ADR-0785's)

The commit chunk's order is now: `DocRevision` row → adopted re-stamps → commit stamp (new **and**
adopted uuids) → supersessions → reclaim (delete, prune, edge strip) → carried re-stamps. The reclaim
sits after the commit stamp so a torn tail can leave only un-reclaimed *pending* rows, never a
believed row with an old span.

| Failure point | Live graph | Rebuilt from WAL | Belief for D |
|---|---|---|---|
| deadline or cancel on unit k, retry | units 1..k pending; the retry adopts them | same | before |
| crash between adoption and commit | adopted rows still pending under the old attempt | same; adoptable again | before |
| crash before `COMMIT` | rolled back (nothing re-stamped, reclaimed or stamped) | commit chunk absent | before |
| `COMMIT` done, crash before the WAL flush | after | before (graph ahead of WAL) | never mixed |
| torn tail before the commit stamp | after | `DocRevision` and some re-stamps, adopted rows still pending | before; the next ingest adopts them and commits |
| torn tail after the commit stamp, before or inside the reclaim | after | revision committed; some or all abandoned rows un-reclaimed | after; leftovers are pending and never believed, reclaimed by the document's next commit |

**What is not reclaimed.** A byte-identical resubmission of a committed document returns `unchanged`
and writes nothing, so it does not reclaim leftovers either (including the torn-tail ones above);
they go at the document's next commit. Pending rows of a document that is never resubmitted stay as
they were (a maintenance sweep could follow).

## Consequences

- A document too big for one deadline converges: cumulative extraction across retries is bounded by
  about one extraction of each unit, instead of growing with every retry (SC-008).
- The `-32006` `error.data` for `knowledge_process_document` gains `units_done` and `units_remaining`
  (carried through a new `UnitCountsCell` beside `PhaseCell`); the success result gains `units_adopted`
  and `units_reclaimed` (both `0` on `unchanged`); the `chunked` progress frame's `units_to_extract`
  excludes adopted units and gains `units_adopted`. Feature string `document_resume_partial`.
- Every release invalidates adoption of rows written by another release, by design.
- An extractor with no `extraction_identity` (a test double, an unconfigured one) never adopts; the
  built-in `test` provider and cassette replay name themselves so the deterministic modes resume.
