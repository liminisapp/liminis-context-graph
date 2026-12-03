# Feature Specification: Run summary consolidations for different entities concurrently within a unit (same graph)

**Feature Branch**: `fabrik/issue-1012`
**Created**: 2026-12-03
**Status**: Specified
**Input**: User description: "## Problem

After 0.24.0, summary consolidation is the bottleneck of an ordered rebuild. On a live rebuild of a large workspace (0.24.0, `knowledge_process_batch`, 4 extractions at once):
- about 45 `consolidate_summary` calls a minute, strictly one after another, flat minute after minute;
- 3.0–3.4 consolidations per extraction call, and rising, so about 75% of all LLM calls;
- extraction waits on it, falling to about 13 calls a minute from about 26 before the upgrade.

Part of that serialism isn't needed. In Phase B (`crates/core/src/episode.rs`, the dedup loop that calls `merge_into`), each merge decision `await`s its consolidation inline, so a unit's consolidations run one at a time **across different entities**. The result for one entity never feeds a decision or consolidation for another entity in the same unit: `merge_state` is keyed by uuid. Only consolidations into the **same** uuid depend on each other, through the running summary.

## Change

Within one unit's Phase B, run consolidations for different entities concurrently, and keep each entity's chain serial.

1. Make the merge decisions first, as today (pass 1, then the judged pass 2), but record each merge as (uuid, decision index, incoming summary) instead of consolidating inline.
2. For each uuid, run its chain of `merged_summary_for` calls in **exactly the current order**: pass-1 order, then pass-2 order, each starting from the previous result. Run the chains of different uuids concurrently, up to a limit.
3. Assemble the `DedupDecision::Merge` values (`merged_summary`, latest-index bookkeeping, the post-loop embedding batch) exactly as today.

- **Limit:** new `LCG_CONSOLIDATION_CONCURRENCY`, default 4, clamped to 1–32. 1 reproduces today's timing. Name it in `knowledge_capabilities` or the status config, like `LCG_EXTRACTION_CONCURRENCY`.
- **Unchanged:** cancellation (in-flight calls are dropped, `Error::Cancelled`), the `decide_consolidation` skips, `finalize_consolidation`, and the bounded `fallback_merge` on any error. A failed consolidation still never fails the unit.
- **Applies everywhere Phase B runs:** `knowledge_process_chunk`, document units and batch items. In the ordered engine only one unit is in Phase B at a time, so the limit is the total number of consolidation calls in flight.

Write an ADR amending ADR-1006: consolidations of distinct entities within a unit may run concurrently, because none reads another's result.

## Constraints

- **The graph is identical.** Every `consolidate_summary` request is byte-identical to today's, and so is every resulting summary, so recorded cassettes replay with 0 misses and no re-recording.
- No storage migration, no WAL change, additive response changes only (ADR-0937).
- No new LLM calls and no change to prompts.

## Acceptance criteria

1. **Equivalence:** replay the `retrieval-v2` cassette through `lcg-eval retrieval --ordered-ingest` at `LCG_CONSOLIDATION_CONCURRENCY` 1 and 8. Both give the same `graph_fingerprint` with 0 cassette misses. Record a fresh cassette for this if the checked-in one is stale (it predates the ontology work); the PR states which cassette was used.
2. **Same-entity order:** a unit test where one unit merges three times into entity A (two exact-name matches and one judged pass-2 match) and once into B gets the same final summaries as at concurrency 1. A's chain runs in decision order, checked with a recording extractor.
3. **Concurrency:** with a test extractor that delays each `consolidate_summary` by a fixed time, a unit with 8 merges into 8 different entities finishes Phase B in about 2 delays at limit 4, against 8 at limit 1. Assert on the observed peak of calls in flight, not wall time.
4. **Cancellation:** cancelling during concurrent consolidations returns `Cancelled` and commits nothing.
5. Existing suites and cassette replays pass unchanged.
6. Changelog fragment under Changed: summary consolidation now runs for up to N entities at once within a unit, with the same graph.

