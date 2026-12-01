# Feature Specification: Document-scoped short-name resolution

**Feature Branch**: `fabrik/issue-973`
**Created**: 2026-12-01
**Status**: Specified
**Input**: User description:

> Implements community report #971. The design follows the triage comment on that issue and its correction: forward references, per chunk, scoped to `doc_id`, and **no aliases**.
>
> ## Problem
>
> Short-name resolution (#958, ADR-0958, `apply_short_name_resolution` in `crates/core/src/episode.rs`) only compares entities extracted from one episode.
>
> On real documents, a person is named in full once and by first name in later sections, and every section is its own episode. So the rule never fires. On four real notes (30 chunks, `v0.22.0-rc.1`, `claude-haiku-5-5`), 19 of 83 Person entities were first-name duplicates of a full-name Person, and none shared an episode with it. Within one chunk, the model already emits only the full name.
>
> ## Change
>
> ### 1. Document-scoped short-name resolution (Phase B)
>
> This applies to an extracted entity when all of these hold:
> - the episode has a `doc_id` (document mode, or chunk mode with a `doc_id`);
> - its type has `short_name_resolution: true`;
> - the within-episode rule (#958) didn't merge it.
>
> **Candidates:** entities of the same group and the same entity type that are `MENTIONS`-linked from the document's **live** episodes (`ep.group_id = $gid AND ep.doc_id = $doc_id AND ep.superseded_at IS NULL`, as in `Db::live_episode_uuids_for_doc`). This includes the current revision's pending episodes, since document mode writes units one at a time (ADR-0785 §4) and earlier sections' entities are already in the graph. Exclude merged-away tombstones. A candidate's name must have the extracted name as a **strict whole-token prefix**, using #958's matching rules exactly (`crate::short_name`: trim, collapse whitespace, case-insensitive, whole tokens, fewer tokens).
>
> **Outcomes:**
> - **Exactly one candidate:** resolve to it like an exact-name match. Add a new `PhaseBResult` variant beside `NameMatch` / `AliasMatch`. It skips the veto, embedding and LLM steps, respects the origin guard (`protected` → `link_only`), and merges the summary as an exact match does. Count it in `dedup_paths.short_name_document`.
> - **Two or more:** no merge. Count it in `short_name_ambiguous`, then continue with the normal steps.
> - **None:** the normal steps, unchanged.
>
> **Order:** this check runs **before** the exact-name and alias steps, because the document is more specific evidence than a group-wide name. A leftover "Dana" entity isn't a candidate for "Dana", since a strict prefix is required.
>
> **Batching:** look up the candidate set once per episode, not once per entity, and only when the ontology has a short-name type and the episode has a `doc_id`. With no `doc_id`, there are no extra queries.
>
> ### 2. No aliases
>
> A document-scope merge records **no** alias, and after #972 neither does any short-name merge. Aliases are group-wide and persistent. The document-scope lookup is recomputed from the document's live episodes every time, so it follows the document's current content.
>
> ### 3. Reporting
>
> - `short_name_document` in `DedupPathCounts`, and everywhere `short_name` is reported: the process result for chunk and document, the result schemas and `contract/`, the MCP tool description and telemetry.
> - Feature string `short_name_resolution_document` in `FEATURES` and the reference table.
>
> ## Acceptance criteria
>
> All in a new test module or the existing short-name tests, using canned model output and a strict ontology with `short_name_resolution: true` on Person.
>
> 1. A document of three sections: "Dana Whitfield" in section 1, "Dana" only in sections 2 and 3. The result is **one** Person entity, every edge from sections 2–3 points at it, `short_name_document` is 2, and its `aliases` is `[]`.
> 2. The document names "Dana Whitfield" and "Dana Brandt", and a later section names only "Dana". No merge, and it's counted as ambiguous.
> 3. Without the flag, on a type without it, or on an episode with no `doc_id`, behaviour is unchanged. Existing dedup and short-name tests pass unmodified.
> 4. **Scope:**
>    - a "Dana" in a *different* document doesn't resolve to the first document's "Dana Whitfield";
>    - a superseded episode's entities aren't candidates. A revision that removes the "Dana Whitfield" section and changes a "Dana" section resolves "Dana" by the normal steps.
> 5. **Re-ingest:** a revision that changes only a first-name section still resolves it to the full-name entity, through the unchanged section's live episode.
> 6. WAL replay and rebuild reproduce the same graph.
> 7. Docs:
>    - `docs/ontology.md`: the short-name section covers the document scope, forward references only, and the same-first-name risk within a document;
>    - `docs/ipc-mcp-reference.md`: the counter and the feature string;
>    - ADR-0958 is amended, or ADR-0971 is added;
>    - a changelog fragment (Added). It needs no storage migration.
>
> The live check on the reporter's notes happens on the release candidate, not in this PR.
>
> ## Out of scope
>
> - **Backward references:** a first name used *before* the full name appears in the document. That would need merging entities at the document commit.
> - Resolution across documents.
> - Episodes without a `doc_id`.
> - Repairing existing graphs. Re-ingest fixes them.
>
> ## References
>
> - `crates/core/src/episode.rs`: `apply_short_name_resolution`, the `PhaseBResult` handling (`NameMatch`, `AliasMatch`) and `DedupPathCounts`
> - `crates/core/src/short_name.rs`
> - `crates/core/src/db.rs`: `live_episode_uuids_for_doc`, the `MENTIONS` queries
> - `docs/adr/0958-short-name-resolution.md`, `docs/adr/0785-document-mode-revisions-and-commit-boundary.md`, `docs/adr/0959-entity-aliases.md`
> - #972, which removes the alias write. This issue is blocked by it, since both touch the short-name code in `episode.rs`.

## Background

Short-name resolution (#958, ADR-0958) merges a first-name entity into a full-name entity of the same type, but only when both were extracted from the **same episode**. Real documents are ingested one section per episode: a person is named in full once and by first name in later sections. The rule therefore never fires on them. On four real notes (30 chunks, `v0.22.0-rc.1`, `claude-haiku-5-5`), 19 of 83 Person entities were first-name duplicates of a full-name Person, and none shared an episode with its full-name counterpart. Within a single chunk the model already emits only the full name, so the within-episode rule has nothing to merge.

This feature (community report #971) extends short-name resolution to the **document scope**. A first name resolves to the single full name already present in the same document's live content. It uses forward references only, and it records no aliases, since aliases are group-wide and persistent (ADR-0959) and #972 removed the alias write from short-name merges. #972 has merged, so this work is unblocked.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - First name in a later section resolves to the full name (Priority: P1)

A user ingests a multi-section document with an ontology whose Person type has short-name resolution enabled. The full name "Dana Whitfield" appears in section 1, and later sections refer only to "Dana". The graph should contain one Person for Dana, with all later mentions and edges attached to it.

**Why this priority**: This is the reported defect and the core value. About a quarter of Person entities on real notes were duplicates of this kind.

**Independent Test**: Ingest a three-section document with canned model output: "Dana Whitfield" in section 1, "Dana" only in sections 2 and 3. Check the resulting graph.

**Acceptance Scenarios**:

1. **Given** a three-section document where section 1 names "Dana Whitfield" and sections 2 and 3 name only "Dana", **When** all sections are ingested, **Then** exactly one Person entity exists, every edge from sections 2 and 3 points at it, `short_name_document` is 2, and its `aliases` is `[]`.
2. **Given** the same document, **When** the graph is rebuilt from the WAL or the WAL is replayed, **Then** the resulting graph is identical.

---

### User Story 2 - Ambiguous first names are never merged (Priority: P1)

If the document names more than one full name that the short name could refer to, the system must not guess.

**Why this priority**: A wrong merge is worse than a duplicate, because it corrupts the graph. Safety here is part of the minimum viable feature.

**Independent Test**: Ingest a document naming "Dana Whitfield" and "Dana Brandt", with a later section naming only "Dana".

**Acceptance Scenarios**:

1. **Given** a document whose live episodes mention both "Dana Whitfield" and "Dana Brandt", **When** a later section extracts "Dana", **Then** no document-scope merge happens, `short_name_ambiguous` is incremented, and the normal dedup steps run unchanged.

---

### User Story 3 - Resolution respects document and revision scope (Priority: P1)

Candidates come only from the same document's **live** episodes. Other documents and superseded content are never candidates, and a re-ingested revision resolves against current content.

**Why this priority**: Cross-document or stale-revision merges would silently corrupt the graph. The document scope is what makes the rule safe.

**Independent Test**: Run three scenarios: a "Dana" in a different document, a revision that removes the full-name section, and a revision that changes only a first-name section.

**Acceptance Scenarios**:

1. **Given** document A with "Dana Whitfield" and a separate document B that names only "Dana", **When** B is ingested, **Then** B's "Dana" does not resolve to A's "Dana Whitfield".
2. **Given** a revision that removes the "Dana Whitfield" section and changes a "Dana" section, **When** the revision is ingested, **Then** the superseded episode's entities are not candidates and "Dana" resolves through the normal steps.
3. **Given** a revision that changes only a first-name section, **When** it is ingested, **Then** "Dana" still resolves to the full-name entity through the unchanged section's live episode.
4. **Given** a leftover "Dana" entity from an earlier ingest, **When** a new "Dana" is extracted, **Then** the leftover is not a candidate, because a strict prefix is required.

---

### User Story 4 - Unchanged behaviour when the feature does not apply (Priority: P2)

Nothing changes for types without the flag, ontologies with no short-name type, or episodes without a `doc_id`.

**Why this priority**: This is a regression guard. It must not cost extra queries or alter existing results.

**Independent Test**: Run the existing dedup and short-name tests unmodified. Add cases for an unflagged type and an episode with no `doc_id`.

**Acceptance Scenarios**:

1. **Given** an entity type without `short_name_resolution: true`, **When** its entities are extracted from a document, **Then** document-scope resolution does not run and results are identical to before.
2. **Given** an episode with no `doc_id`, **When** it is processed, **Then** no document-scope candidate lookup is issued and results are identical to before.
3. **Given** the existing dedup and short-name tests, **When** they run, **Then** they pass unmodified.

---

### User Story 5 - Operators can see the new behaviour (Priority: P2)

Operators and API clients can see how many entities resolved through the document scope, and can discover that the capability exists.

**Why this priority**: Without reporting, the effect can't be verified on a release candidate and clients can't feature-detect it.

**Independent Test**: Check the process results, schemas, tool description, telemetry and feature list after a document ingest.

**Acceptance Scenarios**:

1. **Given** a document ingest where document-scope merges occurred, **When** the process result is returned (chunk or document), **Then** `dedup_paths.short_name_document` holds the count, and the schemas, `contract/` and MCP tool description include it.
2. **Given** a client querying capabilities, **When** it lists features, **Then** `short_name_resolution_document` is present and is documented in the reference table.

---

### Edge Cases

- The extracted name equals a candidate's name exactly (e.g. a leftover "Dana"). It is not a strict prefix, so it is not a candidate. Exact-name and alias steps apply as normal.
- Candidates that are merged-away tombstones are excluded.
- The matching entity is `protected` by the origin guard. The result is `link_only`, as for an exact-name match.
- Several short names in one episode. The candidate set is looked up once per episode, not once per entity.
- The same first name may refer to two different people with the same first name in one document where only one full name appears. The rule merges them. This is a documented accepted risk, not a defect.
- The within-episode rule (#958) already merged the entity. Document-scope resolution does not apply to it.
- Pending (not yet committed) episodes of the current revision count as live, because document mode writes sections one at a time and earlier sections' entities are already in the graph.
- A first name used before the full name appears in the document is not resolved (backward reference, out of scope).

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: For an extracted entity, document-scope short-name resolution applies only when the episode has a `doc_id`, the entity's type has `short_name_resolution: true`, and the within-episode rule did not already merge it.
- **FR-002**: Candidates are entities of the same group and same entity type that are `MENTIONS`-linked from the document's live episodes (same group, same `doc_id`, not superseded). This includes pending episodes of the current revision. Merged-away tombstones are excluded.
- **FR-003**: A candidate matches only when the extracted name is a strict whole-token prefix of the candidate's name, using the existing #958 matching rules exactly (trim, collapse whitespace, case-insensitive, whole tokens, fewer tokens).
- **FR-004**: With exactly one matching candidate, the entity resolves to it as an exact-name match would. The veto, embedding and LLM steps are skipped. The origin guard is respected (`protected` → `link_only`). The summary is merged as for an exact-name match. A new dedup outcome distinct from the existing name-match and alias-match outcomes represents it.
- **FR-005**: With two or more matching candidates, no merge occurs. `short_name_ambiguous` is incremented and the normal dedup steps continue.
- **FR-006**: With no matching candidates, the normal dedup steps run unchanged.
- **FR-007**: The document-scope check runs before the exact-name and alias steps.
- **FR-008**: The candidate lookup runs at most once per episode, and only when the ontology has at least one short-name type and the episode has a `doc_id`. An episode with no `doc_id` triggers no additional queries.
- **FR-009**: A document-scope merge records no alias. The document-scope lookup is recomputed from the document's live episodes each time and is not persisted.
- **FR-010**: Document-scope merges are counted in `dedup_paths.short_name_document`, reported wherever `short_name` is reported: chunk and document process results, result schemas and `contract/`, the MCP tool description and telemetry.
- **FR-011**: The feature string `short_name_resolution_document` is added to the advertised feature list and the reference table.
- **FR-012**: Resolution is scoped to a single document. Entities mentioned only by other documents, and by superseded episodes, are never candidates.
- **FR-013**: WAL replay and rebuild reproduce the same graph as the original ingest.
- **FR-014**: Behaviour is unchanged for types without the flag, ontologies with no short-name type, and episodes with no `doc_id`. Existing dedup and short-name tests pass unmodified.
- **FR-015**: Documentation is updated. The short-name section of the ontology docs covers the document scope, forward references only, and the same-first-name risk within a document. The IPC/MCP reference documents the counter and the feature string. ADR-0958 is amended, or a new ADR-0971 is added. A changelog fragment (category Added) is added. No storage migration is needed.

### Key Entities *(if applicable)*

- **Document**: a unit identified by `doc_id`. Its live episodes are the current, non-superseded revision's sections.
- **Episode (section)**: one ingested unit of a document. It mentions entities.
- **Short-name type**: an entity type configured with `short_name_resolution: true`, such as Person.
- **Candidate**: an entity of the same group and type mentioned by a live episode of the same document, whose name has the extracted short name as a strict whole-token prefix.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: On the three-section scenario (full name once, first name in two later sections), the graph contains exactly one Person, all edges from sections 2–3 point to it, `short_name_document` equals 2, and `aliases` is empty.
- **SC-002**: When a document names two matching full names, no first-name entity is merged and the ambiguity counter increases by one per ambiguous entity.
- **SC-003**: First-name entities in one document never merge with entities that appear only in a different document or in superseded revisions.
- **SC-004**: A re-ingest that changes only a first-name section yields the same single merged entity as a fresh ingest.
- **SC-005**: Graphs produced by live ingest, WAL replay and rebuild are identical for the scenarios above.
- **SC-006**: All existing dedup and short-name tests pass unmodified, and ingest of episodes without a `doc_id` issues no additional queries.
- **SC-007**: The new counter and feature string appear in every place the existing `short_name` counter and short-name feature string are reported.

## Assumptions

- #972 (no alias write for short-name merges) has merged, so no alias-removal work is part of this issue.
- The document's live episodes are the authoritative evidence for resolution. A group-wide name is weaker evidence, which is why the document check runs first.
- Accepting a wrong merge when two different people share a first name in one document and only one full name appears is an acceptable, documented risk, mitigated by the ambiguity rule when both full names appear.
- Verification uses canned model output and a strict ontology with `short_name_resolution: true` on Person. The live check on the reporter's notes happens on the release candidate, not in this PR.
- Existing graphs are not repaired. Re-ingesting fixes them.

## Out of Scope *(optional)*

- **Backward references**: a first name used before the full name appears in the document. This would need merging entities at the document commit.
- Resolution across documents.
- Episodes without a `doc_id`.
- Repairing existing graphs (re-ingest fixes them).
- Recording aliases for short-name merges.

## Source References *(optional)*

- Community report #971 and its triage comment. Prior work: #958 (short-name resolution), #972 (alias write removal).
- `crates/core/src/episode.rs`: `apply_short_name_resolution`, the `PhaseBResult` handling (`NameMatch`, `AliasMatch`) and `DedupPathCounts`
- `crates/core/src/short_name.rs`
- `crates/core/src/db.rs`: `live_episode_uuids_for_doc`, the `MENTIONS` queries
- `docs/adr/0958-short-name-resolution.md`, `docs/adr/0785-document-mode-revisions-and-commit-boundary.md`, `docs/adr/0959-entity-aliases.md`
