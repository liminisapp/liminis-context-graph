# Feature Specification: Passage search excludes superseded episodes by default and marks each passage's belief

**Feature Branch**: `fabrik/issue-1054`
**Created**: 2026-12-08
**Status**: Specified
**Input**: User description: "Implements community request #1052. #1052 is the reporter-facing record; this is the spec.

## Problem

After `knowledge_process_document` revises a chunk, the old episode is correctly superseded (`superseded_at`, `superseded_by`, `supersession_reason: "revision"`), but `knowledge_search_passages` still returns its text as an ordinary passage:

- The stale rule (ADR-0705/0707, applied in `crates/core/src/search.rs`, `belief_anchor_groups` / `belief_facts`) only orders the stale passage below its successor. In #1052's repro the two scores differ by about 1e-9 (0.758757965 vs 0.758757964). ADR-0806 says a demoted passage's `score` \"is lowered as well\"; in practice the change is negligible.
- A passage record (`crates/core/src/contract/passages.rs`) carries no `superseded_at` or `superseded_by`. `belief` (`current`/`superseded`) is set only on a reranked passage.
- A revised chunk keeps its `name`, so both records have the same `name`, and a client that de-duplicates or cites by `name` cannot separate them.

A client that answers from the top passages can therefore quote text that has been replaced. Document mode makes this routine: every edit supersedes the changed chunks.

## Change

1. **Exclude non-believed episodes by default.** `knowledge_search_passages` does not return a passage whose episode is no longer believed at the query instant (`superseded_at` set and in the past; a pending document supersession with a future `superseded_at` is still live, ADR-0707), in every mode (`vector`, `hybrid`, staged, `queries` variants, reranked). Exclusion happens before `num_results` is applied, so a caller still gets up to `num_results` current passages.
2. **Opt-in: `include_superseded: true`.** Restores superseded passages, ranked by today's stale rule (below their successor), each carrying `superseded_at`, `superseded_by` and `supersession_reason`. Plan decides whether to keep the stale rule's ordering only or also apply a real score margin, and says why.
3. **Mark every passage.** Each passage record carries `belief` (`current` or `superseded`) whenever belief data is available, not only when reranked. With `belief_aware: false`, Plan decides whether exclusion still applies (recommended: yes, since exclusion is about currency, not ranking) and documents it.
4. **Docs, schemas, capabilities, changelog:** params and result schemas, `ipc-mcp-reference`, `integrator-guide` (citing passages after revisions), correct ADR-0806's \"score is lowered\" sentence or amend it with a new ADR, a feature string (for example `passages_exclude_superseded`), MCP tool param, and a changelog fragment that calls out the default change.

## Constraints

- This changes default results, so it belongs in a minor release (0.25.0 is one). Call it out in the changelog.
- No storage, WAL or migration change. No new retrieval tuning beyond the exclusion.
- Graph search and edge reads are out of scope; they already apply belief params.

## Acceptance criteria

1. #1052's repro (revise a chunk, then search): the default search returns only the current text for that chunk, in `vector` and `hybrid` modes, with and without `queries`, and with reranking on (regression tests).
2. `include_superseded: true` returns both, the superseded one ranked below its successor and carrying `superseded_at`, `superseded_by` and `belief: \"superseded\"`.
3. A pending document supersession (future `superseded_at`) is still returned by default.
4. `num_results` current passages are returned when enough exist, even if superseded candidates ranked higher.
5. Schemas, docs, MCP and capabilities updated; contract tests pass; full suite and e2e jobs pass.

## References

#1052, ADR-0705, ADR-0707, ADR-0806, ADR-0752; `crates/core/src/search.rs` (`search_passages*`, `belief_anchor_groups`, `belief_facts`), `crates/core/src/staged_search.rs`, `crates/core/src/contract/passages.rs`, `crates/core/src/handlers.rs` (`handle_search_passages`)."

## Background

When `knowledge_process_document` revises a chunk, the old episode is correctly marked superseded (`superseded_at`, `superseded_by`, `supersession_reason: "revision"`). Passage search nevertheless returns its text as an ordinary passage. The existing belief-aware ranking only orders a stale passage just below its successor; in the #1052 reproduction the two scores differ by about 1e-9 (0.758757965 vs 0.758757964), so the documented claim that a demoted passage's score "is lowered" has no practical effect. Passage records also carry no supersession fields, and `belief` appears only on reranked passages. A revised chunk keeps its `name`, so a client that de-duplicates or cites by `name` cannot tell the current record from the replaced one.

The consequence is that an answering client can quote text that has been replaced. Document mode makes this routine, since every edit supersedes the changed chunks. The fix is to make currency a filter rather than a ranking nudge: superseded passages stop appearing by default, remain available on request, and every passage says which kind it is.

Existing behaviour this builds on: a pending document supersession with a future `superseded_at` is still live (ADR-0707); belief-aware ranking is on by default in `vector` and `hybrid` modes (ADR-0806); graph search and edge reads already apply belief parameters.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Search returns only current text by default (Priority: P1)

