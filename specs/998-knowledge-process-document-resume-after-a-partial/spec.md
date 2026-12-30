# Feature Specification: Resume `knowledge_process_document` after a partial deadline (adopt pending units, reclaim abandoned ones)

**Feature Branch**: `fabrik/issue-998`
**Created**: 2026-12-02
**Status**: Specified
**Input**: User description: the original issue body, reproduced verbatim below.

<details>
<summary>Original request (verbatim)</summary>

```
Implements community issue #996. Enhancement to [ADR-0785](docs/adr/0785-document-mode-revisions-and-commit-boundary.md); also delivers its "garbage collection of abandoned rows" follow-up.

## Problem

A `knowledge_process_document` call that hits `deadline_ms` returns `-32006` with `partial: true`. The units it extracted are left pending under a revision that never commits. The next call for the same document:

- builds its baseline from **committed** episodes only (`Baseline::from_episodes`, `crates/core/src/document/diff.rs` ~L111, "Pending: never part of the believed state");
- mints a new `revision_id` (`crates/core/src/document/ingest.rs` ~L339) and extracts every added or changed chunk's units again.

So a document that cannot finish inside one deadline never finishes, however often the client retries, and every attempt leaves another set of pending episodes and edges behind. Nothing reclaims them (ADR-0785 says so explicitly).

Reported from a real Recreate on 0.22.1 (~2,400 notes, strict ontology, `claude-haiku-5-5`): over 10.2 hours, 10 documents of 9–19 KB failed all 20 retries; each attempt wrote 14–17 pending episodes with the same byte offsets as the last; `knowledge_status` showed 17,020 relationships / 3,379 episodes, mostly abandoned pending rows; $8.66 of LLM spend, nearly all discarded.

## Change

### 1. Adopt matching pending units on resubmit

When a document is ingested and there are pending (uncommitted) unit episodes for the same `doc_id` and group from earlier attempts, a unit about to be extracted is instead **adopted** from a pending episode when every input that shapes its extraction matches:

- the unit text (bytes) and its chunk hash,
- the rendered context (`document/context.rs` `render`), which already covers title, source path, origin, heading path, part and table header,
- the ontology in force (a fingerprint of the effective ontology, or "no ontology"),
- the extraction model (and anything else in the extraction config that changes the request, if cheap to include).

Today pending episodes record `revision_id`, `chunk_hash`, byte offsets, heading path and `context`, but **not** the ontology or model. Research must decide how to record them (e.g. a nullable column on the episode, or a per-revision record), and whether that needs a storage migration. A pending episode with no recorded fingerprint (written before this release) is never adopted.

Adoption means the new revision takes that episode (and the nodes and edges it produced) as its own: re-stamp it with the new `revision_id` and the unit's byte offsets in the new revision, and commit it with the rest at the commit step, exactly as a freshly extracted unit. No LLM call is made for an adopted unit. Order and cross-chunk dedup semantics must stay correct: units extracted after an adopted one must see the adopted unit's entities, as they would have if it were extracted in this call.

If more than one pending candidate matches, pick the most recent attempt, deterministically.

### 2. Reclaim pending rows that aren't adopted

When a revision **commits**, pending episodes of the same document from earlier abandoned attempts that it did not adopt are reclaimed in the same commit step: superseded with a new reason (e.g. `abandoned`) or deleted with their exclusively-owned edges, whichever fits ADR-0705's reads better (Research/Plan decides; record it in the ADR). After a successful commit, no pending rows from earlier attempts of that document remain live. Rows of an in-flight concurrent attempt must not be reclaimed (the per-document lock should already guarantee there is none; confirm).

Reclaim must be WAL-replayable and keep ADR-0785's failure table true (a crash before the commit leaves pending rows; nothing is half-reclaimed after `COMMIT`).

### 3. Progress counters

- The success result gains `units_adopted` (units taken from earlier attempts) alongside the existing extraction counts, and `units_reclaimed` (pending episodes reclaimed at commit).
- The `-32006` `deadline_exceeded` `error.data` for `knowledge_process_document` gains `units_done` (adopted + extracted in this call, now pending and adoptable by a retry) and `units_remaining` (still to extract). A client can stop retrying when a retry makes no progress.
- The `chunked` progress frame's `units_to_extract` counts units that will actually be extracted (excluding adopted ones); add `units_adopted` there too.

### 4. Feature string and docs

- Feature string `document_resume_partial` (name may be refined in Plan): advertised when a `partial: true` document deadline is resumable by resubmitting the same document.
- New ADR (or a dated amendment section in ADR-0785) recording: the adoption key, why it's safe, reclaim semantics, and the updated failure table.
- Tool descriptions for `knowledge_process_document` and `deadline_ms`, the `-32006` text, and the protocol docs describe resumable retries. (The companion docs-fix issue corrects today's wording first; this issue updates it again.)

## Acceptance criteria

1. **Convergence.** Integration test with a canned/fake extractor: a multi-chunk document whose first call hits `deadline_ms` after k units; the second call with identical bytes makes no extractor call for those k units, `units_adopted == k`, and the document commits. A third call is `unchanged`.
2. **Progress in the error.** When the retry also hits the deadline, its `-32006` data reports `units_done` strictly greater than the first attempt's.
3. **No unsafe adoption.** Each of these changes forces re-extraction of the affected units (tested): edited unit text; changed title / heading path / context; changed ontology; changed extraction model. Pending rows without a recorded fingerprint are never adopted.
4. **Reclaim.** After the committing call, no pending episodes or their edges from earlier attempts of that document remain live; `knowledge_status` counts match a clean single-attempt ingest of the same document (same canned extractor). Committed and other documents' episodes are untouched.
5. **Belief unchanged.** Belief reads and correction reads give the same answers as a clean single-attempt ingest.
6. **WAL.** Rebuild from WAL after (a) an abandoned attempt plus an adopting commit, and (b) a crash before the commit step, reproduces the live graph per ADR-0785's table.
7. **No change for the common path.** A first-time ingest with no pending rows, and a byte-identical resubmission of a committed document, behave and respond as today apart from the new zero-valued counters.
8. **Docs and changelog.** Fragment under **Added**: "`knowledge_process_document` resumes after a deadline: a retry adopts the units an abandoned attempt already extracted, and reclaims the rest at commit (#996)." Feature string documented. Minor release; if a storage migration is needed, follow the ADR-0959 pattern (nullable, no backfill).

## Out of scope

- Consolidation cost growing with graph size (why deadlines get harder to meet over a long Recreate). Separate issue if wanted.
- Adoption in `knowledge_process_chunk` (its join already covers duplicate in-flight resubmits).
- Reclaiming abandoned pending rows of documents that are never resubmitted (a maintenance sweep could follow later).

## References

- #996 (community report); ADR-0785 (revisions and commit boundary, "Abandoned attempts are not cleaned up"); ADR-0914 (deadline and in-flight join); ADR-0705 (supersession reads); ADR-0959 (nullable-column migration pattern).
- `crates/core/src/document/{diff,ingest,context}.rs`, `crates/core/src/error.rs`, `crates/service/src/mcp/tools.rs`, `crates/core/src/capabilities.rs`.
```

