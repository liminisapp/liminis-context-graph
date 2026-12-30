# Feature Specification: Re-resolve new entities under the write lock at commit

**Feature Branch**: `fabrik/issue-1005`
**Created**: 2026-12-02
**Status**: Specified
**Input**: User description:

> ## Problem
>
> Two ingests in flight that mention the same new entity both create it. Phase B resolves entities lock-free against committed state, so neither sees the other's uncommitted entity, and Phase C inserts both. ADR-0029 accepted this race for v1, and ADR-0900 records that `lcg-eval --ingest-concurrency N > 1` produces extra duplicates because of it.
>
> Phase C already re-resolves **edge endpoints** under the write lock (ADR-0051, ADR-0616, ADR-0666: `resolve_stored_endpoint` in `crates/core/src/episode.rs`). It does not re-check **entity creation**. This issue closes that gap. It is part 1 of #956; part 2 (#1006) adds ordered-commit parallel extraction.
>
> ## Change
>
> In Phase C, under the write lock, before inserting an entity that Phase B decided is new:
>
> 1. Look it up again against the committed graph with the same exact-match rules Phase B uses: same `group_id`, eligible kind, case-insensitive name, **and aliases** (ADR-0959).
> 2. **One live match:** bind the extracted entity to it instead of inserting. Everything in this episode that pointed at the would-be new entity (MENTIONS, edge endpoints, short-name merges from ADR-0958/0973) points at the match. Run the normal merge-into-existing step for the summary and attributes, as if Phase B had matched it; if that needs an LLM summary consolidation, use the bounded summary merge instead, so no LLM call runs under the write lock.
> 3. **Several matches (ambiguous):** insert as today and count it.
> 4. **No match:** insert as today.
>
> Report it:
> - a new `dedup_paths` counter, `commit_rebind`, on `knowledge_process_chunk` and summed on `knowledge_process_document` (as for #976), and `commit_rebind_ambiguous`;
> - additive only, with response schemas updated (ADR-0937).
>
> Write an ADR amending ADR-0029: the exact-name/alias part of the TOCTOU race is closed at commit. Near-duplicates that only the embedding candidates or the LLM judge would have caught stay possible under concurrency, and the ADR says so.
>
> ## Constraints
>
> - **N = 1 is unchanged.** With one request at a time the re-check never finds a new match, so the graph and every counter except the new zeros are identical. Recorded cassettes replay without re-recording.
> - **WAL:** the rebind must be expressible in the existing WAL statements, so replay reproduces the committed graph. No new derived params.
> - **Lock time:** the re-check is a batched indexed lookup, not one query per entity if avoidable. Measure Phase C time on the existing perf test or a chunk with ~40 entities and state the delta in the PR.
> - No storage migration.
>
> ## Acceptance criteria
>
> 1. **A deterministic concurrency test:** two chunks that both mention a new entity `Quill Project` (and one via an alias), with Phase B of both completed before either commits (use the existing test hooks or a barrier extractor). After both commit there is exactly one `Quill Project`, both episodes MENTION it, and `commit_rebind` is 1. Without the change the test fails with two entities (show this in the PR).
> 2. An ambiguous case (two committed holders of the name) inserts and counts `commit_rebind_ambiguous`.
> 3. Edges from both chunks land on the single entity, and belief/provenance (`episodes`) is correct for each edge.
> 4. A WAL rebuild of the test graph gives the same entities and edges.
> 5. Existing suites and cassette replays pass unchanged.
> 6. Changelog fragment under Changed (or Fixed): "Concurrent ingests no longer create exact-name duplicate entities". Minor release.
>
> ## Out of scope
>
> - Ordering or parallelism changes (#1006).
> - Cosine/judge near-duplicate races.
> - Repairing duplicates already in existing graphs.
>
> ## References
>
> #956 (problem and measurements), ADR-0029, ADR-0051, ADR-0616, ADR-0666, ADR-0900, ADR-0959. `crates/core/src/episode.rs`: Phase B resolution, `resolve_stored_endpoint`, the Phase C commit (`enter_phase(..., "commit")`).

## Background

Ingestion runs in phases. Phase B resolves each extracted entity against the committed graph without holding the write lock, and Phase C then commits under the write lock. When two ingests are in flight and both mention the same *new* entity, neither Phase B can see the other's uncommitted entity. Both decide "new", and Phase C inserts both, leaving two entities with the same name.

ADR-0029 accepted this race for v1. ADR-0900 records that running the evaluation tool with ingest concurrency above 1 produces extra duplicates because of it. Phase C already protects **edge endpoints** by re-resolving them under the write lock (ADR-0051, ADR-0616, ADR-0666), but it does not re-check **entity creation**. This issue closes that gap for the exact-name and alias case. It is part 1 of #956; part 2 (#1006) covers ordered-commit parallel extraction and is separate.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Concurrent ingests converge on one entity (Priority: P1)

An operator or client ingests two chunks concurrently, and both mention a new entity (for example `Quill Project`). After both commit, the graph holds exactly one such entity, and both episodes reference it.

**Why this priority**: This is the defect. Without it the change delivers nothing, and every other story depends on it.

**Independent Test**: Run two chunks that both mention a new `Quill Project`, with one chunk using an alias of the name. Hold both until their lock-free resolution has finished, then let them commit one after the other. Check the resulting graph and the counters.

**Acceptance Scenarios**:

1. **Given** two chunks whose resolution both finished before either committed and both found `Quill Project` to be new, **When** both commit, **Then** exactly one `Quill Project` entity exists and both episodes mention it.
2. **Given** the same setup where one chunk refers to the entity through an alias, **When** both commit, **Then** exactly one entity exists.
3. **Given** the second chunk to commit rebinds to the entity the first one created, **When** the response is returned, **Then** `commit_rebind` is 1 for that chunk and 0 for the other.
4. **Given** the same scenario run without this change, **Then** the test fails with two entities, which demonstrates that the test is meaningful.

---

### User Story 2 - Everything in the episode follows the rebind (Priority: P1)

When a new entity is bound to an existing one at commit, everything in the same episode that referenced the would-be entity refers to the existing one. The existing entity's summary and attributes are merged exactly as they would be if the lock-free resolution had matched it.

**Why this priority**: Rebinding only the entity row, while leaving edges or mentions pointing at a phantom, would corrupt the graph.

**Independent Test**: Two concurrent chunks each contribute an edge involving the shared entity. Check where the edges land, and the provenance and belief data on each.

**Acceptance Scenarios**:

1. **Given** a rebound entity, **When** the episode commits, **Then** its MENTIONS edges, relationship endpoints, and short-name merges (ADR-0958/0973) all point at the existing entity.
2. **Given** edges from both chunks involving the shared entity, **When** both commit, **Then** all edges attach to the single entity, and each edge's belief/provenance (`episodes`) is correct for its source episode.
3. **Given** a rebind whose summary merge would normally need an LLM consolidation, **When** it runs under the write lock, **Then** no LLM call is made under the lock, and a bounded (non-LLM) summary merge is used instead.

---

### User Story 3 - Ambiguity is visible and safe (Priority: P2)

If more than one committed entity already holds the name (or alias), the system makes no guess. It inserts as it does today and reports that it did so.

**Why this priority**: This is a safety valve for graphs that already contain duplicates. Silently picking one holder could merge unrelated facts.

**Independent Test**: Pre-populate the graph with two committed entities holding the same name, then commit a chunk whose Phase B decided the entity was new.

**Acceptance Scenarios**:

1. **Given** two live committed holders of the name, **When** the chunk commits, **Then** a new entity is inserted as before and `commit_rebind_ambiguous` is counted.
2. **Given** no committed holder, **When** the chunk commits, **Then** the entity is inserted as before and both new counters stay 0.

---

### User Story 4 - Replay, observability and sequential behaviour are unchanged (Priority: P1)

The committed graph can be rebuilt from the WAL with the same entities and edges. The new counters are visible in the API, and single-request ingestion behaves exactly as before.

**Why this priority**: Durability and backward compatibility are hard constraints. A change that breaks replay or recorded cassettes is not shippable.

**Independent Test**: Rebuild the graph from the WAL after the concurrency test and compare it with the live graph. Run the existing suites and cassette replays.

**Acceptance Scenarios**:

1. **Given** the graph after the concurrent commit, **When** it is rebuilt from the WAL, **Then** the entities and edges are the same as in the live graph.
2. **Given** one request at a time, **When** any ingest runs, **Then** the graph and every counter are identical to before, apart from the new counters reading 0.
3. **Given** `knowledge_process_chunk` and `knowledge_process_document` responses, **When** they are inspected, **Then** `dedup_paths` includes `commit_rebind` and `commit_rebind_ambiguous`. The document response sums them across its chunks, as #976 did for its counters.

---

### Edge Cases

- Alias-versus-name overlap: one chunk's new entity name equals an alias of an entity committed by the other chunk, or the reverse.
- Several new entities in one episode, only some of which match a committed entity; the others insert normally.
- A would-be new entity that also takes part in a short-name merge (ADR-0958/0973) in the same episode.
- Entities that are not an eligible kind, or that belong to a different `group_id`, must never be rebound, even when the name matches.
- Name matching is case-insensitive, so a differently-cased duplicate must rebind.
- A matching holder that is not live (for example superseded or deleted) must not count as a match.
- The same name appearing twice within a single episode's own extraction. This is existing intra-episode behaviour and must be unchanged.
- A chunk of roughly 40 entities where most are existing or unique: the re-check must remain cheap.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: Under the write lock in the commit phase, before inserting an entity that the lock-free resolution classed as new, the system MUST look it up again against the committed graph using the same exact-match rules as the lock-free resolution: same `group_id`, eligible kind, case-insensitive name, and aliases (ADR-0959).
- **FR-002**: When exactly one live committed entity matches, the system MUST bind the extracted entity to it instead of inserting a new entity.
- **FR-003**: On a rebind, every reference within the same episode to the would-be new entity (MENTIONS, edge endpoints, short-name merges from ADR-0958/0973) MUST refer to the matched entity.
- **FR-004**: On a rebind, the system MUST merge the extracted entity's summary and attributes into the matched entity through the same merge-into-existing step used when lock-free resolution matches an entity.
- **FR-005**: When that merge would otherwise need an LLM summary consolidation, the system MUST use the bounded summary merge, so that no LLM call is made while the write lock is held.
- **FR-006**: When more than one live committed entity matches (ambiguous), the system MUST insert the new entity as it does today and MUST count the occurrence.
- **FR-007**: When no live committed entity matches, the system MUST insert as it does today.
- **FR-008**: `knowledge_process_chunk` MUST report `commit_rebind` and `commit_rebind_ambiguous` as new counters within `dedup_paths`.
- **FR-009**: `knowledge_process_document` MUST report `commit_rebind` and `commit_rebind_ambiguous` as the sums across its chunks, consistent with how #976 reports its counters.
- **FR-010**: The response contract changes MUST be additive only, and the published response schemas MUST be updated to include the new counters (ADR-0937).
- **FR-011**: The rebind MUST be recorded using the existing WAL statements, so that WAL replay reproduces the committed graph. No new derived WAL parameters are introduced.
- **FR-012**: With a single request in flight, ingestion MUST be unchanged: the resulting graph and all pre-existing counters are identical to before, the new counters read 0, and recorded cassettes replay without re-recording.
- **FR-013**: The re-check MUST be a batched, indexed lookup rather than one query per entity wherever this is feasible, and its cost to the commit phase MUST be measured and reported (see SC-005).
- **FR-014**: The change MUST NOT require a storage migration.
- **FR-015**: A new ADR, named per the repo's issue-number convention (`docs/adr/1005-<slug>.md`), MUST amend ADR-0029. It MUST state that the exact-name/alias portion of the race is closed at commit, and that near-duplicates which only embedding candidates or the LLM judge would catch remain possible under concurrency.
- **FR-016**: A changelog fragment `changelog.d/1005-<slug>.md` MUST be added under Changed (or Fixed), reading to the effect of "Concurrent ingests no longer create exact-name duplicate entities", marked as a minor-release change. `CHANGELOG.md` is not edited directly.

### Key Entities

- **Entity**: A graph node identified, for resolution, by `group_id`, kind, name and aliases. Commit-time re-resolution may bind a would-be new entity to an existing one.
- **dedup_paths**: The per-response counter block describing how entities were resolved. It gains `commit_rebind` and `commit_rebind_ambiguous`.
- **Episode provenance (`episodes`)**: The per-edge record of which episodes support a fact. It must stay correct for both chunks after a rebind.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: In the deterministic two-chunk concurrency test (both resolutions complete before either commit), exactly one `Quill Project` entity exists after both commit, both episodes mention it, and `commit_rebind` totals 1. The same test fails with two entities when the change is absent, and the PR shows that.
- **SC-002**: In the ambiguous test (two committed holders of the name), a new entity is inserted and `commit_rebind_ambiguous` is counted.
- **SC-003**: Edges from both concurrent chunks land on the single entity, and each edge's `episodes` provenance is correct.
- **SC-004**: A WAL rebuild of the concurrency test graph yields the same entities and edges as the live graph.
- **SC-005**: The measured commit-phase time delta, on the existing perf test or on a chunk of about 40 entities, is stated in the PR.
- **SC-006**: All existing test suites and cassette replays pass unchanged. For sequential ingestion, every pre-existing counter matches its previous value and the new counters are 0.
- **SC-007**: Published response schemas include the new counters, and the contract-completeness checks pass.
- **SC-008**: The ADR amending ADR-0029 and the changelog fragment are present.

## Assumptions

- "Live" means a currently valid committed entity, excluding superseded or deleted ones; the lock-free resolution already applies this notion.
- "Eligible kind" and the alias-matching rules are those already used by the lock-free resolution (including ADR-0959). This feature reuses them rather than defining new ones.
- Rebinding applies only to exact-name/alias matches. Embedding-candidate and judge-based resolution are not repeated under the lock.
- The "bounded summary merge" is an existing or equivalent non-LLM merge that keeps the summary within its size limits; the exact mechanism is for planning.
- **Implementation narrowing of FR-004 / FR-005 (deliberate).** A commit-time rebind does not run a non-LLM summary merge. Writing merged text needs a fresh `summary_embedding`, which cannot be computed under the write lock (ADR-0543), and a summary-only `SET` would leave a stale vector. So when the existing and incoming summaries both carry text, or the target is origin-guarded, the rebind links the episode and leaves the stored summary and embedding untouched; the incoming summary is written (with its Phase A embedding) only when the existing summary is empty. No LLM or embedder call runs under the lock, as FR-005 requires; the cost is that the incoming summary text is not folded in on those rebinds. Recorded in ADR-1005.
- The ADR number is the issue number, `1005`, per the repo's ADR rule.
- A minor release is acceptable because the change adds counters and fixes behaviour without breaking any contract.

## Out of Scope

- Ordering or parallelism changes (#1006).
- Cosine and judge-based near-duplicate races.
- Repairing duplicates that already exist in graphs.

## Source References

- #956 (problem and measurements); #1006 (part 2); #976 (counter summing pattern)
- ADR-0029, ADR-0051, ADR-0616, ADR-0666, ADR-0900, ADR-0937, ADR-0958, ADR-0959, ADR-0973
- `crates/core/src/episode.rs`: lock-free entity resolution, `resolve_stored_endpoint`, and the commit phase (`enter_phase(..., "commit")`)