A client answers questions from the top passages of `knowledge_search_passages`. After a document chunk is revised, the client must get the current text and never the replaced text, without having to know about supersession.

**Why this priority**: This is the correctness bug. Everything else is supporting detail.

**Independent Test**: Ingest a document, revise one chunk via `knowledge_process_document`, then search for that chunk's content with default parameters in each mode. Only the current text is returned.

**Acceptance Scenarios**:

1. **Given** a chunk revised so its old episode is superseded in the past, **When** `knowledge_search_passages` runs with default parameters in `vector` mode, **Then** only the current passage for that chunk is returned.
2. **Given** the same state, **When** the search runs in `hybrid` mode, with staged retrieval, with `queries` variants, and with reranking on, **Then** in every case the superseded passage is absent.
3. **Given** a superseded passage that would rank above several current passages and `num_results: N` with at least N current matches, **When** the search runs, **Then** exactly N current passages are returned (exclusion happens before the limit).
4. **Given** a document supersession whose `superseded_at` is in the future, **When** the search runs by default, **Then** that passage is still returned and marked `current`.

---

### User Story 2 - Opt in to superseded passages with full provenance (Priority: P2)

An auditing or history-oriented client wants to see replaced text alongside the current text, with enough metadata to tell them apart.

**Why this priority**: Preserves access to history that the default change would otherwise hide; needed for a safe default change.

**Independent Test**: With the same revised chunk, search with `include_superseded: true`; both records come back, distinguishable by metadata, the superseded one ranked below its successor.

**Acceptance Scenarios**:

1. **Given** a revised chunk, **When** the search runs with `include_superseded: true`, **Then** both the current and the superseded passage are returned, and the superseded one ranks below its successor.
2. **Given** the same search, **When** the superseded passage is inspected, **Then** it carries `superseded_at`, `superseded_by`, `supersession_reason` and `belief: "superseded"`.
3. **Given** the same search, **When** the current passage is inspected, **Then** it carries `belief: "current"` and no supersession fields.

---

### User Story 3 - Every passage states its belief (Priority: P2)

A client that de-duplicates or cites by `name` needs a field that separates a current record from a replaced one that shares its `name`, whatever retrieval options were used.

**Why this priority**: Makes the opt-in output and any client-side handling unambiguous.

**Independent Test**: Run searches with reranking on and off, and with `belief_aware` true and false; every returned passage carries `belief` whenever belief data exists.

**Acceptance Scenarios**:

1. **Given** any search that returns passages with belief data available, **When** results are inspected, **Then** each passage has `belief` of `current` or `superseded`, including passages that were not reranked.
2. **Given** `belief_aware: false` (or the workspace default turned off), **When** the search runs by default, **Then** the exclusion rule still applies, because it concerns currency and not ranking; the behaviour is documented.

---

### User Story 4 - Integrators can discover and adopt the change (Priority: P3)

Integrators and operators need to learn that default results changed and how to detect and control it.

**Why this priority**: The change alters default output in a minor release; it must be discoverable and documented.

**Independent Test**: Check the capability list, the MCP tool definition, the published schemas, the docs and the changelog fragment.

**Acceptance Scenarios**:

1. **Given** a running service, **When** a client reads its capabilities, **Then** a feature string for passage superseded-exclusion is present.
2. **Given** the MCP tool list, **When** the passage search tool's parameters are read, **Then** `include_superseded` is described.
3. **Given** the changelog fragment, **When** read, **Then** it states plainly that default `knowledge_search_passages` results now omit superseded passages and names `include_superseded: true` as the way back.

---

### Edge Cases

