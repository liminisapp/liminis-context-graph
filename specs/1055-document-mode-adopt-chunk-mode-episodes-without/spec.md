# Feature Specification: Document mode adopts chunk-mode episodes that have no `doc_id`

**Feature Branch**: `fabrik/issue-1055`
**Created**: 2026-12-08
**Status**: Specified
**Input**: User description: "Implements community request #1053. #1053 is the reporter-facing record; this is the spec.

## Problem

The first `knowledge_process_document` revision for a document is meant to supersede the episodes earlier chunk-mode ingest wrote for it (`mode_transition_superseded_episode_uuids`, 0.20.0). The baseline is loaded by `doc_id` only (`crates/core/src/db.rs`, `document_baseline_episodes`: `ep.doc_id = $doc_id`), and chunk-eligible rows in it become `mode_transition_uuids` (`crates/core/src/document/diff.rs`, `Baseline::from_episodes`).

Correction to #1053's premise: `knowledge_process_chunk` does accept an optional `doc_id` (since #707), and a client that sent it gets a working transition. But `doc_id` is optional, never defaulted from `source_file`, and the integrator guide never tells chunk-mode clients to send it. So most chunk-mode episodes have no `doc_id`, the transition list is empty, and the old episodes stay live beside the document-mode ones. The same text is then returned twice by passage search and counted twice in the graph.

The workaround is unsafe: `knowledge_delete_by_source` also matches document-mode rows (they store `source_file` equal to `doc_id`), so a client must know whether a document-mode revision already exists.

## Change

1. **Wider baseline for the mode transition.** When loading a document's baseline, also take live chunk-eligible episodes in the same group that have **no** `doc_id` and belong to the document by:
   1. stored `source_file` equal to the document's `doc_id` (byte equality, as `knowledge_delete_by_source` does), then
   2. for legacy rows with no stored `source_file`, the same safe legacy rule `knowledge_delete_by_source` uses (`crate::source_identity`, #853).
   Never a prefix or substring match. Episodes with a *different* `doc_id` are never adopted.
2. These rows go into `mode_transition_uuids` and are superseded exactly as `doc_id`-matched chunk rows are today. Plan says whether this applies only on a document's first document-mode revision or on every revision (recommended: every revision, so stragglers written later in chunk mode are also adopted), and how it interacts with the document lock (chunk-mode calls without `doc_id` don't take it).
3. **Docs:** `integrator-guide` says chunk-mode clients that may later switch should send `doc_id` (or a `source_file` equal to the future `doc_id`), and what the fallback matches. Changelog fragment.

## Constraints