</details>

## Background

Document ingestion extracts knowledge from a document in units (chunks, split into parts where needed). A call that hits its `deadline_ms` returns a `-32006` `deadline_exceeded` error flagged `partial: true`. The units already extracted stay in the graph as **pending**: they are written but belong to a revision that never commits. Pending rows are not part of the believed state.

The next call for the same document cannot see those pending units. Its baseline is built from committed episodes only, and it starts a fresh revision, so it extracts every added or changed unit again. Two consequences follow:

1. **A document that cannot finish within one deadline never finishes.** Every retry repeats the same work and hits the same deadline.
2. **Every attempt leaves more abandoned pending episodes, nodes and edges behind.** Nothing reclaims them. ADR-0785 records this as a known limitation.

Community issue #996 reported this from a real Recreate on 0.22.1: about 2,400 notes, a strict ontology, and `claude-haiku-5-5`.

- Over 10.2 hours, 10 documents of 9–19 KB failed all 20 retries.
- Each attempt wrote 14–17 pending episodes with the same byte offsets as the previous attempt.
- `knowledge_status` showed 17,020 relationships and 3,379 episodes, mostly abandoned pending rows.
- LLM spend was $8.66, nearly all of it discarded.

This change makes a retry **resume** from the earlier attempt, and **reclaim** whatever the earlier attempts left behind once the document commits. It also delivers ADR-0785's "garbage collection of abandoned rows" follow-up, scoped to documents that are resubmitted.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - A retry after a deadline converges (Priority: P1)

