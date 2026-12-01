# Feature Specification: Short-name merges stop recording entity aliases

**Feature Branch**: `fabrik/issue-972`
**Created**: 2026-12-01
**Status**: Specified
**Input**: User description: "Follow-up to #959 (part B of community report #952), decided before the final 0.22.0 (see #971).

## Problem

In `v0.22.0-rc.1`, a short-name merge (#958) records the merged short form as an alias of the surviving entity (`crates/core/src/episode.rs`, the block after Phase B pass 2 that reads `short_name_aliases`, \"Record each merged short form as an alias…\").

Aliases are matched group-wide, by exact match, and they persist. So one within-episode merge of \"Dana\" into \"Dana Whitfield\" makes every later bare \"Dana\", in **any** document, resolve to Dana Whitfield. A first name is a weak identifier:
- the `alias_ambiguous` guard only fires when two entities carry the same alias, and a second Dana almost never gets one;
- the alias outlives the evidence. It stays after the episode that justified it is edited or removed.

That is cross-document resolution, which #971's reporter called riskier and didn't ask for. #971 (document-scoped short-name resolution) would make short-name merges common, and with them these aliases. Once 0.22.0 is final, they would be in users' graphs and WALs.

## Change

Short-name merges stop recording aliases. Aliases come only from deliberate sources:
- `knowledge_merge_entities` and `same_as` corrections, which record the merged-away name;
- `knowledge_assert_entity` `aliases`, supplied by the host.

1. Remove the alias recording for short-name merges. `apply_short_name_resolution` no longer needs to return the `(target, short)` pairs for aliases. Simplify it, and remove the `short_name_aliases` plumbing, if nothing else uses them. The merge itself (re-pointing edges, folding the summary, `dedup_paths.short_name` / `short_name_ambiguous`) is unchanged.
2. Alias storage, the migration, alias matching (`dedup_paths.alias` / `alias_ambiguous`), the merged-away-name-resolves-to-survivor rule and the `entity_aliases` feature string are unchanged.

## Acceptance criteria

1. In `crates/core/tests/it/entity_aliases.rs`, replace `short_name_merge_records_alias_and_later_episode_resolves` with a test that:
   - runs a within-episode short-name merge (\"Dana Whitfield\" then \"Dana\"), giving one entity with `dedup_paths.short_name` 1 and `aliases == []`;
   - then ingests a later episode naming only \"Dana\", which does **not** resolve through an alias (`dedup_paths.alias` 0).
2. The other `entity_aliases` tests (host assert, merge, ambiguity, scope, replay and dump) and the short-name tests pass unchanged, apart from assertions on aliases recorded by short-name merges.
3. Docs say aliases are recorded by merges, corrections and host asserts, and **not** by short-name merges, with the reason (group-wide and persistent; first names are weak identifiers):
   - `docs/adr/0959-entity-aliases.md`: amend the Decision item \"Short-name merge\" and the Consequences;
   - `docs/ipc-mcp-reference.md`: the recording table (the short-name row) and the `entity_aliases` feature row;
   - `docs/ontology.md`: the short-name section;
   - `docs/integrator-guide.md`: if it mentions it.
4. Edit `changelog.d/959-entity-aliases.md` so that \"Three things record them\" no longer lists the short-name merge. 0.22.0 isn't final, so this is a correction to an unreleased fragment, not a new entry.

## Out of scope

- Document-scoped short-name resolution (#971, separate).
- Any change to alias matching or storage.
- Short names in episodes without a `doc_id` (e.g. conversation turns). If needed, a scope for related episodes is a separate design."

## Background

In `v0.22.0-rc.1`, a within-episode short-name merge (#958) — for example "Dana" folded into "Dana Whitfield" — also records the short form as an alias of the surviving entity (#959). Aliases are matched group-wide by exact match and persist indefinitely. The consequence is that one merge makes every later bare "Dana", in any document, resolve to Dana Whitfield.

A first name is a weak identifier:
- The ambiguity guard only fires when two entities carry the same alias, and a second "Dana" almost never gets one, so the guard does not protect here.
- The alias outlives its evidence: it remains after the episode that justified it is edited or removed.

This amounts to cross-document resolution, which the reporter of #971 called riskier and did not ask for. #971 (document-scoped short-name resolution) would make short-name merges common, and with them these aliases. Once 0.22.0 is final, those aliases would be in users' graphs and write-ahead logs. The fix is therefore decided now, before the final release, while the fragment is still unreleased.

Aliases should come only from deliberate sources: entity merges and `same_as` corrections (which record the merged-away name) and host-supplied `aliases` on entity assertion.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - A short-name merge does not create a lasting alias (Priority: P1)

An integrator ingests an episode in which "Dana Whitfield" and "Dana" appear. The two are merged into one entity within that episode, as today. The short form "Dana" is not stored as an alias of the surviving entity.

**Why this priority**: This is the behavioral fix. It stops the weak, group-wide, persistent resolution from entering users' graphs and WALs.

**Independent Test**: Ingest one episode with "Dana Whitfield" then "Dana". Verify one entity remains, the short-name dedup path counter is 1, and the entity's alias list is empty.

**Acceptance Scenarios**:

1. **Given** an episode naming "Dana Whitfield" and then "Dana", **When** it is ingested, **Then** one entity results, `dedup_paths.short_name` is 1, and its `aliases` is empty.
2. **Given** that merge has happened, **When** a later episode names only "Dana", **Then** it does not resolve through an alias (`dedup_paths.alias` is 0).

---

### User Story 2 - Deliberate alias sources keep working (Priority: P1)

Aliases continue to be recorded by `knowledge_merge_entities`, `same_as` corrections and host-supplied `aliases` on `knowledge_assert_entity`. Alias matching, ambiguity handling, scope, replay and dump behave as before.

**Why this priority**: The change must not regress the intended alias feature.

**Independent Test**: The existing entity-alias tests for host assert, merge, ambiguity, scope, replay and dump, and the existing short-name tests, pass unchanged.

**Acceptance Scenarios**:

1. **Given** an entity merged via `knowledge_merge_entities` or a `same_as` correction, **When** a later episode names the merged-away name, **Then** it resolves to the survivor as before.
2. **Given** a host asserts an entity with `aliases`, **When** a later episode names an alias, **Then** it resolves as before, and a name carried by two entities is still flagged ambiguous.

---

### User Story 3 - Documentation and changelog describe the actual behavior (Priority: P2)

Readers of the ADR, reference, ontology guide, integrator guide and the unreleased changelog fragment are told that aliases are recorded by merges, corrections and host asserts, and not by short-name merges, together with the reason.

**Why this priority**: The behavior is user-visible and contract-adjacent, and the docs currently describe the opposite.

**Independent Test**: Read each named document and confirm none lists the short-name merge as an alias source, and that the reason (group-wide and persistent; first names are weak identifiers) is given where the rule is stated.

**Acceptance Scenarios**:

1. **Given** the updated docs, **When** a reader looks up what records aliases, **Then** three deliberate sources are named and short-name merges are explicitly excluded, with the reason.
2. **Given** the changelog fragment for #959, **When** it is read, **Then** "Three things record them" no longer lists the short-name merge, and no new changelog entry exists for this change.

---

### Edge Cases

- A later episode naming only the short form after a short-name merge: handled by the short-name path within that episode's own context, not through an alias; it must not report `dedup_paths.alias`.
- A short form that was separately recorded as an alias by a deliberate source (host assert, merge, correction) still resolves through the alias path; only short-name merges stop contributing.
- Short-name merge behavior itself (re-pointing edges, folding the summary, `short_name` and `short_name_ambiguous` counters) is unchanged.
- Episodes without a `doc_id` (e.g. conversation turns) are unaffected by this change.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: A short-name merge MUST NOT record the merged short form as an alias of the surviving entity.
- **FR-002**: The short-name merge itself — re-pointing edges, folding the summary, and the `dedup_paths.short_name` and `short_name_ambiguous` counters — MUST behave exactly as before.
- **FR-003**: After a short-name merge, a later episode naming only the short form MUST NOT resolve through an alias (`dedup_paths.alias` is 0).
- **FR-004**: Aliases MUST continue to be recorded by `knowledge_merge_entities`, by `same_as` corrections (the merged-away name), and by host-supplied `aliases` on `knowledge_assert_entity`.
- **FR-005**: Alias storage, the storage migration, alias matching (`dedup_paths.alias` and `alias_ambiguous`), the merged-away-name-resolves-to-survivor rule, and the `entity_aliases` feature string MUST be unchanged.
- **FR-006**: Alias-recording plumbing that exists only to carry short-name merges to alias recording MUST be removed where nothing else uses it.
- **FR-007**: The test `short_name_merge_records_alias_and_later_episode_resolves` MUST be replaced by a test that runs a within-episode "Dana Whitfield" then "Dana" merge, asserts one entity with `dedup_paths.short_name` 1 and `aliases == []`, then ingests a later episode naming only "Dana" and asserts `dedup_paths.alias` is 0.
- **FR-008**: The other `entity_aliases` tests (host assert, merge, ambiguity, scope, replay, dump) and the short-name tests MUST pass unchanged, except for assertions about aliases recorded by short-name merges.
- **FR-009**: The ADR for entity aliases MUST be amended in its Decision item "Short-name merge" and its Consequences to state that short-name merges do not record aliases, and why.
- **FR-010**: The IPC/MCP reference MUST be updated in the alias recording table (the short-name row) and the `entity_aliases` feature row.
- **FR-011**: The ontology documentation's short-name section MUST state that short-name merges do not record aliases, with the reason.
- **FR-012**: The integrator guide MUST be updated if it mentions short-name merges recording aliases.
- **FR-013**: The changelog fragment for #959 MUST be edited so "Three things record them" no longer lists the short-name merge; no new changelog fragment is added for this change.
- **FR-014**: Each updated doc MUST give the reason: aliases are group-wide and persistent, and first names are weak identifiers.

### Key Entities

- **Alias**: An alternative name stored on an entity and matched group-wide by exact match; persists independent of the episode that introduced it.
- **Short-name merge**: A within-episode fold of a short form (e.g. "Dana") into a fuller name (e.g. "Dana Whitfield"); unchanged except that it no longer yields an alias.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: After a within-episode short-name merge, the surviving entity's alias list is empty in 100% of cases.
- **SC-002**: A later episode naming only the short form reports zero alias-path resolutions (`dedup_paths.alias` is 0).
- **SC-003**: All other existing entity-alias and short-name tests pass without modification beyond assertions about short-name-recorded aliases.
- **SC-004**: No document in scope (ADR, IPC/MCP reference, ontology guide, integrator guide, #959 changelog fragment) lists short-name merges as an alias source.
- **SC-005**: The repository's standard CI gate passes with no new warnings.

## Assumptions

- Existing graphs and WALs produced by `v0.22.0-rc.1` that already contain short-name-recorded aliases are not migrated or cleaned; the release candidate is pre-final and this issue does not address data produced by it. Replaying such a WAL continues to apply whatever alias records it contains (alias storage and replay are unchanged).
- The `entity_aliases` feature string stays the same because 0.22.0 is not yet final and the capability set the string advertises is unchanged.
- The changelog edit is a correction to an unreleased fragment, not a new entry.
- Removal of the plumbing is conditional on nothing else using it; if something else does, it is retained.

## Out of Scope *(optional)*

- Document-scoped short-name resolution (#971, separate).
- Any change to alias matching or storage.
- Short names in episodes without a `doc_id` (e.g. conversation turns); a scope for related episodes would be a separate design.
- Cleaning up aliases already recorded by `v0.22.0-rc.1` short-name merges.

## Source References *(optional)*

- #959 (entity aliases), #958 (short-name merges), #952 (community report), #971 (document-scoped short-name resolution)
- `docs/adr/0959-entity-aliases.md`
