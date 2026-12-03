# ADR-1012: Concurrent Summary Consolidation of Distinct Entities Within a Unit

**Status**: Accepted
**Date**: 2026-12-03
**Issue**: #1012
**Amends**: [ADR-1006](1006-ordered-extraction-pipeline.md) (narrows "Out of scope: parallel Phase B": within one unit, consolidations of distinct entities may run concurrently; units still resolve one at a time, in order)

## Context

After 0.24.0 (ADR-1006), summary consolidation is the bottleneck of an ordered rebuild. On a live
rebuild of a large workspace (`knowledge_process_batch`, 4 extractions at once) the operator saw:

- about 45 `consolidate_summary` calls a minute, strictly one after another, flat minute after
  minute;
- 3.0–3.4 consolidations per extraction call, and rising, so about 75% of all LLM calls;
- extraction waiting on resolution, falling to about 13 calls a minute from about 26 before the
  upgrade.

Consolidation (ADR-0651) runs in Phase B, when an extracted entity merges into an existing one.
Each merge decision awaited its consolidation inline, so a unit's consolidations ran one at a time
**across different entities**. That ordering protects nothing:

- The running summary that ADR-0651 introduced, so that a second merge into an entity in the same
  unit builds on the first, is kept **per uuid**. A consolidation for one entity never reads
  another entity's result.
- The judged pass 2 (ADR-0652) builds its pairs with `pair_from` from the candidate rows Phase B
  loaded before any consolidation ran. It never reads a consolidated summary either.
- The post-loop re-embedding batch orders the changed summaries by each uuid's latest decision
  index, which does not depend on when a chain finished.

Only consolidations into the **same** entity depend on each other.

## Decision

### Decide first, then consolidate

Phase B (`resolve_and_commit_episode`, `crates/core/src/episode.rs`) now has three steps:

1. **Decide.** Pass 1 and the judged pass 2 run as before, but a merge no longer consolidates
   inline. It records a `MergeStep` (target uuid, name and stored summary, decision index, incoming
   summary). Steps are kept in **decision order**: pass-1 order, then pass-2 order. That is the
   order the serial code called `consolidate_summary` in. The judge call now runs before any
   consolidation rather than after the pass-1 ones; its requests are unchanged.
2. **Consolidate.** `consolidation::run_consolidations` runs the steps (below).
3. **Assemble.** Each step's `DedupDecision::Merge` gets the running summary after that step. The
   per-uuid `(before, final, latest index)` map feeds the unchanged embedding batch, so Phase C
   writes exactly what it wrote before.

### The scheduler

`run_consolidations` is a single-task scheduler over a `FuturesUnordered` of extractor calls. There
is no `spawn`, so dropping it drops every call.

- Each round makes one pass over the steps in decision order. A step is runnable when it heads its
  uuid's queue and that uuid has no call in flight.
  - `decide_consolidation` runs on the uuid's **current** running summary, never a pre-planned one.
  - `Keep` and `UseIncoming` complete at once and take no slot.
  - `Consolidate` starts a call if fewer than the limit are in flight. Otherwise the pass stops, so
    calls always start in decision order.
- A finished call goes through `finish_consolidation`: finalize, or the bounded `fallback_merge` on
  any error, an empty reply or `Error::Config`. This is today's handling, unchanged. A failed step
  falls back and its chain continues from the fallback, exactly as before. A failed consolidation
  never fails the unit.
- At limit 1 each step starts only after every earlier step has finished, so the call order is
  the serial order (FR-008).
- **Cancellation** has one outer arm: a `biased` select on the cancel token while waiting, plus a
  check before each round, so a cancel between two steps of one chain is caught too. `on_cancel`
  (`note_cancelled`) therefore runs exactly once, however many calls were in flight, and the
  function returns `Cancelled` before the embedding batch, so nothing reaches Phase C. The per-call
  select in the old `merged_summary_for` would have counted a cancel once per in-flight call.

### The limit

`LCG_CONSOLIDATION_CONCURRENCY` sets it: default 4, clamped to 1–32. An unparseable value logs a
warning and uses the default (`summary_merge::resolve_consolidation_concurrency`, sharing
`ordered::parse_concurrency_var` with `LCG_EXTRACTION_CONCURRENCY`).

- It is read per request. `knowledge_process_batch` and `knowledge_process_document` resolve it
  once and set it on every unit's `EpisodeOpts.consolidation_concurrency`. A single-unit request
  (`knowledge_process_chunk`, `knowledge_add_episode`) leaves it `None`, and Phase B reads the
  variable itself.
- There is no request parameter. The field is internal; tests set it to choose a limit without
  touching the process environment.
- `knowledge_status` reports the effective value as `consolidation_concurrency`, an additive field
  in every shape (ADR-0937).
- It bounds **calls in flight**, not chains. A chain never has more than one call in flight.

### The invariant future work must keep

**Nothing in Phase B may read another uuid's in-unit running summary.** This covers the merge
decisions, the judge pairs, the skip rules and any new step. A change that did would make the graph
depend on timing at limits above 1. It would have to either serialise the affected chains or
consolidate before the reader runs.

## Consequences

- **The graph is identical at every limit.** Every `consolidate_summary` request
  `(name, existing, incoming)` and every resulting summary is the serial one. Recorded cassettes
  replay with zero misses and need no re-recording.
  `crates/core/tests/it/consolidation_concurrency.rs` records at 1 and replays at 1 and 8 to the
  same fingerprint.
- **Throughput.** A unit's Phase B takes roughly as long as its longest same-entity chain rather
  than the sum of all its consolidations. An entity that merges several times in one unit gains
  nothing.
- **Combined backend load.** Extraction (ADR-1006) and consolidation run at the same time, so a
  backend can see up to `LCG_EXTRACTION_CONCURRENCY + LCG_CONSOLIDATION_CONCURRENCY` calls (8 at
  the defaults) against a sidecar pool of 4. The extra calls queue.
  - There is no client-side timeout on consolidation, so queueing only adds latency.
  - A live graph can diverge from a limit-1 run only when the backend refuses or fails a call: an
    Anthropic 429/529 after its three retries, or an HTTP 5xx. That falls back to the bounded
    merge. Operators with a tight backend can lower either knob.
- **The limit is per unit.** In the ordered engine only one unit is in Phase B at a time, so it is
  the total for one batch or document call. Independent concurrent requests (several connections,
  the eval's pool path) multiply it.
- **Cassette record order.** A cassette recorded above limit 1 writes `consolidate_summary` records
  in completion order. Replay looks records up by key, so this is harmless. `RecordingExtractor`
  still does not de-duplicate `consolidate_summary` keys, as before.
- No storage migration, no WAL change, no new or removed LLM call, no prompt change.

## Alternatives considered

- **`buffer_unordered` over per-uuid chains.** Grouping by uuid would issue A, A, A, B at limit 1
  instead of the serial A, B, A, A, breaking FR-008. The single global-order scheduler is the same
  size and keeps the serial start order at every limit.
- **Overlap the judge call with the pass-1 consolidations.** This saves one round-trip per unit at
  most and complicates the cancel and ordering story. Rejected.
- **Overlap consolidation across units.** A unit's Phase B reads state the previous unit
  committed, so this would change the graph (ADR-1006). Out of scope.
- **Batch several mentions of one entity into one call, or skip more consolidations.** Either
  changes the requests and so the graph. Out of scope.