## Out of scope

- Overlapping consolidation across units. A unit's Phase B still waits for the previous unit's commit.
- Batching several mentions of one entity into one call, or skipping more consolidations. Either would change the graph.
- Keeping finished extractions across a deadline.

## References

ADR-1006 (ordered pipeline), ADR-0651 / #651 (consolidation), #652 (judged pass 2), #1006. `crates/core/src/episode.rs`: `merged_summary_for`, `merge_into`, the Phase B dedup loop; `crates/core/src/summary_merge.rs`; `crates/core/src/ordered.rs`."

## Background

Release 0.24.0 (#1006, ADR-1006) made ingest extract several units at once while still resolving and committing them one at a time, in order. That moved the bottleneck. On a live rebuild of a large workspace (0.24.0, `knowledge_process_batch`, 4 extractions at once), the operator observed:

- about 45 summary-consolidation calls a minute, strictly one after another, at the same rate minute after minute;
- 3.0–3.4 consolidations per extraction call, and rising, so about 75% of all LLM calls are consolidations;
- extraction stuck waiting on resolution, falling to about 13 extraction calls a minute from about 26 before the upgrade.

Summary consolidation (ADR-0651, #651) runs during a unit's resolution step. When an extracted entity is merged into an existing one, the existing entity's summary is consolidated with the incoming summary by an LLM call. Today each merge decision waits for its consolidation before the next decision is made, so a unit's consolidations run one at a time, **even across different entities**.

Most of that ordering does nothing. A consolidation's result for one entity never feeds a merge decision or a consolidation for a different entity in the same unit. The judged second pass (#652) is built from candidates loaded before any consolidation runs. Only consolidations into the **same** entity depend on each other: a second merge into an entity within one unit consolidates on top of the first merge's result (the "running summary" that #651 introduced so a later write cannot silently discard an earlier merge).

The proposal removes the unneeded ordering and keeps the needed one. Within one unit, consolidations for different entities run at the same time up to a configurable limit. Each entity's own chain of consolidations stays serial and in today's order. The graph that results must be identical to today's.

Codebase context checked for this spec:

- The concurrency knob it copies, `LCG_EXTRACTION_CONCURRENCY` (ADR-1006), defaults to 4 (the extractor sidecar's pool size) and is clamped to 1–32. An unparseable value logs a warning and uses the default, and it is read per request. It is documented in the configuration reference and the MCP tool descriptions, and its effective value is echoed in the `knowledge_process_batch` result. It is **not** reported by `knowledge_capabilities` or `knowledge_status` today, so the issue's "like `LCG_EXTRACTION_CONCURRENCY`" has no exact capabilities/status precedent to copy (see Assumptions).
- `knowledge_status` already reports dedup configuration additively (`dedup_mode`), which is the nearest precedent for reporting an effective ingest setting.
- ADRs are numbered by issue (CLAUDE.md), so the amending ADR is `1012-…`, and the changelog entry is a fragment under `changelog.d/`.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - A rebuild's consolidations for different entities overlap (Priority: P1)

An operator rebuilds a large workspace through the ordered ingest path. Within each unit, the summary consolidations for different existing entities run at the same time, up to the configured limit, instead of one after another. Each unit's resolution step gets shorter, so extraction waits less and total LLM throughput rises toward what the backend can serve.

**Why this priority**: This is the throughput gain the issue exists for. Consolidation is about 75% of LLM calls on a rebuild and currently runs fully serially.

**Independent Test**: Use a test extractor that delays every consolidation call by a fixed time and records how many calls are in flight. Ingest one unit that merges into 8 different existing entities. Assert the peak number of consolidation calls in flight is 4 at limit 4 and 1 at limit 1.

**Acceptance Scenarios**:

1. **Given** a unit whose extraction merges into 8 different existing entities and a consolidation limit of 4, **When** the unit is ingested, **Then** the observed peak of consolidation calls in flight is 4 and never more than 4.
2. **Given** the same unit and a limit of 1, **When** it is ingested, **Then** the observed peak is 1, the same one-at-a-time timing as today.
3. **Given** a unit with fewer distinct merged entities than the limit (say 2 at limit 4), **When** it is ingested, **Then** the peak in flight is 2.
4. **Given** consolidation runs through `knowledge_process_chunk`, a `knowledge_process_document` unit, or a `knowledge_process_batch` item, **When** that unit resolves, **Then** consolidations for its distinct entities overlap in the same way in all three.

---

### User Story 2 - The graph is identical at every limit (Priority: P1)

An operator or the eval harness ingests the same corpus at consolidation limit 1 and at a higher limit. The resulting graph is identical: same entities, same summaries, same merge outcomes. Every consolidation request is byte-identical to today's, so existing recorded cassettes replay with zero misses and need no re-recording.

**Why this priority**: The speed-up is only acceptable if it is invisible in the output. A graph that depends on timing would break cassette-based evaluation, reproducibility and the ADR-1006 guarantee that the ordered pipeline builds the same graph as a serial run. It is P1 alongside Story 1 because Story 1 must not ship without it.

**Independent Test**: Replay the `retrieval-v2` cassette through `lcg-eval retrieval --ordered-ingest` at `LCG_CONSOLIDATION_CONCURRENCY=1` and `=8`. Assert equal `graph_fingerprint`s and 0 cassette misses in both runs.

**Acceptance Scenarios**:

1. **Given** the `retrieval-v2` cassette (or a freshly recorded replacement if the checked-in one is stale), **When** it is replayed with ordered ingest at limit 1 and at limit 8, **Then** both runs report the same `graph_fingerprint` and 0 cassette misses.
2. **Given** every existing cassette replay and test suite, **When** they run unchanged with the new behaviour at the default limit, **Then** they all pass with no re-recording and no changed expectations.
3. **Given** any consolidation made during ingest, **When** its request is compared with the request today's code would send for the same merge, **Then** the two are byte-identical, and so is the summary that results.

---

### User Story 3 - Repeated merges into one entity keep their order (Priority: P1)

Within one unit, several extracted entities merge into the same existing entity: some by exact name in the first pass, one through the judged second pass. That entity's consolidations still run one at a time, in exactly today's order (first-pass order, then second-pass order), each starting from the previous result. Its final summary is the one today's code produces.

**Why this priority**: This is the one real dependency, and the running-summary protection from #651 rests on it. Breaking it would silently lose merged information. It belongs with Story 2 as part of the correctness guarantee.

**Independent Test**: Build a unit that merges three times into entity A (two exact-name matches and one judged second-pass match) and once into entity B. Use a recording extractor and run at limit 1 and at a higher limit. Assert A's consolidation calls arrive in decision order, each request carries the previous call's result as its starting summary, and the final summaries of A and B are the same at both limits.

**Acceptance Scenarios**:

1. **Given** a unit with three merges into A (exact-name, exact-name, judged) and one into B, **When** it is ingested at a limit above 1, **Then** A's three consolidations run one after another in that order, and B's consolidation may overlap with them.
2. **Given** the same unit, **When** the final summaries of A and B are compared with a run at limit 1, **Then** they are identical.
3. **Given** the same unit, **When** the merge bookkeeping is inspected (which merge decision owns the entity's final summary, and which changed summaries are re-embedded), **Then** it matches today's exactly.

---

### User Story 4 - Cancellation and failure behave as today (Priority: P2)

An operator or host cancels an ingest while several consolidations are in flight, or a consolidation fails or times out. A cancel stops the in-flight consolidations and the request returns `Cancelled` with nothing committed. A failed consolidation still falls back to the bounded fallback merge and never fails the unit.

**Why this priority**: These guarantees exist today and must survive the change, but they are not new behaviour. They come after the throughput and equivalence stories.

**Independent Test**: Use a delaying test extractor at limit 4 and cancel while several consolidations are in flight. Assert the result is `Cancelled`, no entity, edge or episode from that unit is committed, and no WAL entry is written for it. Separately, make one entity's consolidation fail and assert the unit still commits, with that entity's summary produced by the fallback merge.

**Acceptance Scenarios**:

1. **Given** several consolidations in flight for one unit, **When** the request is cancelled, **Then** the in-flight calls are abandoned, the result is `Cancelled`, and nothing from that unit is committed.
2. **Given** one entity's consolidation errors or times out while others succeed, **When** the unit finishes, **Then** that entity gets the fallback merge, the others get their consolidated summaries, and the unit commits successfully.
3. **Given** a merge that today's rules skip without an LLM call (the existing consolidation-skip decisions), **When** it occurs under concurrent consolidation, **Then** it is still skipped and makes no call.

---

### User Story 5 - The operator can see and tune the limit (Priority: P3)

An operator sets `LCG_CONSOLIDATION_CONCURRENCY` to match their LLM backend's capacity. They can find it documented next to `LCG_EXTRACTION_CONCURRENCY` and can confirm the effective value from the running service.

**Why this priority**: Tuning matters for backends whose limits differ from the default, but the default alone delivers the gain.

**Independent Test**: Set the variable to several values (unset, `8`, `0`, `100`, `abc`). Assert the effective value is 4, 8, 1, 32 and 4 (with a warning) respectively, and that the service reports it.

**Acceptance Scenarios**:

1. **Given** `LCG_CONSOLIDATION_CONCURRENCY` is unset, **When** a unit resolves, **Then** the limit is 4.
2. **Given** it is set below 1 or above 32, **When** a unit resolves, **Then** the limit is clamped to 1 or 32.
3. **Given** it is set to a non-integer, **When** a unit resolves, **Then** a warning is logged and the default 4 is used.
4. **Given** the service is running, **When** the operator queries `knowledge_status`, **Then** the effective consolidation concurrency is reported in a new, additive field.

---

### Edge Cases

- **All merges target one entity**: there is no parallelism to gain. The chain runs serially, exactly as today, whatever the limit.
- **A unit with no merges, or only merges that today's skip rules handle without a call**: no consolidation calls are made and nothing changes.
- **More distinct entities than the limit**: at most `limit` consolidation calls are in flight at once. The rest start as earlier ones finish. Which entity's chain starts first must not affect any request or summary.
- **Same entity reached by both passes**: the first-pass merges consolidate first, then the second-pass merges, each starting from the previous result, as today.
- **Judged second-pass call**: its requests and verdicts are the same as today's. It does not read any summary produced by consolidation in this unit, so it may run before, during or after the first-pass consolidations without changing the graph.
- **Cancel arrives between chain steps** (after one of A's consolidations has finished and before the next starts): the result is still `Cancelled` with nothing committed. A partly finished chain is never committed.
- **A failure in the middle of a chain** (A's second of three consolidations fails): A's chain continues exactly as today's code would after that failure, falling back for that step and carrying today's running summary forward to the next. A's outcome must match today's for the same failure.
- **Total LLM load**: extraction (up to `LCG_EXTRACTION_CONCURRENCY`) and consolidation (up to `LCG_CONSOLIDATION_CONCURRENCY`) can be in flight at the same time, so a backend can see up to their sum (8 at the defaults) against a sidecar pool of 4. Excess calls queue at the backend. In a live run, queueing can push a consolidation past its timeout and into the fallback merge, which would make the live graph differ from a run with no queueing. Replays are unaffected. See Assumptions.
- **Cassette recording order**: when a cassette is recorded under concurrency, records may be written in a different order than a serial run writes them. Replay must not depend on record order.
- **Limit of 1**: reproduces today's call order and timing exactly.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: Within one unit's resolution step, summary consolidations into **different** existing entities MUST be allowed to run concurrently, up to the configured consolidation limit.
- **FR-002**: Consolidations into the **same** existing entity within one unit MUST run one at a time, in exactly today's order (all first-pass merges in decision order, then all judged second-pass merges in decision order). Each MUST start from the summary the previous consolidation in that chain produced, or from the entity's pre-unit summary for the first.
- **FR-003**: Merge decisions (first pass, then the judged second pass) MUST be made exactly as today. Which extracted entities merge into which existing entities MUST not depend on the consolidation limit or on timing.
- **FR-004**: Every consolidation request MUST be byte-identical to the one today's code sends for the same merge, and every resulting summary MUST be identical. The judged second-pass requests MUST also be byte-identical to today's.
- **FR-005**: The per-entity outcome of a unit MUST be identical to today's: the final merged summary, which merge decision owns that summary, and the set of changed summaries sent for re-embedding.
- **FR-006**: The number of consolidation calls in flight for one unit MUST never exceed the configured limit.
- **FR-007**: The limit MUST be set by a new environment variable `LCG_CONSOLIDATION_CONCURRENCY`: default 4, clamped to 1–32. An unparseable value MUST log a warning and use the default. It MUST be read per request, as `LCG_EXTRACTION_CONCURRENCY` is.
- **FR-008**: A limit of 1 MUST reproduce today's behaviour exactly, including the one-at-a-time order of consolidation calls.
- **FR-009**: Cancellation during consolidation MUST abandon all in-flight consolidation calls for the unit, return `Cancelled`, and commit nothing from that unit (no graph change and no WAL entry), as today.
- **FR-010**: Today's consolidation-skip rules, the finalisation of a consolidated summary, and the bounded fallback merge on any consolidation error or timeout MUST be unchanged. A failed consolidation MUST still never fail the unit.
- **FR-011**: The behaviour MUST apply wherever a unit's resolution step runs: `knowledge_process_chunk`, `knowledge_process_document` units and `knowledge_process_batch` items.
- **FR-012**: The change MUST NOT add LLM calls, remove LLM calls, or change any prompt.
- **FR-013**: The change MUST NOT require a storage migration or change the WAL format. Any response change MUST be additive (ADR-0937), with schemas and contract mirrors updated to match.
- **FR-014**: `knowledge_status` MUST report the effective consolidation concurrency in a new, additive field.
- **FR-015**: `LCG_CONSOLIDATION_CONCURRENCY` MUST be documented in the configuration reference next to `LCG_EXTRACTION_CONCURRENCY`, including its default, range, per-request reading, and the note that the graph does not depend on it.
- **FR-016**: An ADR numbered for this issue MUST amend ADR-1006 to record that consolidations of distinct entities within a unit may run concurrently because none reads another's result, while same-entity chains stay serial and units still resolve one at a time in order.
- **FR-017**: A changelog fragment MUST be added under **Changed**, stating that summary consolidation now runs for up to N entities at once within a unit (N = `LCG_CONSOLIDATION_CONCURRENCY`, default 4), with the same graph.
- **FR-018**: Equivalence MUST be demonstrated on the `retrieval-v2` corpus through ordered-ingest replay at limits 1 and 8. If the checked-in cassette is stale (it predates the ontology work) or produces misses at limit 1, a fresh cassette MUST be recorded for the check, and the PR MUST state which cassette was used.

### Key Entities *(if applicable)*

- **Merge record**: one merge decision made in a unit's resolution step: the target existing entity, the decision's position in the unit, and the incoming summary to consolidate.
- **Consolidation chain**: the ordered sequence of merge records for one existing entity within one unit. It is consolidated serially, each step starting from the previous result.
- **Consolidation limit**: the maximum number of consolidation calls in flight at once within one unit's resolution step (`LCG_CONSOLIDATION_CONCURRENCY`).

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: Replaying the `retrieval-v2` corpus (the checked-in cassette, or a freshly recorded one, named in the PR) through ordered ingest at limits 1 and 8 gives the same `graph_fingerprint`, with 0 cassette misses in both runs.
- **SC-002**: With a fixed-delay test extractor, a unit that merges into 8 distinct entities reaches an observed peak of 4 consolidation calls in flight at limit 4 and 1 at limit 1. At limit 4 its resolution takes about 2 delays, against 8 at limit 1. The test asserts on the peak, not on wall time.
- **SC-003**: A unit with three merges into one entity (two exact-name, one judged) and one merge into another produces identical final summaries at limit 1 and at a higher limit. A recording extractor confirms the first entity's calls arrived in decision order, each starting from the previous result.
- **SC-004**: Cancelling a unit while consolidations are in flight returns `Cancelled`, and the graph and WAL show nothing committed from that unit.
- **SC-005**: Every existing test suite and cassette replay passes with no re-recording and no changed expectations.
- **SC-006**: On a live ordered rebuild at default settings, consolidation calls per minute rise above today's fully serial rate when units merge into several distinct entities. This is observed by the operator after release and is not a CI gate.

## Assumptions

- **Where the limit is reported.** The issue asks for the limit to be named "in `knowledge_capabilities` or the status config, like `LCG_EXTRACTION_CONCURRENCY`". That variable is not reported by either method today; it appears only in the configuration docs, the MCP tool descriptions and the batch result. This spec picks `knowledge_status` (an additive field, next to the existing `dedup_mode`) plus the configuration reference, and does not add it to `knowledge_capabilities`. Adding extraction concurrency to status as well is optional and not required here.
- **No per-request override.** Unlike `extraction_concurrency`, there is no request parameter for the consolidation limit. It is set by the environment variable only, read per request.
- **The default stays 4** even though extraction and consolidation together can then put up to 8 calls on a backend whose sidecar pool is 4. The issue chose 4. Operators with a tight backend can lower either knob. Whether queueing at the backend counts against a consolidation's timeout, making a live fallback merge more likely, is for Research to confirm. That risk affects live runs only; replay equivalence (SC-001) is unaffected.
- **Cassette replay is order-independent**: a replay serves each request by its content, not by record order, so concurrent consolidation needs no re-recording. Research should confirm this.
- **A judged second-pass call does not read in-unit consolidation results**: its candidates are loaded before any consolidation, as the issue states and a first look at the code agrees. If Research finds otherwise, FR-004 governs: second-pass requests must stay byte-identical, and the design must preserve whatever ordering that requires.
- **A fresh cassette, if one is needed**, is recorded once against a live extractor at limit 1 and used only for the equivalence check. Whether to check it in is left to the Plan stage.
- **Only one unit is in its resolution step at a time** in the ordered engine (ADR-1006), so the per-unit limit is also the total number of consolidation calls in flight for that engine.

## Out of Scope *(optional)*

- Overlapping consolidation across units. A unit's resolution step still waits for the previous unit's commit.
- Batching several mentions of one entity into one consolidation call, or skipping more consolidations. Either would change the graph.
- Keeping finished extractions across a deadline.
- A per-request consolidation-concurrency parameter.
- Reporting `LCG_EXTRACTION_CONCURRENCY` in `knowledge_status` or `knowledge_capabilities` (possible follow-up).
- Any change to consolidation prompts, skip rules, timeouts or fallback behaviour.

## Source References *(optional)*

- ADR-1006 (`docs/adr/1006-ordered-extraction-pipeline.md`): ordered extraction pipeline; precedent for `LCG_EXTRACTION_CONCURRENCY` (default 4, clamp 1–32, read per request).
- ADR-0651 / #651: merge consolidates summaries and refreshes the embedding; the per-entity running summary.
- ADR-0652 / #652: LLM-verified (judged) second dedup pass.
- ADR-0937: additive, published params/result schemas for every method.
- #1006 / PR #1008: parallel extraction with in-order commit; release 0.24.0 (PR #1009).
- `docs/configuration.md`: the `LCG_EXTRACTION_CONCURRENCY` entry is the model for the new variable's entry.
- `crates/eval/fixtures/retrieval-v2/`: corpus and cassette for the equivalence check.
- Code pointers from the issue, for Research: `crates/core/src/episode.rs` (`merged_summary_for`, `merge_into`, the resolution-step dedup loop), `crates/core/src/summary_merge.rs`, `crates/core/src/ordered.rs`.
