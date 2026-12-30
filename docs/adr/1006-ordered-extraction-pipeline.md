# ADR-1006: Parallel Extraction With In-Order Commit — Within a Document and Across a Batch

> **Amended by [ADR-1012](1012-concurrent-consolidation-of-distinct-entities.md) (issue #1012):** within one unit's Phase B, summary consolidations of *distinct* entities may run concurrently (`LCG_CONSOLIDATION_CONCURRENCY`, default 4), because none reads another's result. Each entity's chain stays serial in decision order, units still resolve one at a time in order, and the graph is unchanged. "Out of scope: parallel Phase B" below now means across units.

> **Extended by [ADR-1039](1039-detached-ingest-jobs.md) (issue #1039):** `knowledge_process_batch` accepts `detach: true`, running this same batch body as an in-memory background job read through `knowledge_job_status`. Ingest, ordering and commit are unchanged.

**Status**: Accepted
**Date**: 2026-12-02
**Issue**: #1006 (implements #956, part 2)
**Amends**: [ADR-0900](0900-ingest-concurrency-connection-pool-and-cassette-rule.md) (the cassette rule: replay forced to N = 1, and "a miss counter is out of scope") and [ADR-0914](0914-process-deadline-and-inflight-join.md) (what a deadline means when extractions run in parallel)

## Context

A host rebuild runs one extraction call after another: about 37 calls a minute, about 50 s per
document, so a 1,570-note workspace takes more than 30 hours (#956). A large note does not finish
inside one `knowledge_process_document` deadline, because document mode extracts its units one at
a time.

Running ingests concurrently changes the graph. Entity resolution, the duplicate judge and summary
consolidation read committed state, so when commits race, the result follows completion order
(ADR-0029, ADR-0900). #1005 closes the exact-name race at commit. This ADR adds parallelism that
does not change the graph at all.

## Decision

### The cut: only `embed(body)` and `extract` run in parallel

`add_episode_with_opts` is split in two (`crates/core/src/episode.rs`):

- **`extract_episode`** runs the identity check, `resolve_ontology`, the adoption fingerprint
  (ADR-0998) and then `embed(body)` together with `extractor.extract(..)`. It returns an owned
  `ExtractedEpisode`, which carries the ontology snapshot, so both halves use the same ontology
  even if it hot-reloads mid-batch. None of this reads committed graph state. The extractor
  adapters hold no database handle, and the document context is rendered from the request alone.
- **`resolve_and_commit_episode`** runs everything else, exactly as before and in the same order:
  - the origin-guard pre-check
  - the citation-target read and filter
  - the own-ID drop and reclassification
  - the short-name merge
  - the name, summary and fact embeddings
  - salvage and its stored-endpoint probe
  - Phase B (resolution, `judge_duplicates`, `consolidate_summary`)
  - Phase C (commit under the write lock)

Research found three graph reads ahead of Phase B: the origin guard, the citation read and the
salvage probe. The citation read and the salvage probe change which entities and edges survive.
Keeping them, and everything order-sensitive around them, on the ordered side is why the cut sits
right after `extract`. The cost is that the post-extraction embeds run serially. They use the
local embedder and are a small share of the wall time. `add_episode_with_opts` calls the two
halves in sequence, so a single-episode ingest behaves exactly as before.

**Origin guard.** The guard is a graph read, so it belongs on the ordered side. To keep the N = 1
call order byte-identical, the engine runs it *before* an item's extraction whenever every
earlier item has already committed. That is always true at N = 1, and for the first item of a
window. Otherwise the guard runs at the item's ordered turn, before Phase B. Phase C still
re-checks it as the authority. At N > 1, a refused item has already been extracted when the
refusal is reported, so under replay that one extraction is a counted miss. A cassette recorded at
N = 1 never contains it.

### The engine (`crates/core/src/ordered.rs`)

The engine runs on one task and never spawns, so dropping its future stops every in-flight
extraction. It takes an ordered list of jobs. A job is one document or one chunk, and has a plan
step, a list of units, a per-unit extract, a per-unit commit and a finish step. For a document,
finish is the revision commit step.

- **Slots.** There are N slots. A slot is taken when a unit's extraction starts and released when
  that unit's commit ends. At N = 1 the engine is strictly serial. At N = 4, up to three
  extractions overlap a commit.
- **Order.**
  - Extractions start strictly in (job, unit) order, so the oldest uncommitted unit can always
    get a slot and the engine cannot deadlock.
  - Commits run strictly in (job, unit) order, one at a time.
  - A job's finish runs after its last unit and before the next job's first unit.
  - Adopted and unchanged units are committed in place and take no slot.
- **Planning.** Jobs are planned in list order, at most N jobs ahead of the oldest unfinished job,
  and never before every earlier job they conflict with has finished. A conflicting job's plan
  therefore reads its predecessor's committed result: the document baseline, or the chunk's live
  snapshot.
- **Conflict keys.**

  | Items | Conflict on |
  |---|---|
  | Two documents | the same `(group_id, doc_id)` |
  | Two chunks | the same `(group_id, chunk_id)` |
  | A chunk and a document | the same `doc_id` |

  Chunks that share a `doc_id` but have different `chunk_id`s do not conflict, which is what
  keeps a note's chunks parallel in the eval.
- **Failure.**
  - A job fails at its earliest failing unit *in order*, however the extractions finished, and its
    remaining extractions are cancelled.
  - Later jobs that conflict with a failed job are `blocked`, with `blocked_by_item`, and nothing
    of theirs is committed. A blocked job counts as failed, so blocking is transitive.
  - Unrelated jobs continue.
- **Write lock.** No LLM call runs under the write lock. Phase B and Phase C are unchanged, and
  the engine holds an `ActiveWriteGuard` for its whole run.

### `knowledge_process_document`: parallel units

`process_document` is the `DocumentJob` run as a one-job engine.

- **N.** The optional `extraction_concurrency` param, else `LCG_EXTRACTION_CONCURRENCY`, else
  **4**, which is the sidecar pool size (ADR-0039/0042). The value is clamped to 1..=32, and an
  unparseable environment value falls back to 4.
- **`units_done`.** A unit counts only once its ordered commit has run.
- **Progress.** `extracting` frames are sent at commit, in document order, so they never run ahead
  of the graph.

### `knowledge_process_batch` (feature `ordered_ingest`)

The new method takes `items: [{kind: "document" | "chunk", params: {...}}]`. Each `params` is
exactly the existing method's params, and is parsed and executed by the same code:
`document_request_from_params` and `DocumentJob`, or the shared `ChunkIngest` that
`knowledge_process_chunk` now uses.

- **Batch-level params.** `extraction_concurrency` is one slot budget shared by every item's
  units. `deadline_ms` is one deadline for the whole call. An item that sets either one gets a
  per-item error.
- **Result.** Each item reports `ok` (with `result`), `error`, `blocked` (with `blocked_by_item`)
  or `not_run`. The result also has counts and `success`.
- **Progress.** Item-level progress frames, sent at each item's ordered completion.
- **Chunk items skip `chunk_join`.** They do not join an in-flight resubmission (ADR-0914). They
  register `chunk_inflight` (ADR-0858) the same way.
- **Limits.** At most 1,000 items per call.

The method is additive: no existing method changes behaviour.

### The cassette miss counter

`ReplayingExtractor` counts misses per call type: `extract`, `consolidate_summary`,
`judge_duplicates`, `other` and `total`. It counts at the point the miss is raised, before the
dedup adapter and `merged_summary_for` swallow it. `knowledge_status` reports
`cassette_misses: {...}` only while the service is replaying. A replayed equivalence check is
therefore machine-checked rather than read off stderr.

### The graph fingerprint (`lcg_core::graph_fingerprint`)

A `GraphSnapshot` is built from the results of `knowledge_get_nodes_by_group`,
`knowledge_get_edges_by_group` and `knowledge_get_episodes`. It holds:

- entities: name, kind, sorted aliases, summary
- edges: source name, relation, target name, fact
- episodes: name, content, document attribution, supersession

It leaves out uuids, every timestamp, and the per-ingest minted suffix of document chunk names
(`<doc_id>::<12 hex>`). `fingerprint()` hashes the sorted snapshot, and `diff()` names the first
difference. The in-process tests and the eval use the same code.

### Amendments

**ADR-0900 (cassette rule).**

- The pool path (`lcg-eval --ingest-concurrency N` without `--ordered-ingest`) is still forced to
  N = 1 under replay.
- The ordered path (`--ordered-ingest`) commits in manifest order at any N, so its
  `consolidate_summary` and `judge_duplicates` keys see exactly the recorded state. It keeps N
  under replay.
- A cassette recorded through the ordered path is the N = 1 cassette and is not marked
  order-dependent.
- "A miss counter is out of scope" is withdrawn. The counter above exists, and an ordered replay
  fails on any miss.

**ADR-0914 (deadline).**

- A document call's deadline means what it did: committed units stay pending and are adopted on
  retry (ADR-0998).
- At N > 1, extractions that finished but were not committed when the deadline fires are
  **discarded**. That is at most N − 1, and a retry extracts them again. Keeping them would not be
  sound, because they would have to be committed against state their ordered-side reads have not
  yet seen.
- A `knowledge_process_batch` call reports a deadline as a result, not an error. It sets
  `deadline_exceeded: true`. Committed items are `ok`. An item in progress is `error` (cancelled),
  with any committed document units left pending for adoption. Unstarted items are `not_run`.
- Deadlines scale with N: a call at N does roughly N times the extraction work per unit of time,
  up to the backend's own limit. A host that raises N can keep the same `deadline_ms` and expect
  more units per call.

## Host contract

- **The ordered method, alone, gives the N = 1 graph.** `knowledge_process_batch` at any N builds
  the graph that ingesting the same list serially builds, absent other concurrent writers. Other
  connections' writes interleave under the write lock as usual.
- **N separate connections do not.** With #1005 they create no exact-name duplicates, but
  resolution follows completion order (ADR-0029).
- **What must stay serial.** Do not run these concurrently with an ingest of the same document or
  `chunk_id`, on any connection:
  - other operations on the same document or `chunk_id`
  - `knowledge_supersede_document`
  - unlink (`knowledge_delete_by_source`, `knowledge_delete_chunk_episode`)
  - `knowledge_mark_chunk_removed`

  Put same-key items in one batch, where list order holds them in order.
- **Recommended N.** 4, which matches the sidecar pools (ADR-0039/0042). For an HTTP extraction
  endpoint, use that endpoint's own concurrency limit. N above the backend's capacity only queues
  inside the service, and the result does not change.

## Consequences

- At N = 1 the calls, their order and the graph are what they were. Existing cassettes replay
  without re-recording.
- Large documents finish in fewer calls. The live speedup (target ≥ 2.5× at N = 4) is bounded by
  the serial ordered section, which includes the post-extraction embeds and Phase B. It is measured
  live at Validate.
- No storage migration.
- Out of scope: parallel Phase B, and the eval's pool path.
