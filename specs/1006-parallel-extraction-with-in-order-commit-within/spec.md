# Feature Specification: Parallel extraction with in-order commit, within and across documents

**Feature Branch**: `fabrik/issue-1006`
**Created**: 2026-12-02
**Status**: Specified
**Input**: User description (verbatim original issue body, "Parallel extraction with in-order commit, within and across documents (implements #956, part 2)"):

> ## Problem
>
> A host rebuild runs one extraction call after another: ~37 calls a minute, ~50 s per document, 30+ hours for a 1,570-note workspace (#956). Large notes don't finish inside one document call's deadline, because document mode extracts its units one at a time.
>
> Running ingests concurrently today changes the graph: entity resolution depends on what is already committed, and concurrent commits race (ADR-0029, ADR-0900). Part 1 (#1005) closes the exact-name race. This issue adds parallelism that does **not** change the graph at all.
>
> ## Approach: extract in parallel, commit in order
>
> Phase A (embed and extract) reads no graph state. ADR-0900's cassette test shows `extract` entries replay exactly at any order. It is also most of the LLM time. Phase B (resolution, judge, summary consolidation) and Phase C (commit) depend on committed state.
>
> So: run Phase A for up to N items at once. Run Phase B and C for one item at a time, **in submission order**, each starting after the previous item's commit. The graph is then the one N = 1 builds from the same order: same entities, same canonical names, same summaries, same supersessions.
>
> Research must confirm Phase A reads no graph state on every path (ontology mode, document context rendering, attributes), and list anything that does.
>
> ## Change
>
> ### 1. Split the episode pipeline
>
> Split `add_episode_with_opts` (`crates/core/src/episode.rs`) into an extraction step (Phase A, returning the extraction and embeddings) and a resolve-and-commit step (Phase B + C). The existing entry point calls both in sequence and behaves exactly as today.
>
> ### 2. Parallel units inside one document call
>
> `knowledge_process_document` extracts the units it must extract (not adopted, not unchanged) up to N at a time, then resolves and commits them in document order, one unit at a time (`crates/core/src/document/ingest.rs`).
>
> - N comes from a new optional param, `extraction_concurrency` (default from `LCG_EXTRACTION_CONCURRENCY`, default **4**, minimum 1). Plan may pick a different default with a reason.
> - Deadlines (ADR-0914) and resume (ADR-0998) keep their meaning. A unit counts in `units_done` only when it is committed. Extractions that finished but weren't committed when the deadline hit are discarded, and a retry extracts them again, or the Plan proposes a sound way to keep them. Cancellation stops the in-flight extractions.
> - Progress frames stay ordered and truthful.
>
> ### 3. Ordered parallelism across documents
>
> A host needs parallelism across documents, not only within one. Add an engine primitive that takes an **ordered list** of ingest requests, runs their Phase A up to N at a time and commits them in list order. Plan chooses the shape, with these requirements:
>
> - Commit order is the list order, regardless of completion order.
> - It covers `knowledge_process_document` items. It also covers `knowledge_process_chunk` items, or the eval gains a document-mode ingest. Either way, the eval must exercise this path.
> - Per-item results and errors are reported per item. One item failing does not abort the others, except that items in the same document or `chunk_id` behind a failed item are not committed out of order.
> - Additive: a new method and feature string, published params and result schemas (ADR-0937). No existing method changes behaviour.
>
> ### 4. Host contract
>
> Document it in the docs (and the method description):
> - what is safe at N > 1 and what must stay serial (operations on the same document or `chunk_id`, supersession, unlink, `mark_chunk_removed`);
> - that the ordered method gives the N = 1 graph for the same order, and that N separate connections do not (with #1005 they produce no exact-name duplicates, but resolution then follows completion order);
> - the recommended N and how deadlines scale with it (sidecar pools are 4 per ADR-0039/0042; HTTP endpoints have their own limits).
>
> Write the ADR (it amends ADR-0900 and ADR-0914 where they apply).
>
> ## Validation against the test corpus (the key gate)
>
> 1. **Offline equivalence, no LLM cost:**
>    - Record a cassette of `retrieval-v2` at N = 1 (or use the existing one).
>    - Replay it through the ordered path at N = 4 and N = 8.
>    - Pass condition: **0 cassette misses of any kind** (including `consolidate_summary` and `judge_duplicates`), and the graph equals the N = 1 graph. Compare entity names and kinds, aliases, edges (source name, relation, target name, fact), episodes and summaries; uuids and `ingested_at` may differ.
>    - ADR-0900 forces replay to N = 1. Lift that for the ordered path, since it is order-deterministic, and keep it for the pool path.
>    - Make this a CI test on a small fixture, and run it on the full `retrieval-v2` cassette in the PR.
> 2. **Within-document test:** a multi-section document with shared entities and short names (ADR-0973), ingested at N = 1 and N = 4, gives identical results. A deadline test shows that a large document which needed several calls at N = 1 now finishes in one, under the same `deadline_ms`.
> 3. **Live check, done at Validate by the overseer.** Workers have no model access, so say in the PR that it is pending. The overseer runs `lcg-eval retrieval` on `retrieval-v2` live at N = 1 and N = 4 with the ordered path and posts:
>    - wall time and extraction calls per minute;
>    - entity count, exact-name duplicates and edge count;
>    - graph integrity (skeleton links, value facts on the right entity);
>    - cost.
>
>    It passes if wall time falls substantially (target ≥ 2.5× at N = 4), duplicates do not increase and integrity numbers do not regress. Differences between the live N = 1 and N = 4 graphs come only from extraction non-determinism, which the offline check rules out as an ordering effect.
>
> ## Constraints
>
> - **N = 1 is byte-identical:** same calls, same order, same graph. Cassettes replay without re-recording.
> - No storage migration.
> - No LLM call runs under the write lock.
>
> ## Out of scope
>
> - Parallel Phase B (resolution in parallel with commits).
> - Changing the host app (it follows whatever contract this settles).
> - `lcg-eval`'s existing pool path (ADR-0900) stays as it is.
>
> ## References
>
> #956, #1005, ADR-0029, ADR-0705, ADR-0785, ADR-0900, ADR-0914, ADR-0998. `crates/core/src/episode.rs` (Phase A / B / C), `crates/core/src/document/ingest.rs` (the unit loop), `crates/eval` (`ingest_with`, `UdsPool`, cassette preflight).

## Background

A host rebuild of a knowledge workspace issues one extraction call after another. Measured on a 1,570-note workspace (#956), that is roughly 37 calls a minute and about 50 seconds per document, so a full rebuild takes more than 30 hours. Large notes also fail to finish inside a single document call's deadline, because document mode extracts the units of one document serially; a host has to call repeatedly (resume, ADR-0998) to get one note in.

The obvious fix, running several ingests at once, changes the resulting graph. Entity resolution depends on what is already committed, so when commits race the outcome depends on completion order (ADR-0029, ADR-0900). Part 1 of this work (#1005) closes the exact-name duplicate race at commit time. This issue is part 2: add parallelism that **does not change the graph at all**.

The idea: the extraction stage (embedding and LLM extraction) reads no committed graph state and accounts for most of the LLM time, while resolution, duplicate judging, summary consolidation and commit depend on committed state. So extraction can run for several items at once, and resolution plus commit run one item at a time in submission order. The graph is then exactly the one a serial (N = 1) run builds from the same order. ADR-0900's cassette test already shows extraction results replay identically at any order.

The validation bar is equivalence: an offline replay at higher concurrency must match the serial graph with zero cassette misses, followed by a live speed and quality check by the overseer.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Large documents finish within one call (Priority: P1)

A host ingests a large, multi-section note with `knowledge_process_document`. The units that need extraction are extracted several at a time, then committed in document order. The document that previously needed several resume calls under the same `deadline_ms` now completes in one call.

**Why this priority**: This is the most direct pain (large notes not finishing in one deadline), needs no new host-facing method, and lays the foundation (split pipeline, in-order commit) the rest depends on.

**Independent Test**: Ingest a multi-section document with shared entities and short names (ADR-0973) at concurrency 1 and 4 and compare resulting graphs; ingest a large document under a fixed deadline at both settings and compare the number of calls needed.

**Acceptance Scenarios**:

1. **Given** a multi-section document with shared entities, **When** it is ingested at concurrency 1 and at concurrency 4 on equal fresh graphs with identical extraction results, **Then** the two graphs are identical (entity names and kinds, aliases, edges, episodes, summaries; uuids and `ingested_at` may differ).
2. **Given** a document that needed several calls to finish at concurrency 1 under a given `deadline_ms`, **When** the same document is ingested at concurrency 4 under the same `deadline_ms`, **Then** it completes in one call.
3. **Given** a deadline expires while some extractions have finished but not yet committed, **When** the call returns, **Then** `units_done` counts only committed units, the uncommitted extractions are not in the graph, and a retry resumes from the last committed unit and re-extracts the rest.
4. **Given** a caller cancels a document call, **When** extractions are in flight, **Then** they are stopped and no unit beyond the last committed one is written.
5. **Given** concurrency is unspecified, **When** the call runs, **Then** it uses the value from `LCG_EXTRACTION_CONCURRENCY`, or the default if that is unset, and never less than 1.

---

### User Story 2 - Ordered batch ingest across documents (Priority: P1)

A host rebuilding a workspace submits an ordered list of ingest requests (documents, and chunks or an equivalent) through a new method. Extraction runs up to N items at a time, but commits follow list order regardless of which extraction finishes first. The host gets the same graph as ingesting the list serially, in a fraction of the wall time.

**Why this priority**: This is what turns the speedup into a rebuild-scale win (30+ hours), and it is the path the eval and the offline equivalence gate exercise.

**Independent Test**: Submit the same ordered list serially (N = 1) and through the new method at N = 4 and N = 8 using the recorded `retrieval-v2` cassette; compare graphs and cassette miss counts.

**Acceptance Scenarios**:

1. **Given** an ordered list of document requests, **When** the new method runs at N = 4, **Then** commits happen in list order even when later items finish extracting first, and the graph equals the N = 1 graph for the same list.
2. **Given** one item fails (for example an extraction error), **When** the batch continues, **Then** that item's error is reported on that item, unrelated items still commit, and later items that target the same document or `chunk_id` are not committed out of order.
3. **Given** the list contains `knowledge_process_chunk`-style items, or the eval's document-mode ingest, **When** the batch runs, **Then** those are handled with the same ordering guarantee, and the eval exercises this path.
4. **Given** a host that does not know the new method, **When** it uses existing methods, **Then** behaviour is unchanged.

---

### User Story 3 - Offline equivalence is proven in CI and on the full corpus (Priority: P1)

A maintainer can replay a recorded N = 1 cassette through the ordered path at N = 4 and N = 8 and see zero cassette misses of any kind and a graph equal to the N = 1 graph. A small-fixture version runs in CI on every relevant PR; the full `retrieval-v2` cassette is run in the PR.

**Why this priority**: It is the key gate: it proves the "does not change the graph" claim without LLM cost.

**Independent Test**: Run the replay at N = 1, 4 and 8 and diff the graphs.

**Acceptance Scenarios**:

1. **Given** a cassette recorded at N = 1, **When** replayed through the ordered path at N = 4 and N = 8, **Then** there are zero cassette misses (including `consolidate_summary` and `judge_duplicates`) and the graph matches the N = 1 graph on entity names and kinds, aliases, edges (source name, relation, target name, fact), episodes and summaries.
2. **Given** the existing pool path in `lcg-eval`, **When** it replays a cassette, **Then** it is still forced to N = 1 as before.
3. **Given** a small fixture, **When** CI runs, **Then** the same equivalence check runs there and fails if ordering or graph equality is broken.

---

### User Story 4 - Host contract and ADR (Priority: P2)

A host developer reads the docs and the method description and knows what is safe at N > 1, what must stay serial, why the ordered method yields the N = 1 graph while N separate connections do not, and what N and deadlines to use.

**Why this priority**: The speedup is only usable correctly if the contract is clear, but it does not block the engine work.

**Independent Test**: Review the docs against the behaviours above; the ADR exists and records the amendments to ADR-0900 and ADR-0914.

**Acceptance Scenarios**:

1. **Given** the docs, **When** a host developer looks for concurrency guidance, **Then** they find what is serial-only (operations on the same document or `chunk_id`, supersession, unlink, `mark_chunk_removed`), the ordered-versus-separate-connections difference, the recommended N, and how deadlines scale with N.
2. **Given** the ADR, **When** read alongside ADR-0900 and ADR-0914, **Then** it states where it amends each.

---

### User Story 5 - Live speed and quality check at Validate (Priority: P2)

The overseer runs `lcg-eval retrieval` on `retrieval-v2` live at N = 1 and N = 4 through the ordered path and posts wall time, extraction calls per minute, entity count, exact-name duplicates, edge count, graph integrity numbers and cost.

**Why this priority**: It confirms the real-world gain, but only the overseer has model access, so workers cannot run it. It must be flagged as pending in the PR.

**Independent Test**: Compare the posted numbers to the pass criteria.

**Acceptance Scenarios**:

1. **Given** live runs at N = 1 and N = 4, **When** compared, **Then** wall time falls substantially (target at least 2.5x at N = 4), exact-name duplicates do not increase and integrity numbers (skeleton links, value facts on the right entity) do not regress.
2. **Given** the PR description, **When** the PR is opened, **Then** it states the live check is pending the overseer.

---

### Edge Cases

- A unit is adopted or unchanged: it is not extracted and does not occupy an extraction slot; document order is still respected for the units that are.
- Extraction for an earlier unit is slower than for later ones: later extractions wait (finished but uncommitted) until the earlier unit commits; their results are not committed ahead of it.
- A unit's extraction fails mid-document: later units are not committed out of order; the call reports the failure and resume semantics (ADR-0998) apply from the last committed unit.
- Deadline hits while extractions are finished-but-uncommitted: they are discarded (or kept only if the Plan finds a sound way); `units_done` counts committed units only.
- Cancellation while extractions are in flight: in-flight extractions are stopped.
- Concurrency of 0 or negative, or a non-numeric environment value: treated as the minimum of 1, or the default for an unparseable environment value.
- Two items in the same batch target the same document or `chunk_id` (including a revision or unlink): they must not be committed out of order, and an earlier failure blocks the later ones.
- Sidecar or HTTP extractor capacity is lower than N: extraction is limited by the backend, and ordering and results do not change.
- Batch contains only one item, or N exceeds the number of items: behaves as if N were reduced; result is unchanged.
- Entity-resolution-dependent steps (duplicate judge, summary consolidation) must observe the previous item's committed state, so they never run during another item's extraction phase for the same item.
- Any code path where extraction does read graph state (for example ontology mode, document-context rendering, attributes) must be identified in research; such reads must either be shown not to affect results or be moved after the in-order point.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: The single-episode ingest pipeline MUST be separable into an extraction step (embedding and extraction, returning the extraction and embeddings, reading no committed graph state) and a resolve-and-commit step (resolution, judging, summary consolidation, commit). The existing single-episode entry point MUST run both in sequence with unchanged behaviour.
- **FR-002**: Research MUST confirm that the extraction step reads no committed graph state on every path (ontology mode, document context rendering, attributes) and list anything that does; any such read MUST be handled so results at N > 1 equal results at N = 1.
- **FR-003**: `knowledge_process_document` MUST extract the units it needs to extract (not adopted, not unchanged) up to N at a time, and MUST resolve and commit them one unit at a time in document order.
- **FR-004**: `knowledge_process_document` MUST accept a new optional param `extraction_concurrency`. When absent, N is taken from `LCG_EXTRACTION_CONCURRENCY`, and when that is also absent the default is 4 (the Plan may choose a different default with a stated reason). N below 1 MUST be treated as 1.
- **FR-005**: A unit MUST count in `units_done` only once committed. Deadline (ADR-0914) and resume (ADR-0998) semantics MUST keep their meaning. Extractions finished but uncommitted when the deadline hits MUST NOT be written; a retry MUST extract them again unless the Plan documents a sound way to keep them.
- **FR-006**: Cancellation MUST stop in-flight extractions and MUST NOT commit anything beyond what was committed in order.
- **FR-007**: Progress frames MUST stay ordered and truthful: they MUST NOT report a unit as done before it is committed, and MUST NOT go out of document order.
- **FR-008**: A new, additive engine method MUST accept an ordered list of ingest requests, run their extraction up to N at a time, and commit them in list order regardless of extraction completion order.
- **FR-009**: The ordered method MUST cover `knowledge_process_document` items. It MUST also cover `knowledge_process_chunk` items, or `lcg-eval` MUST gain a document-mode ingest. In either case the eval MUST exercise the ordered path.
- **FR-010**: The ordered method MUST report results and errors per item. A failing item MUST NOT abort other items, except that later items targeting the same document or `chunk_id` MUST NOT be committed out of order behind a failed item.
- **FR-011**: The new method MUST be published with a feature string and with params and result schemas per ADR-0937 (including the method-table and contract-completeness checks, and the MCP tool registry entry with scope and counts). No existing method's behaviour may change.
- **FR-012**: At N = 1, behaviour MUST be byte-identical to today: same calls in the same order and the same graph; existing cassettes MUST replay without re-recording.
- **FR-013**: No LLM call MAY run while the write lock is held.
- **FR-014**: No storage migration MAY be required.
- **FR-015**: Replay of a cassette through the ordered path MUST be permitted at N > 1 (lifting ADR-0900's forced N = 1 for that path), and the pool path in `lcg-eval` MUST continue to be forced to N = 1.
- **FR-016**: An offline equivalence test MUST replay an N = 1 cassette through the ordered path at N = 4 and N = 8 with zero cassette misses of any kind (including `consolidate_summary` and `judge_duplicates`) and a graph equal to the N = 1 graph, comparing entity names and kinds, aliases, edges (source name, relation, target name, fact), episodes and summaries (uuids and `ingested_at` excluded). It MUST run in CI on a small fixture and be run on the full `retrieval-v2` cassette in the PR.
- **FR-017**: A within-document test MUST ingest a multi-section document with shared entities and short names (ADR-0973) at N = 1 and N = 4 and assert identical results, and a deadline test MUST show a large document that needed several calls at N = 1 finishing in one call at N = 4 under the same `deadline_ms`.
- **FR-018**: The docs and the new method's description MUST state: what is safe at N > 1 and what must stay serial (operations on the same document or `chunk_id`, supersession, unlink, `mark_chunk_removed`); that the ordered method yields the N = 1 graph for the same order while N separate connections do not (with #1005 they produce no exact-name duplicates, but resolution follows completion order); and the recommended N and how deadlines scale with it (sidecar pools are 4 per ADR-0039/0042; HTTP endpoints have their own limits).
- **FR-019**: An ADR MUST be written, named per the repository convention for the motivating issue number, amending ADR-0900 and ADR-0914 where they apply, and added to the ADR index. A changelog fragment MUST be added.
- **FR-020**: The PR MUST state that the live N = 1 versus N = 4 check on `retrieval-v2` is pending and will be run by the overseer at Validate, since workers have no model access.

### Key Entities *(if applicable)*

- **Extraction result**: the output of the extraction step for one episode/unit (extracted entities, relations, embeddings), produced without reading graph state and consumed by the resolve-and-commit step.
- **Ordered ingest request list**: an ordered sequence of document or chunk ingest requests whose list order defines commit order.
- **Per-item result**: the outcome (success, partial, error) reported for each list item independently.
- **Cassette**: the recorded LLM and embedding responses used for offline replay; a miss is any lookup not found.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: Replaying the `retrieval-v2` N = 1 cassette through the ordered path at N = 4 and N = 8 produces 0 cassette misses of any kind and a graph equal to the N = 1 graph on all compared fields.
- **SC-002**: The small-fixture equivalence test runs in CI and passes on every PR touching code paths.
- **SC-003**: A multi-section document ingested at N = 1 and N = 4 yields identical graphs.
- **SC-004**: A large document that required several calls at N = 1 under a given `deadline_ms` completes in a single call at N = 4 under the same `deadline_ms`.
- **SC-005**: Live on `retrieval-v2` (overseer, at Validate): wall time at N = 4 is at least 2.5x lower than at N = 1 through the ordered path; exact-name duplicates do not increase; graph integrity numbers do not regress.
- **SC-006**: At N = 1 the pipeline issues the same calls in the same order and produces the same graph as before, and all existing cassettes replay with no re-recording.
- **SC-007**: A host developer can determine from the docs alone what must stay serial and what N and deadline to use.

## Assumptions

- #1005 (exact-name race closed at commit) is expected to land before or alongside this work; the ordered path's equivalence guarantee does not depend on it, but the "N separate connections produce no exact-name duplicates" statement in the host contract does.
- Parallel extraction applies only to the extraction step; resolution and commit stay strictly serial, so parallel resolution is not attempted.
- The default concurrency of 4 matches the sidecar pool size (ADR-0039/0042); the Plan may change it with a reason.
- Extractions discarded at a deadline are simply redone on retry unless the Plan finds a sound way to retain them; correctness takes priority over saving the repeated work.
- Live model access exists only at Validate (overseer), so the live check is not a worker deliverable.
- The shape of the new ordered method (name, request and result structure, how chunk items are represented) is a Plan decision constrained by FR-008 to FR-011.
- Dedicated chunk-level ordering rules (same `chunk_id`) extend naturally to same-document ordering; both are treated as "same ordering key".

## Out of Scope *(optional)*

- Parallel resolution (Phase B running concurrently with commits).
- Changes to the host application (it follows whichever contract this settles).
- Changes to `lcg-eval`'s existing pool path (ADR-0900); it stays as it is.
- Changing how any existing method behaves at N = 1.
- Storage migration.

## Source References *(optional)*

- #956 (rebuild throughput), #1005 (part 1: commit-time exact-name re-resolution)
- ADR-0029 (name-first entity resolution), ADR-0705 (belief time), ADR-0785 (document-mode revisions and commit boundary), ADR-0900 (ingest concurrency, connection pool, cassette rule), ADR-0914 (process deadline and in-flight join), ADR-0937 (published schemas), ADR-0973 (document-scoped short-name resolution), ADR-0998 (resume of partial document ingest), ADR-0039 / ADR-0042 (sidecar connection pooling)
- `crates/core/src/episode.rs` (Phase A / B / C), `crates/core/src/document/ingest.rs` (the unit loop), `crates/eval` (`ingest_with`, `UdsPool`, cassette preflight)