A client ingests a document too large to finish within one `deadline_ms`. It gets `-32006` with `partial: true`. It resubmits the identical document. The retry reuses the units the first attempt already extracted, does only the remaining work, and commits.

**Why this priority**: This is the reported failure. Without it, large documents on a slow model or a large graph can never be ingested, and every retry burns LLM spend.

**Independent Test**: With a canned extractor, ingest a multi-chunk document with a deadline that expires after k units. Resubmit the same bytes. Verify that the extractor is not called for those k units, that `units_adopted == k`, that the document commits, and that a third submission returns `unchanged`.

**Acceptance Scenarios**:

1. **Given** a multi-chunk document whose first call hit the deadline after k units were extracted, **When** the identical document is resubmitted with enough time to finish, **Then** no extraction request is made for those k units, the result reports `units_adopted == k`, and the document commits.
2. **Given** that commit, **When** the identical document is submitted a third time, **Then** the result is `unchanged`.
3. **Given** a first attempt that extracted k units and a retry that also hits the deadline, **When** the retry returns `-32006`, **Then** its error data reports `units_done` strictly greater than the first attempt's, and `units_remaining` equal to the units still to extract.

---

### User Story 2 - Changed inputs are never adopted stale (Priority: P1)

An earlier pending unit is adopted only when every input that shapes its extraction is unchanged. If the unit text, the rendered context, the ontology in force, or the extraction model has changed, the unit is extracted again.

**Why this priority**: Adopting a unit extracted under different inputs would silently commit knowledge that a fresh extraction would not produce. Safety here is a precondition for resume.

**Independent Test**: For each input in turn (unit text, title, heading path or other context, ontology, extraction model), create a pending attempt, change that one input, and resubmit. Verify the affected units are re-extracted and not adopted.

**Acceptance Scenarios**:

1. **Given** a pending unit, **When** the document is resubmitted with that unit's text edited, **Then** the unit is extracted again.
2. **Given** a pending unit, **When** the title, heading path, or other rendered context changes, **Then** the unit is extracted again.
3. **Given** a pending unit, **When** the effective ontology changes, including between "no ontology" and an ontology, **Then** the unit is extracted again.
4. **Given** a pending unit, **When** the extraction model changes, **Then** the unit is extracted again.
5. **Given** a pending episode written before this release, with no recorded ontology or model fingerprint, **When** the document is resubmitted, **Then** that episode is never adopted.
6. **Given** several pending candidates that all match a unit, **When** the unit is adopted, **Then** the candidate from the most recent attempt is chosen, deterministically.

---

### User Story 3 - Committing leaves no abandoned rows (Priority: P1)

When a revision commits, pending rows from that document's earlier abandoned attempts that it did not adopt are reclaimed in the same commit step. Afterwards the graph looks like a clean single-attempt ingest.

**Why this priority**: The abandoned rows bloat `knowledge_status` counts and the graph. In the reported case they were most of the 17,020 relationships. Resume without reclaim would keep that growth.

**Independent Test**: Run an abandoned attempt followed by a committing attempt that adopts some units and re-extracts others. Compare `knowledge_status` counts, belief reads and correction reads against a clean single-attempt ingest of the same document with the same canned extractor.

**Acceptance Scenarios**:

1. **Given** earlier pending attempts of document D, **When** a revision of D commits, **Then** no pending episodes or edges from those earlier attempts remain live, and the result reports `units_reclaimed`.
2. **Given** the commit, **When** `knowledge_status` counts are compared with a clean single-attempt ingest of D, **Then** they match.
3. **Given** the commit, **When** belief reads and correction reads run, **Then** they give the same answers as for a clean single-attempt ingest.
4. **Given** committed episodes of D and episodes of other documents, **When** the commit reclaims abandoned rows, **Then** those episodes are untouched.
5. **Given** a concurrent in-flight attempt on the same document, **When** a revision commits, **Then** that attempt's rows are not reclaimed. The per-document lock is expected to rule such an attempt out, and the spec requires confirming that.