- A passage's episode is superseded at exactly the query instant: it counts as no longer believed (superseded at or before the query instant).
- A passage's episode has `superseded_at` set but `superseded_by` is absent or unresolvable: it is still excluded by default and, with the opt-in, returned with whatever supersession fields exist.
- A chunk whose only matching episode is superseded: the default search returns nothing for it and does not fall back to the superseded text.
- Fewer than `num_results` current passages exist: return only those, never padded with superseded ones unless `include_superseded: true`.
- Belief data is unavailable for a passage: `belief` is omitted rather than guessed, and the passage is not excluded.
- A superseded passage with a successor that is not itself in the result set (for example the successor falls outside `num_results`, or outside a staged candidate set) when `include_superseded: true`: ordering stays consistent with the existing stale rule.
- `include_superseded: true` combined with `belief_aware: false`: superseded passages are returned and marked, ordered without the stale-rule demotion.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: By default, `knowledge_search_passages` MUST NOT return a passage whose episode has `superseded_at` set to an instant at or before the query instant.
- **FR-002**: A passage whose episode has a `superseded_at` in the future (pending document supersession, ADR-0707) MUST still be returned by default and marked `current`.
- **FR-003**: The exclusion in FR-001 MUST apply in every retrieval path: `vector`, `hybrid`, staged retrieval, requests with `queries` variants, and reranked results.
- **FR-004**: Exclusion MUST take effect before `num_results` is applied, so the caller receives up to `num_results` current passages whenever that many exist.
- **FR-005**: `knowledge_search_passages` MUST accept an optional boolean `include_superseded` (default `false`). When `true`, superseded passages are returned in addition to current ones.
- **FR-006**: With `include_superseded: true`, each superseded passage MUST carry `superseded_at`, `superseded_by`, `supersession_reason` and `belief: "superseded"`, and MUST rank below its successor under the existing stale rule.
- **FR-007**: Every returned passage MUST carry `belief` (`current` or `superseded`) whenever belief data is available, regardless of whether it was reranked.
- **FR-008**: The default exclusion MUST also apply when belief-aware ranking is turned off (`belief_aware: false` or the workspace default off), unless the Plan stage records a justified exception; the final behaviour MUST be documented.
- **FR-009**: With `include_superseded: true`, the Plan stage MUST decide whether ordering relies on the stale rule alone or also applies a real score margin, and record the rationale.
- **FR-010**: The request parameter schema, result schema, `ipc-mcp-reference`, and `integrator-guide` (including guidance on citing passages after revisions) MUST be updated to describe `include_superseded`, the new default, and the passage-level `belief` and supersession fields.
- **FR-011**: ADR-0806's statement that a demoted passage's `score` "is lowered as well" MUST be corrected, or amended by a new ADR numbered by this issue number (`docs/adr/1054-<slug>.md`).
- **FR-012**: A capability feature string (for example `passages_exclude_superseded`) MUST be advertised.
- **FR-013**: The MCP tool for passage search MUST expose `include_superseded` with a matching description, and the tool registry's tests and counts MUST stay consistent.
- **FR-014**: A changelog fragment `changelog.d/1054-<slug>.md` MUST call out the default change, name `include_superseded: true` as the opt-out, and follow the raw-socket-client rules in `changelog.d/README.md`; `CHANGELOG.md` MUST NOT be edited.
- **FR-015**: The change MUST NOT alter storage, WAL format or require any migration, and MUST NOT add retrieval tuning beyond the exclusion (plus any margin decided under FR-009).
- **FR-016**: Graph search and edge read behaviour MUST remain unchanged.

### Key Entities *(if applicable)*

- **Passage**: A search result derived from an episode; gains `belief` on every record and, when superseded, `superseded_at`, `superseded_by` and `supersession_reason`.
- **Episode supersession**: The existing state of an episode replaced by a revision, with `superseded_at`, `superseded_by` and `supersession_reason`; may be pending (future `superseded_at`).
- **Belief**: `current` or `superseded`, evaluated at the query instant.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: In the #1052 reproduction (revise a chunk, then search), a default search returns the current text and zero superseded text for that chunk in `vector` and `hybrid` modes, with and without `queries`, and with reranking on.
- **SC-002**: With `include_superseded: true`, the same search returns both records, the superseded one ranked below its successor and carrying `superseded_at`, `superseded_by` and `belief: "superseded"`.
- **SC-003**: A passage with a future `superseded_at` is returned by default in 100% of tested modes.
- **SC-004**: Whenever at least `num_results` current passages match, exactly `num_results` current passages are returned even when superseded candidates would have ranked higher.
- **SC-005**: Published schemas, docs, capabilities, the MCP tool definition and the changelog fragment are all updated; the contract tests, full suite and e2e jobs pass.

## Assumptions

- "Query instant" is the service's current time at request evaluation; no `as_of`-style parameter is introduced here.
- Exclusion keeps applying with `belief_aware: false` (the recommendation in the issue); Plan may record an exception only with a stated reason.
- A superseded passage's ranking under `include_superseded: true` keeps the existing stale rule as the baseline; whether a real score margin is added is a Plan decision (FR-009).
- `belief` is omitted, not guessed, when belief data is unavailable.
- The change ships in a minor release (0.25.0) and is not versioned behind a flag beyond `include_superseded`.
- Spec Kit and ADR numbering follow repository conventions: ADR file named by this issue number if one is needed.

## Out of Scope *(optional)*

- Graph search and edge read changes (they already apply belief parameters).
- Storage, WAL or migration changes.
- Any new retrieval tuning, scoring or ranking beyond the exclusion (and a margin only if FR-009 decides on one).
- An `as_of` / point-in-time passage query.
- Changes to how supersession is recorded by `knowledge_process_document`.

## Source References *(optional)*

- #1052 (reporter-facing record)
- ADR-0705, ADR-0707, ADR-0752, ADR-0806
- `crates/core/src/search.rs` (`search_passages*`, `belief_anchor_groups`, `belief_facts`), `crates/core/src/staged_search.rs`, `crates/core/src/contract/passages.rs`, `crates/core/src/handlers.rs` (`handle_search_passages`)
- `docs/ipc-mcp-reference.md` (passage search and capabilities), `docs/configuration.md` (`LCG_PASSAGE_BELIEF_AWARE`)
