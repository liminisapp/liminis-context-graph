# Feature Specification: Cassette recorder dedupes repeated keys; replay tolerates exact-duplicate lines

**Feature Branch**: `fabrik/issue-1010`
**Created**: 2026-12-07
**Status**: Specified
**Input**: User description: "## Problem

`RecordingExtractor` can write the same `consolidate_summary` key twice, and `load_records` (`crates/core/src/cassette.rs`) then refuses the whole cassette with `CassetteDuplicateKey`, so a live recording cannot be replayed.

Seen in the #1006 live check (`retrieval-v2`, Haiku 4.5, ordered N = 4): consolidating `Sable Core` returned the existing summary unchanged, and a later note brought the same incoming description (\"Project responsible for compliance\"). The second request was byte-identical, so it had the same key and the same response, and both were recorded (lines 740 and 764). This can happen at N = 1 too; it depends only on the model returning an unchanged summary and the text repeating.

`judge_duplicates` already avoids this: the recorder keeps the keys it has written and skips a repeat. `consolidate_summary` (and `extract` and `classify_*`, if a repeat of those is possible) has no such guard.

## Change

- In the recorder, skip writing a record whose key this process has already written, for every call type, as `judge_duplicates` does. The replay index is a non-consuming lookup, so one record serves every repeat.
- Keep `CassetteDuplicateKey` on load for keys with **different** responses, since that is real corruption. For an exact duplicate (same key and same response), load it with a warning, so cassettes already recorded still replay.

## Acceptance criteria

1. A recording test where two calls produce the same `consolidate_summary` request writes one record, and replay serves both calls with 0 misses.
2. A cassette with an exact duplicate line loads, with a warning. One with the same key and different responses still fails with `CassetteDuplicateKey`.
3. Existing cassettes replay unchanged.

Also small, and optional in the same PR: `estimated_cost_usd` is 0 for the `claude-haiku-4-5` alias, because the pricing table only knows the dated id `claude-haiku-4-5-20251001`."

## Background

A cassette is a recorded set of LLM request/response pairs, keyed by a hash of the request, that lets an extraction run be replayed offline without model calls. The recorder (`RecordingExtractor`) writes one record per LLM call; the replayer loads the file and serves each call by looking up its key. Lookup does not consume the record, so a single record serves any number of identical requests.

The recorder only guards against repeated keys for the duplicate-judging call type. For the other call types (notably `consolidate_summary`, and possibly `extract` and `classify_*`), a second byte-identical request is written as a second line with the same key and the same response. On load, any repeated key is rejected as `CassetteDuplicateKey`, so the whole cassette becomes unreplayable.

This was hit in the #1006 live check (`retrieval-v2`, Haiku 4.5, ordered N = 4). Consolidating `Sable Core` returned its existing summary unchanged. A later note then brought the same incoming description ("Project responsible for compliance"). The second request was byte-identical to the first, with the same key and response, and both were recorded (lines 740 and 764). It depends only on the model returning an unchanged summary and the text repeating, so it can also happen at N = 1. A paid live recording ends up unusable for replay.

A repeated key with an identical response is harmless, because replay would serve the same answer either way. A repeated key with a different response is real corruption, because replay could not tell which answer is right. The loader should tell these two cases apart.

Separately, the recorded run's `estimated_cost_usd` reads 0 for the `claude-haiku-4-5` model alias, because the pricing table only knows the dated id `claude-haiku-4-5-20251001`.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - A live recording with repeated requests replays cleanly (Priority: P1)

An operator records a cassette from a live run. During the run, two or more LLM calls produce byte-identical requests (for example the same `consolidate_summary` request twice). The recorder writes a single record for that key. Replaying the cassette loads without error and serves every call, including the repeats, with 0 misses.

**Why this priority**: This is the defect. Without it, a paid live recording can be unusable for replay.

**Independent Test**: Run a recording with two identical `consolidate_summary` calls and inspect the cassette. Then replay the same two calls against it.

**Acceptance Scenarios**:

1. **Given** a recorder that has already written a record for a `consolidate_summary` request, **When** a second byte-identical request is made and answered, **Then** the cassette contains exactly one record for that key and the caller still receives the response.
2. **Given** that cassette, **When** both calls are replayed, **Then** both are served and the replay reports 0 misses.
3. **Given** repeated requests of any other call type (`extract`, `classify_*`, `judge_duplicates`), **When** recorded, **Then** each key appears at most once in the cassette.

---

### User Story 2 - Already-recorded cassettes with exact duplicates still replay (Priority: P1)

An operator has a cassette recorded before this fix that contains an exact duplicate line (same key, same response). Loading it succeeds and emits a warning naming the file, the key and the line numbers, so the cassette does not need to be re-recorded.

**Why this priority**: Without it, existing paid recordings, such as the one from #1006, stay unusable.

**Independent Test**: Load a cassette with a duplicated line, and one with the same key and two different responses.

**Acceptance Scenarios**:

1. **Given** a cassette with two lines having the same key and the same response, **When** it is loaded, **Then** loading succeeds, a warning is emitted, and replay of that key returns the recorded response.
2. **Given** a cassette with two lines having the same key and different responses, **When** it is loaded, **Then** loading fails with `CassetteDuplicateKey`, naming the file, the key and both line numbers.
3. **Given** a cassette with no repeated keys, **When** it is loaded, **Then** it loads with no warning and behaves exactly as before.