---

### User Story 4 - Durability and crash safety are preserved (Priority: P2)

Adoption and reclaim are recorded in the write-ahead log and replay to the same graph. The commit boundary keeps ADR-0785's failure behaviour: a crash before the commit leaves pending rows, and nothing is half-reclaimed after `COMMIT`.

**Why this priority**: The service's recovery model depends on WAL replay reproducing the live graph. It matters less than the user-visible convergence, but a failure here is a data-integrity bug.

**Independent Test**: Rebuild from the WAL after (a) an abandoned attempt plus an adopting commit, and (b) a crash before the commit step. Compare each rebuilt graph with the live graph.

**Acceptance Scenarios**:

1. **Given** an abandoned attempt followed by an adopting commit, **When** the graph is rebuilt from the WAL, **Then** it matches the live graph.
2. **Given** a crash before the commit step, **When** the graph is rebuilt from the WAL, **Then** it matches the live graph per ADR-0785's failure table, with the pending rows still present and nothing reclaimed.

---

### User Story 5 - Clients and operators can see and rely on the behaviour (Priority: P2)

Clients can tell whether a partial deadline is resumable, how much progress each attempt made, and when to stop retrying. Documentation matches the new behaviour.

**Why this priority**: Without visibility, a client cannot distinguish "making progress, retry" from "stuck, give up". Docs and capability advertisement are required for the feature to be usable.

**Independent Test**: Inspect the capability list, the `-32006` error data, the success result, the `chunked` progress frame, the tool descriptions, the protocol docs, and the changelog fragment.

**Acceptance Scenarios**:

1. **Given** a service that supports resume, **When** a client reads its capabilities, **Then** it sees a feature string for resumable partial document deadlines (provisionally `document_resume_partial`).
2. **Given** a deadline hit, **When** the client reads `error.data`, **Then** it sees `units_done` (adopted plus extracted in this call) and `units_remaining`.
3. **Given** a successful ingest, **When** the client reads the result, **Then** it sees `units_adopted` and `units_reclaimed` next to the existing extraction counts.
4. **Given** progress streaming, **When** the `chunked` frame is emitted, **Then** `units_to_extract` counts only units that will actually be extracted, and `units_adopted` is also reported.
5. **Given** the tool descriptions for `knowledge_process_document` and `deadline_ms`, the `-32006` text, and the protocol docs, **When** a reader consults them, **Then** they describe resumable retries.

---

### User Story 6 - The common path is unchanged (Priority: P2)

Ingests with no pending rows, and byte-identical resubmissions of a committed document, behave as before.

**Why this priority**: This guards against regressions for every existing client.

**Independent Test**: Run a first-time ingest of a document with no pending rows, and a resubmission of a committed document. Compare their behaviour and responses with the current release.

**Acceptance Scenarios**:

1. **Given** no pending rows for the document, **When** it is ingested for the first time, **Then** behaviour and response are as today, apart from the new counters being zero.
2. **Given** a committed document, **When** it is resubmitted byte-identical, **Then** the result is `unchanged`, with no adoption or reclaim.

---

### Edge Cases