- A document with no chunk-mode rows is unaffected. Document-mode rows are never matched by the fallback.
- No storage, WAL or migration change. Replay must reach the same state (the adoption is decided at ingest and recorded the way today's transition is).

## Acceptance criteria

1. #1053's repro (chunk with `source_file: "notes/legacy.md"` and no `doc_id`, then a document with `doc_id: "notes/legacy.md"`) returns the chunk episode in `mode_transition_superseded_episode_uuids` and marks it superseded.
2. A legacy chunk row with no `source_file`, attributed by the legacy rule, is also adopted.
3. A chunk row with a different `doc_id`, or a `source_file` that only shares a prefix, is not adopted.
4. A document with no chunk-mode rows behaves as today (test).
5. WAL replay reproduces the supersession. Full suite and e2e jobs pass.

## References

#1053, #707, #853, ADR-0707; `crates/core/src/db.rs` (`document_baseline_episodes`, the `knowledge_delete_by_source` matching around `source_identity`), `crates/core/src/document/diff.rs`, `crates/core/src/document/ingest.rs`, `crates/core/src/handlers/chunk_ingest.rs`, `docs/integrator-guide.md`."

## Background

A document's first `knowledge_process_document` revision is meant to supersede the episodes that earlier chunk-mode ingest (`knowledge_process_chunk`) wrote for the same document, and to report them as `mode_transition_superseded_episode_uuids`. Today the service finds those episodes only by a matching `doc_id`. `doc_id` is optional on chunk-mode calls, is never defaulted from `source_file`, and the integrator guide does not tell chunk-mode clients to send it. Most chunk-mode episodes therefore carry no `doc_id`, the mode transition finds nothing to supersede, and the old episodes stay live next to the new document-mode ones. The same text is then returned twice by passage search and counted twice in the graph.

(#1053 assumed chunk mode could not carry a `doc_id`. It can, since #707, and a client that sends it already gets a working transition. The gap is the common case where the client did not send it.)

The client-side workaround is unsafe. `knowledge_delete_by_source` also matches document-mode rows, because they store `source_file` equal to the document's `doc_id`. A client would have to know whether a document-mode revision already exists before calling it.

Chunk-mode rows are attributed to a source in two ways, both already used elsewhere in the service. A row's stored `source_file` is compared byte for byte with the key. A legacy row with no stored `source_file` is attributed by the conservative legacy rule that `knowledge_delete_by_source` applies (#853). The existing design (ADR-0785) deliberately avoids guessing and does no `chunk_id`-prefix adoption; this change keeps that stance by adopting only on exact source identity.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Chunk-mode episodes with a matching `source_file` are superseded by the first document revision (Priority: P1)

A client has been ingesting a file with `knowledge_process_chunk`, sending `source_file: "notes/legacy.md"` and no `doc_id`. It then switches to `knowledge_process_document` with `doc_id: "notes/legacy.md"`. The old chunk-mode episodes are superseded and reported, so the text exists once.

**Why this priority**: This is the reported defect (#1053) and the common real-world case. Without it, switching modes silently duplicates content.

**Independent Test**: Ingest one chunk with `source_file: "notes/legacy.md"` and no `doc_id`. Then process a document with `doc_id: "notes/legacy.md"`. The chunk episode's UUID appears in `mode_transition_superseded_episode_uuids`, the episode is marked superseded, and a passage search for its text returns the text once.

**Acceptance Scenarios**:

1. **Given** a live chunk-mode episode with `source_file` `notes/legacy.md` and no `doc_id`, **When** a document revision is processed with `doc_id` `notes/legacy.md` in the same group, **Then** that episode is listed in `mode_transition_superseded_episode_uuids` and is marked superseded.
2. **Given** several chunk-mode episodes of one file, all without `doc_id` and all with the matching `source_file`, **When** the document revision is processed, **Then** all of them are superseded in the same commit.
3. **Given** an episode already superseded or removed, **When** the document revision is processed, **Then** it is not listed again and nothing about it changes.

---

### User Story 2 - Legacy chunk-mode episodes with no stored `source_file` are adopted by the safe legacy rule (Priority: P2)

Older chunk-mode data stored no `source_file`. Where the same legacy rule that `knowledge_delete_by_source` uses attributes such an episode to the document, the document revision adopts it.

**Why this priority**: It completes the fix for existing data. It is lower than Story 1 because it affects only pre-`source_file` rows.

**Independent Test**: Create a chunk-mode episode with no `doc_id` and no stored `source_file` that the legacy rule attributes to `notes/legacy.md`. Process a document with that `doc_id`. The episode is superseded and reported.

**Acceptance Scenarios**:

1. **Given** a live legacy episode with no `doc_id` and no stored `source_file` that the legacy rule attributes to the document's `doc_id`, **When** the document revision is processed, **Then** it is superseded and reported.
2. **Given** a legacy episode the legacy rule does not attribute to the document (including one it declines to attribute), **When** the document revision is processed, **Then** it is left untouched.

---

### User Story 3 - Unrelated episodes are never adopted (Priority: P1)

The fallback must not supersede content that belongs to something else. A wrong adoption silently deletes live knowledge, which is worse than the duplication this change fixes.

**Why this priority**: This is the safety bound on Stories 1 and 2, so it ships with them.

**Independent Test**: In one group, ingest chunk-mode episodes with (a) a different `doc_id`, (b) a `source_file` that only shares a prefix or substring with the document's `doc_id`, (c) the matching `source_file` but in a different group, and (d) a document-mode episode of another document. Process the document revision. None of them is superseded or reported.

**Acceptance Scenarios**:

1. **Given** a chunk-mode episode with a `doc_id` different from the document's, **When** the revision is processed, **Then** it is not adopted, even if its `source_file` equals the document's `doc_id`.
2. **Given** a chunk-mode episode whose `source_file` is `notes/legacy.md.bak` or `notes/`, **When** a document with `doc_id` `notes/legacy.md` is processed, **Then** it is not adopted.
3. **Given** a matching chunk-mode episode in a different group, **When** the revision is processed, **Then** it is not adopted.
4. **Given** document-mode episodes, from this or any other document, **When** the fallback runs, **Then** none is matched by it.

---

### User Story 4 - Documents without chunk-mode rows, and replay, are unaffected (Priority: P1)

Documents that never had chunk-mode rows behave exactly as before. Replaying the WAL reproduces the adoption.

**Why this priority**: The change must be invisible to everyone who is not affected, and must not break recovery or rebuild.

**Independent Test**: Process a document that has no chunk-mode rows and compare the result with current behaviour. Separately, perform the Story 1 scenario, replay the WAL into an empty database, and compare final state.

**Acceptance Scenarios**:

1. **Given** a document with no chunk-mode rows, **When** it is processed, **Then** the response and resulting state are identical to today's, and `mode_transition_superseded_episode_uuids` is empty.
2. **Given** the Story 1 scenario has completed, **When** the WAL is replayed into a fresh database, **Then** the adopted episodes are superseded exactly as in the live run.

---

### User Story 5 - Chunk-mode clients are told how to make the later switch clean (Priority: P2)

Integrators learn from the documentation what to send in chunk mode so a later move to document mode supersedes cleanly, and what the fallback matches.

**Why this priority**: The fallback is a safety net. The documented contract is what lets clients rely on it.

**Independent Test**: Read the integrator guide and changelog fragment. The guidance, the fallback's match rules and the explicit exclusions are present and agree with the behaviour.

**Acceptance Scenarios**:

1. **Given** the integrator guide, **When** a chunk-mode client reads it, **Then** it says to send `doc_id`, or a `source_file` equal to the future `doc_id`, if the client may later switch to document mode.
2. **Given** the integrator guide, **When** a reader looks for the fallback, **Then** it states what is matched (exact `source_file`, then the legacy rule for rows with no `source_file`) and what is not (prefixes, substrings, rows with another `doc_id`, document-mode rows).

---

### Edge Cases

- Chunk-mode rows written after the first document revision, still without `doc_id`, are adopted by the next revision (see Assumptions).
- A chunk-mode row carrying the matching `doc_id` is adopted as today and must not be listed twice when it also matches by `source_file`.
- A chunk-mode row whose `source_file` matches but whose `doc_id` is set to a different document is not adopted.
- `source_file` comparison is byte equality, with no normalization of case, separators, `./` prefixes or trailing slashes.
- Two documents with different `doc_id` values in one group only ever adopt rows for their own `doc_id`.
- A chunk-mode call without `doc_id` that runs concurrently with a document revision for the same document is absorbed by the existing concurrency behaviour (see Assumptions).
- Rows that are removed, already superseded, or not chunk-eligible are not adopted.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: When a document revision loads its baseline, it MUST also take live chunk-eligible episodes in the same group that have no `doc_id` and whose stored `source_file` is byte-equal to the document's `doc_id`.
- **FR-002**: When a document revision loads its baseline, it MUST also take live chunk-eligible episodes in the same group that have no `doc_id` and no stored `source_file` and that the legacy attribution rule used by `knowledge_delete_by_source` (#853) attributes to the document's `doc_id`.
- **FR-003**: The fallback MUST NOT use prefix or substring matching of any kind, including `chunk_id` prefixes.
- **FR-004**: The fallback MUST NOT adopt an episode that has a `doc_id` different from the document's, whatever its `source_file`.
- **FR-005**: The fallback MUST NOT adopt document-mode episodes of this or any other document.
- **FR-006**: The fallback MUST NOT adopt episodes from another group.
- **FR-007**: Episodes adopted by the fallback MUST be handled the same as `doc_id`-matched chunk-mode episodes: they are superseded in the revision's commit and reported in `mode_transition_superseded_episode_uuids`.
- **FR-008**: An episode that matches both by `doc_id` and by the fallback MUST appear once in the baseline and once in the reported list.
- **FR-009**: A document with no chunk-mode rows MUST behave exactly as before, including the response and the resulting state.
- **FR-010**: The change MUST NOT alter storage, the WAL format, or require a migration. Replaying the WAL MUST reproduce the same supersession as the live run, with adoption decided at ingest and recorded the way today's mode transition is recorded.
- **FR-011**: The integrator guide MUST tell chunk-mode clients that may later switch to document mode to send `doc_id`, or a `source_file` equal to the future `doc_id`, and MUST state what the fallback matches and what it does not.
- **FR-012**: A changelog fragment MUST describe the behaviour change, in `changelog.d/<issue>-<slug>.md` form, without editing `CHANGELOG.md`.
- **FR-013**: Tests MUST cover: the #1053 repro; a legacy row with no `source_file`; a different `doc_id`; a prefix-only `source_file`; a document with no chunk-mode rows; and WAL replay reproducing the supersession.

### Key Entities *(if applicable)*

- **Document baseline**: The set of live episodes a document revision is compared against. It gains chunk-mode episodes attributed by source identity rather than by `doc_id`.
- **Mode-transition set**: The chunk-mode episodes of a document that a document-mode revision supersedes and reports as `mode_transition_superseded_episode_uuids`.
- **Source identity**: The relation between an episode and a document, either exact `source_file` equality or the legacy attribution rule for rows with no stored `source_file`. It is the same notion `knowledge_delete_by_source` uses.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: In the #1053 repro, the chunk episode is in `mode_transition_superseded_episode_uuids` and is marked superseded, and passage search returns its text once instead of twice.
- **SC-002**: A legacy chunk-mode row with no `source_file`, attributed by the legacy rule, is superseded by the document's first revision.
- **SC-003**: In tests, no episode with a different `doc_id`, a prefix-only or substring-only `source_file`, a different group, or document-mode origin is superseded by the fallback (zero false adoptions).
- **SC-004**: A document with no chunk-mode rows yields byte-identical responses and state compared with the previous behaviour.
- **SC-005**: Replaying the WAL into an empty database reproduces the same superseded set as the live run.
- **SC-006**: The full test suite and e2e jobs pass.
- **SC-007**: The integrator guide and changelog fragment describe the send-`doc_id` guidance and the fallback's match and exclusion rules.

## Assumptions

- **Every revision, not only the first.** The fallback applies on every document-mode revision, so chunk-mode rows written later without `doc_id` are adopted by the next revision. This matches the existing rule that a mode transition is superseded at every commit (ADR-0785, FR-023). The Plan stage may revisit it only if it finds a correctness reason.
- **Document lock.** Chunk-mode calls without `doc_id` do not take the per-document lock. A chunk write that lands during a revision is handled by the existing guarded statements and stale rule, and is adopted by the next revision. The Plan stage confirms this holds and says how.
- **Same attribution as `knowledge_delete_by_source`.** "Belongs to the document" reuses that function's definition (byte-equal `source_file`, then the #853 legacy rule), so the two operations agree.
- **No new client-visible fields.** Adopted rows are reported in the existing `mode_transition_superseded_episode_uuids` list. The response does not distinguish adoption by `doc_id` from adoption by source.
- **Chunk-eligible** means what it means today for `doc_id`-matched baseline rows. The fallback does not widen that definition.
- **Adoption is irreversible once superseded.** It follows the same recovery path as today's mode transition.

## Out of Scope *(optional)*

- Defaulting `doc_id` from `source_file` in `knowledge_process_chunk`.
- Prefix, substring, glob or normalized-path matching, and `chunk_id`-prefix adoption.
- Adopting chunk-mode rows that have a different `doc_id`.
- Changes to `knowledge_delete_by_source` semantics.
- Any storage, WAL or migration change, or a backfill of `doc_id` onto existing episodes.
- A new response field or option to opt out of adoption.

## Source References *(optional)*

- #1053 (community request), #707 (optional `doc_id` on chunk mode), #853 (legacy source attribution), ADR-0707, ADR-0785 (document-mode revisions; mode transition FR-023; per-document lock)
- `crates/core/src/db.rs` (`document_baseline_episodes`; the `knowledge_delete_by_source` matching around `source_identity`)
- `crates/core/src/document/diff.rs` (`Baseline::from_episodes`), `crates/core/src/document/ingest.rs`, `crates/core/src/handlers/chunk_ingest.rs`
- `docs/integrator-guide.md`, `docs/ipc-mcp-reference.md`