---

### User Story 3 - Cost estimate for the `claude-haiku-4-5` alias (Priority: P3, optional)

A run that uses the model alias `claude-haiku-4-5` reports a non-zero `estimated_cost_usd`, equal to what the dated id `claude-haiku-4-5-20251001` would report for the same usage.

**Why this priority**: It is a small reporting fix and independent of the cassette defect, so it may be dropped from this PR without affecting Stories 1 and 2.

**Independent Test**: Compute the estimated cost for the same token usage under the alias and under the dated id.

**Acceptance Scenarios**:

1. **Given** usage recorded under `claude-haiku-4-5`, **When** the cost is estimated, **Then** it is non-zero and equals the estimate for `claude-haiku-4-5-20251001`.

---

### Edge Cases

- Two requests with the same key but **different** responses within one recording process: the recorder keeps the first record and skips the later one. Because the key is a hash of the request, this should not happen with a deterministic request. If it does, the first-written record wins and no error is raised during recording.
- An exact duplicate that appears more than twice in a file: load once, and warn for each extra line (or once per key with all line numbers), without failing.
- Same key, responses that differ only in whitespace or field order: this is a **different response** if the parsed values are unequal, and an exact duplicate if the parsed values are equal. Compare parsed values, not raw text.
- `judge_duplicates` records that are intentionally not written (unknown verdicts): behaviour is unchanged.
- The post-recording record-count check (`count_records`) deliberately counts raw lines. It must still agree with what the recorder now writes, so a run with skipped repeats must not be reported as an incomplete recording.
- Skipping is per process: the recorder only knows the keys it wrote itself. A recording that appends to an existing cassette is not required to read that file's existing keys. Any resulting exact duplicate is covered by the tolerant load in Story 2.
- A key that was skipped on write must still return the live response to the caller. Skipping affects only what is persisted.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: For every recorded call type (`extract`, `classify_entities`, `classify_relations`, `consolidate_summary`, `judge_duplicates`), the recorder MUST NOT write a record whose key it has already written in the current process.
- **FR-002**: A call whose record is skipped under FR-001 MUST still return its response to the caller unchanged.
- **FR-003**: When loading a cassette, two or more records with the same key and equal parsed responses MUST load successfully, keeping a single record per key, and MUST emit a warning that identifies the file, the key and the line numbers.
- **FR-004**: When loading a cassette, two or more records with the same key and different responses MUST fail with `CassetteDuplicateKey`, naming the file, the key and both line numbers, as it does today.
- **FR-005**: Cassette loading MUST otherwise behave as today: malformed JSON, a non-object record, and a missing or non-string `key` remain `CassetteCorrupt`.
- **FR-006**: Replaying a cassette recorded with FR-001 in effect MUST serve every repeated request from the single record, with 0 misses.
- **FR-007**: Cassettes that currently load without error MUST load and replay with identical results.
- **FR-008**: The post-recording record-count validation MUST NOT report a failure merely because the recorder skipped repeated keys.
- **FR-009** *(optional)*: The cost estimate MUST price the model alias `claude-haiku-4-5` the same as `claude-haiku-4-5-20251001`.

### Key Entities *(if applicable)*

- **Cassette record**: One JSON line holding a request `key` (hash of the request) and the recorded response for that request.
- **Cassette**: A file of records; replay looks keys up without consuming them, so one record serves every repeat of a request.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: A recording test in which two calls issue the same `consolidate_summary` request produces a cassette with exactly one record for that key, and replay serves both calls with 0 misses.
- **SC-002**: A cassette containing an exact duplicate line loads successfully and emits a warning; a cassette with the same key and different responses still fails with `CassetteDuplicateKey`.
- **SC-003**: Every cassette in the repository that replays today replays with unchanged results.
- **SC-004**: Replaying the #1006-style situation (an unchanged-summary consolidation followed by a repeat of the same incoming description) produces no `CassetteDuplicateKey` and no replay misses.
- **SC-005** *(optional)*: `estimated_cost_usd` for a `claude-haiku-4-5` run is non-zero and matches the dated-id estimate.

## Assumptions

- A repeated request key means an identical request, so the recorded responses for it are interchangeable. Skipping later repeats loses nothing replay needs.
- Deduplication on write is per process, as `judge_duplicates` already does. Reading an existing cassette on append is not required.
- "Same response" for the tolerant load is judged on parsed JSON values.
- The warning is surfaced through the project's existing logging; the exact wording is an implementation choice.
- The pricing alias fix (Story 3) is included in this PR unless it proves non-trivial, in which case it is split into its own issue.

## Out of Scope *(optional)*

- Changing how cassette keys are computed.
- Rewriting or migrating existing cassette files on disk.
- Reading an existing cassette's keys when the recorder appends to it.
- Changing the replay lookup to consume records.
- Pricing entries for models other than the `claude-haiku-4-5` alias.

## Source References *(optional)*

- Issue #1006 live check (`retrieval-v2`, Haiku 4.5, ordered N = 4): duplicate keys at cassette lines 740 and 764.
- `crates/core/src/cassette.rs`: `load_records` (duplicate-key check), `count_records` (permissive raw line count), and the existing `judge_duplicates` recording guard.