- **Partial overlap**: the document was edited between attempts. Units whose text and context are unchanged are adopted. Edited, added or moved units are extracted again. Pending units that are no longer needed are reclaimed at commit.
- **Moved units**: a unit with identical text at different byte offsets is adopted and re-stamped with its new offsets.
- **Repeated identical units**: several units in one document have the same text and context. Each pending candidate is adopted at most once, and the choice is deterministic.
- **Several abandoned attempts**: pending candidates may exist from more than two earlier attempts. Adoption picks the most recent matching candidate, and all unadopted candidates are reclaimed at commit.
- **Pre-release pending episodes** (no fingerprint): never adopted, but still reclaimed at commit.
- **Retry that also times out**: a retry that hits the deadline after adopting some units and extracting others reports all of them in `units_done`. Those become adoptable by the next retry.
- **No progress**: a retry that makes no progress reports `units_done` equal to the previous attempt's. This is the signal for a client to stop.
- **Cross-chunk dedup**: units extracted after an adopted unit must see that unit's entities, as if it had been extracted in this call.
- **Crash between adoption and commit**: the rows remain pending, and a later retry may adopt them again.
- **Document committed by another path**: if the document's committed content changes between attempts, pending rows tied to a stale baseline must not be adopted into a commit they do not match. Adoption is keyed on unit inputs, not on the baseline.
- **Other documents and groups**: pending rows with a different `doc_id` or group are never adopted or reclaimed.
- **Never-resubmitted documents**: their abandoned rows stay as they are. That is out of scope.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: When a document is ingested and pending unit episodes exist for the same `doc_id` and group from earlier attempts, a unit about to be extracted MUST be adopted from a pending episode instead of extracted, if and only if all of the following match: the unit text (bytes) and chunk hash, the rendered context, the ontology in force (or "no ontology"), and the extraction model.
- **FR-002**: The adoption key SHOULD also include any other extraction-config input that changes the extraction request, where cheap to include. Research and Plan decide the exact set and record it in the ADR.
- **FR-003**: Pending episodes MUST carry a recorded fingerprint of the ontology and extraction model sufficient to evaluate FR-001. Research decides the storage form. A pending episode with no recorded fingerprint MUST NOT be adopted.
- **FR-004**: Adoption MUST make the new revision take over the pending episode and the nodes and edges it produced. The episode is re-stamped with the new `revision_id` and the unit's byte offsets in the new revision, and is committed with the rest of the revision at the commit step, exactly like a freshly extracted unit.
- **FR-005**: No extraction (LLM) call MUST be made for an adopted unit.
- **FR-006**: Cross-chunk dedup and unit ordering MUST behave as if an adopted unit had been extracted in the current call. Units extracted after an adopted unit MUST see its entities.
- **FR-007**: When more than one pending candidate matches a unit, the candidate from the most recent attempt MUST be chosen, deterministically. A candidate MUST NOT be adopted by more than one unit.
- **FR-008**: When a revision commits, pending episodes of the same document (same `doc_id` and group) from earlier abandoned attempts that were not adopted MUST be reclaimed in the same commit step, together with their exclusively owned edges. The reclaim mechanism (superseding with a new reason such as `abandoned`, or deleting) is chosen to fit ADR-0705's read semantics and recorded in the ADR.
- **FR-009**: After a successful commit, no pending rows from earlier attempts of that document MUST remain live. Committed episodes and other documents' episodes MUST be untouched.
- **FR-010**: Reclaim MUST NOT touch rows of an in-flight concurrent attempt. The design MUST confirm that the per-document lock rules such an attempt out, and the confirmation MUST be recorded in the ADR.
- **FR-011**: Adoption and reclaim MUST be recorded in the WAL and replay to the same graph. ADR-0785's failure table MUST remain true: a crash before the commit leaves pending rows, and nothing is half-reclaimed after `COMMIT`.
- **FR-012**: The success result of `knowledge_process_document` MUST include `units_adopted` and `units_reclaimed`, alongside the existing extraction counts.
- **FR-013**: The `-32006` `deadline_exceeded` `error.data` for `knowledge_process_document` MUST include `units_done` (adopted plus extracted in this call, now pending and adoptable) and `units_remaining` (still to extract).
- **FR-014**: In the `chunked` progress frame, `units_to_extract` MUST count only units that will actually be extracted, excluding adopted ones. The frame MUST also report `units_adopted`.
- **FR-015**: A capability feature string (provisionally `document_resume_partial`; the final name is decided in Plan) MUST be advertised when a `partial: true` document deadline can be resumed by resubmitting the same document.
- **FR-016**: A new ADR, or a dated amendment section in ADR-0785, MUST record the adoption key, the safety argument, the reclaim semantics, and the updated failure table. The ADR number follows the repository's issue-number rule.
- **FR-017**: The tool descriptions for `knowledge_process_document` and `deadline_ms`, the `-32006` error text, and the protocol docs MUST describe resumable retries.
- **FR-018**: A first-time ingest with no pending rows, and a byte-identical resubmission of a committed document, MUST behave and respond as before, apart from the new counters being zero (or absent where `unchanged` results do not carry counts today).
- **FR-019**: A changelog fragment under **Added** MUST be added with this text: "`knowledge_process_document` resumes after a deadline: a retry adopts the units an abandoned attempt already extracted, and reclaims the rest at commit (#996)." It goes in `changelog.d/`, not in `CHANGELOG.md`.
- **FR-020**: Any storage change needed to record the fingerprint MUST follow the ADR-0959 pattern: nullable, no backfill. Because the change adds a feature string and result fields, it is a minor release.
- **FR-021**: Belief reads and correction reads after a resumed ingest MUST give the same answers as after a clean single-attempt ingest of the same document.

### Key Entities *(if applicable)*

- **Pending unit episode**: a unit's extracted episode, written under a revision that has not committed. It records `revision_id`, chunk hash, byte offsets, heading path and context. This change adds a fingerprint of the ontology and extraction model.
- **Revision**: one ingest attempt of a document. A revision commits all of its units together or leaves them pending.
- **Adoption**: transferring a pending episode, and the nodes and edges it produced, from an earlier abandoned attempt to the current revision.
- **Reclaim**: removing the live effect of pending rows that were not adopted when the document commits.
- **Adoption key**: the set of inputs that must all match for adoption (unit text and chunk hash, rendered context, ontology fingerprint, extraction model).

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: A multi-chunk document whose first call hit the deadline after k units commits on the second identical call with zero extractor calls for those k units and `units_adopted == k`. A third call returns `unchanged`.
- **SC-002**: When a retry also hits the deadline, its `units_done` is strictly greater than the previous attempt's, so a client can detect progress or its absence.
- **SC-003**: For each of unit text, title, heading path or context, ontology, and extraction model, a change forces re-extraction of the affected units. Pending episodes with no recorded fingerprint are never adopted. This is covered by tests.
- **SC-004**: After a committing call, zero pending episodes or edges from earlier attempts of that document remain live. `knowledge_status` counts equal those of a clean single-attempt ingest of the same document with the same canned extractor.
- **SC-005**: Belief reads and correction reads after a resumed ingest give identical answers to a clean single-attempt ingest.
- **SC-006**: Rebuilding from the WAL after (a) an abandoned attempt plus an adopting commit and (b) a crash before commit reproduces the live graph in both cases.
- **SC-007**: A first-time ingest with no pending rows and a byte-identical resubmission of a committed document produce results equal to the previous release, except for the new zero-valued counters.
- **SC-008**: For the reported scenario (a document that needs more than one deadline's worth of work), the cumulative extraction work across retries is bounded by roughly one extraction of each unit, instead of growing with every retry.

## Assumptions

- The per-document lock already prevents two attempts on the same document running concurrently. Research confirms this, and if it is false the design must be adjusted so in-flight rows are not reclaimed.
- Recording the ontology and model fingerprint is a nullable, no-backfill addition (the ADR-0959 pattern). The exact storage form is decided by Research/Plan.
- Whether reclaim supersedes (with a new reason such as `abandoned`) or deletes is decided in Research/Plan against ADR-0705's read semantics. The user-visible requirement is only that nothing from abandoned attempts remains live.
- The final feature string name may differ from `document_resume_partial`.
- The companion docs-fix issue lands first and corrects today's wording. This change then updates that wording again.
- "Extraction model" means the model that shapes the extraction request. Other config that changes the request is included only if cheap to do so.
- A pending episode is adoptable only within the same `doc_id` and group.
- The release is minor.

## Out of Scope *(optional)*

- Consolidation cost growing with graph size, which is why deadlines get harder to meet over a long Recreate. A separate issue can cover it.
- Adoption in `knowledge_process_chunk`, whose join already covers duplicate in-flight resubmits.
- Reclaiming abandoned pending rows of documents that are never resubmitted. A maintenance sweep could follow later.

## Source References *(optional)*

- Community issue #996 (the field report).
- ADR-0785: document-mode revisions and commit boundary, including "Abandoned attempts are not cleaned up".
- ADR-0914: deadline and in-flight join.
- ADR-0705: supersession reads.
- ADR-0959: nullable-column migration pattern.
- Code areas named in the issue: `crates/core/src/document/{diff,ingest,context}.rs`, `crates/core/src/error.rs`, `crates/service/src/mcp/tools.rs`, `crates/core/src/capabilities.rs`.
