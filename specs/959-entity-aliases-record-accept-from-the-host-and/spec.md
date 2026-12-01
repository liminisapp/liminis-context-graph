# Feature Specification: Entity aliases: record, accept from the host, and use them in exact-match resolution

**Feature Branch**: `fabrik/issue-959`
**Created**: 2026-12-01
**Status**: Specified
**Input**: User description: "Implements part B of community report #952. Builds on part A (blocked by it).

## Problem

Part A merges a first-name mention into the full-name entity only within one episode. A later document that only says \"Dana\" still creates a new entity.

Entities have no alias storage. A merged-away entity stays as a `Merged` tombstone, but later extraction doesn't use it to redirect to the survivor. Hosts also keep per-person aliases (a person page's `aliases:` frontmatter) and have no way to hand them to lcg.

## Change

1. **Storage.** Add an `aliases` list property to entities. This is a schema change with a migration, so it must:
   - follow the migration framework and docs;
   - stay compatible with WAL replay of older WALs;
   - leave `knowledge_rebuild_from_wal` producing the same aliases.
2. **Recording aliases:**
   - a part-A short-name merge records the short form as an alias of the surviving entity;
   - `knowledge_merge_entities` records the merged-away entity's name as an alias of the survivor;
   - `knowledge_assert_entity` accepts an optional `aliases` array from the host.
3. **Resolution.** The exact-match step also matches aliases, case-insensitively, within the group and the same entity type (or kind):
   - **exactly one entity holds the alias:** resolve to it;
   - **several do:** no merge, counted as `alias_ambiguous`.
4. **Reads.** Entity reads return `aliases`, and the result schemas declare the field.
5. **Reporting.** Add `alias` and `alias_ambiguous` to `DedupPathCounts` and everywhere it's reported. Add a feature string (e.g. `entity_aliases`).

## Acceptance criteria

1. **Alias from a short-name merge:**
   - Episode 1 names \"Dana Whitfield\" and then \"Dana\". Episode 2 says only \"Dana\". The graph ends with one Person entity, with alias \"Dana\".
   - A second \"Dana Brandt\" holding the same alias makes episode 2 ambiguous, and nothing merges.
2. **Host-asserted aliases** resolve later extractions to that entity.
3. **Merged-away names:** after `knowledge_merge_entities`, a later extraction of the merged-away name resolves to the survivor.
4. **Migration:**
   - an existing database opens and migrates;
   - WAL replay and rebuild reproduce the aliases;
   - the upgrade path from 0.21.x is covered by a test.
5. **Docs and release notes:** docs, the result schemas and a changelog fragment, noting that this ships as a **minor** release because of the storage migration.

## Out of scope

Fuzzy or nickname matching, and repairing existing graphs. The host can merge existing duplicates with `knowledge_merge_entities`."

## Background

Community report #952 found that a person named in full once and by first name afterwards becomes two Person entities; in a real rebuild, 18 of 100 Person entities were first-name duplicates of a full-name Person. Part A (#958, closed) fixes this within a single episode via the `short_name_resolution` ontology flag. It does not help across episodes: a later document that says only "Dana" still creates a new entity, because entities have no alias storage.

Two related gaps compound this. First, when entities are merged, the merged-away entity remains as a `Merged` tombstone, but later extraction never uses it to redirect the old name to the survivor, so the duplicate re-appears the next time that name is extracted. Second, hosts typically already hold per-person aliases (for example a person page's `aliases:` frontmatter) and have no way to give them to lcg.

This issue adds durable aliases to entities, three ways to record them, and use of them in the exact-match step of entity resolution. Because it adds a stored property, it requires a storage migration and ships as a minor release.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - A first-name mention in a later episode resolves to the known person (Priority: P1)

An operator ingests documents where a person is introduced in full in one document and referred to by first name in later ones. They expect one Person entity rather than one per document.

**Why this priority**: This is the core of report #952 that part A leaves unsolved, and it covers the case that produced most of the duplicates.

**Independent Test**: With `short_name_resolution` on Person, ingest an episode naming "Dana Whitfield" and then "Dana", then a second episode that says only "Dana". The graph ends with one Person entity carrying alias "Dana".

**Acceptance Scenarios**:

1. **Given** episode 1 names "Dana Whitfield" then "Dana" and the short-name merge recorded alias "Dana" on the survivor, **When** episode 2 mentions only "Dana", **Then** it resolves to the existing entity and the graph holds one Person.
2. **Given** a second Person "Dana Brandt" also holds alias "Dana" in the same group, **When** episode 2 mentions only "Dana", **Then** no merge happens and `alias_ambiguous` is incremented.
3. **Given** a "Dana" alias exists on a Person, **When** an episode mentions "DANA" or " dana  ", **Then** it still resolves (case-insensitive, whitespace-normalised).

---

### User Story 2 - The host supplies known aliases (Priority: P1)

A host application (for example a note app with person pages) knows each person's aliases and wants lcg to resolve extractions of those names to the right entity from the start.

**Why this priority**: It lets existing curated knowledge prevent duplicates before they are created, and needs no extraction heuristics.

**Independent Test**: Call `knowledge_assert_entity` for a Person with `aliases: ["Dana", "D. Whitfield"]`, then ingest an episode extracting "Dana". It resolves to the asserted entity.

**Acceptance Scenarios**:

1. **Given** an entity asserted with `aliases: ["Dana"]`, **When** a later extraction names "Dana" for the same type and group, **Then** it resolves to that entity.
2. **Given** `knowledge_assert_entity` is called without `aliases`, **When** it completes, **Then** behaviour is identical to today and the entity's `aliases` is empty.
3. **Given** an entity already exists with some aliases, **When** it is asserted again with a different `aliases` array, **Then** the new aliases are added to the existing set rather than silently dropping the earlier ones.

---

### User Story 3 - A merged-away name keeps resolving to the survivor (Priority: P1)

An operator or host merges two duplicate entities with `knowledge_merge_entities`. They expect the old name not to re-create the duplicate on the next ingest.

**Why this priority**: Without it, every merge is undone by the next extraction of the old name, and the documented clean-up path for existing duplicates would not stick.

**Independent Test**: Merge entity "Dana" into "Dana Whitfield", then ingest an episode extracting "Dana". It resolves to "Dana Whitfield" and no new entity appears.

**Acceptance Scenarios**:

1. **Given** entity B is merged into entity A, **When** B's name is later extracted, **Then** it resolves to A.
2. **Given** B had aliases of its own, **When** B is merged into A, **Then** A holds B's name and B's aliases.
3. **Given** A is later merged into C, **When** a name that was once B's is extracted, **Then** it resolves to C.

---

### User Story 4 - Existing databases and WALs upgrade safely (Priority: P1)

An operator running 0.21.x upgrades. Their database must open and migrate, older WALs must still replay, and a rebuild from the WAL must produce the same aliases as the live graph.

**Why this priority**: A storage change that breaks existing data or makes rebuild diverge from live state is unacceptable, and it is why this ships as a minor release.

**Independent Test**: Open a database created by 0.21.x; it migrates and entity reads return `aliases: []`. Replay a WAL written before this change; it applies cleanly. Rebuild a graph that has aliases from its WAL and compare aliases with the original.

**Acceptance Scenarios**:

1. **Given** a database created by 0.21.x, **When** the new version opens it, **Then** it migrates through the project's migration framework and all existing entities read with an empty `aliases`.
2. **Given** a WAL written before aliases existed, **When** it is replayed, **Then** replay succeeds and produces entities with empty aliases.
3. **Given** a graph with aliases recorded from all three sources, **When** `knowledge_rebuild_from_wal` runs, **Then** the rebuilt entities have the same aliases as before.

---

### User Story 5 - Aliases are visible in reads, reports and docs (Priority: P2)

Integrators and operators need to see aliases on entities and see how often alias resolution fired or was ambiguous.

**Why this priority**: Needed for the feature to be usable and observable, but it follows from stories 1 to 4.

**Independent Test**: Read an entity with aliases through the entity read methods and check `aliases` appears and is declared in the result schemas. Ingest an episode that triggers alias resolution and check `alias` and `alias_ambiguous` appear wherever `DedupPathCounts` is reported, and `entity_aliases` appears in the feature list.

**Acceptance Scenarios**:

1. **Given** an entity with aliases, **When** any entity read returns it, **Then** the result includes `aliases` and the published result schemas declare the field.
2. **Given** an episode resolves one name through an alias and another is ambiguous, **When** the process result is reported, **Then** `alias` is 1 and `alias_ambiguous` is 1, and the same counts appear in the schemas and telemetry.
3. **Given** the capabilities report, **When** requested, **Then** the feature list includes an entity-aliases feature string.

---

### Edge Cases

- **Alias equals another entity's primary name:** a primary-name exact match takes precedence over alias matching, so existing resolution behaviour for names that already match is unchanged.
- **Alias equals the entity's own name (case-insensitive):** not stored as an alias.
- **Duplicate aliases:** an entity never lists the same alias twice (case-insensitive, whitespace-normalised); the first-seen spelling is kept.
- **Different group or different entity type:** an alias in another group, or on an entity of another type, never matches.
- **Entity kinds:** where resolution matches on kind rather than type, alias matching follows the same rule as the exact-name step.
- **Merged tombstones:** tombstones are never alias-resolution targets, and a name merged away resolves to the live survivor.
- **Empty or whitespace-only aliases:** rejected or ignored, never stored.
- **Short-name merge when aliases are unsupported on the type:** the short-name rule is unchanged; aliases are recorded for any type that uses it.
- **Replay order:** replaying alias-bearing WAL records in order yields the same alias set as the live graph, including when merges and assertions interleave.
- **Older reader/WAL:** a WAL written before this change has no alias data and must replay as empty aliases.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: Entities MUST have a persisted `aliases` list property, empty by default.
- **FR-002**: Existing databases MUST be migrated to include `aliases` through the project's migration framework, following its documented process, with the upgrade path from 0.21.x covered by a test.
- **FR-003**: WALs written before this change MUST replay without error and produce entities with empty aliases.
- **FR-004**: `knowledge_rebuild_from_wal` MUST reproduce the same aliases that the live graph held.
- **FR-005**: When the short-name rule from part A merges a short mention into a full-name entity, the short form MUST be recorded as an alias of the surviving entity.
- **FR-006**: `knowledge_merge_entities` MUST record the merged-away entity's name, and any aliases it held, as aliases of the survivor.
- **FR-007**: `knowledge_assert_entity` MUST accept an optional `aliases` array and record those aliases on the entity. Omitting it MUST leave behaviour unchanged. Aliases supplied for an existing entity MUST be added to its existing set.
- **FR-008**: Aliases MUST be compared case-insensitively after trimming and collapsing whitespace, stored without duplicates, and never stored when equal to the entity's own name.
- **FR-009**: The exact-match step of entity resolution MUST also match incoming names against aliases, case-insensitively, scoped to the same group and the same entity type (or kind).
- **FR-010**: When exactly one entity holds a matching alias, the incoming entity MUST resolve to it.
- **FR-011**: When more than one entity holds a matching alias, nothing MUST merge and the case MUST be counted as `alias_ambiguous`.
- **FR-012**: A primary-name exact match MUST keep precedence over alias matching, so names that resolve today resolve identically.
- **FR-013**: `Merged` tombstone entities MUST NOT be alias-resolution targets.
- **FR-014**: All entity reads MUST return `aliases`, and the published result schemas, including the core contract mirrors, MUST declare the field. The input schema for `knowledge_assert_entity` MUST declare `aliases`, including in the MCP tool registry.
- **FR-015**: `DedupPathCounts` MUST gain `alias` and `alias_ambiguous`, reported everywhere it is reported (process result, schemas, telemetry).
- **FR-016**: The capabilities report MUST include a feature string for this capability (e.g. `entity_aliases`).
- **FR-017**: Behaviour for episodes that involve no aliases MUST be unchanged, and existing dedup tests MUST pass unmodified.
- **FR-018**: Documentation (including the integrator and IPC/MCP references and the migration docs) and the published result schemas MUST be updated, and a changelog fragment MUST be added that states the change ships as a **minor** release because of the storage migration.

### Key Entities *(if applicable)*

- **Entity**: gains an `aliases` list of alternative names, each unique within the entity, case-insensitively.
- **Alias**: an alternative name for an entity, recorded by a short-name merge, a merge of entities, or the host. Resolution treats it like a secondary exact name within the same group and type.
- **DedupPathCounts**: gains `alias` (resolved via a unique alias) and `alias_ambiguous` (several entities held the alias, so nothing merged).

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: In the acceptance fixture (episode 1 "Dana Whitfield" and "Dana"; episode 2 "Dana" only), the graph ends with exactly one Person entity and it holds alias "Dana".
- **SC-002**: With a second Person holding the same alias, the second episode creates no merge, and `alias_ambiguous` is 1.
- **SC-003**: After a host asserts a Person with aliases, 100% of later extractions of those aliases (same group and type) resolve to that entity instead of creating a new one.
- **SC-004**: After `knowledge_merge_entities`, a later extraction of the merged-away name creates no new entity and resolves to the survivor.
- **SC-005**: A database created by 0.21.x opens, migrates and reads with empty `aliases`, with no data loss, in an automated test.
- **SC-006**: Rebuilding from the WAL yields the same aliases for every entity as the live graph; replaying a pre-change WAL succeeds.
- **SC-007**: Existing dedup tests pass unmodified, and ingest results for aliasless graphs are identical to before apart from the new zero-valued counters.
- **SC-008**: `aliases` is declared in the entity result schemas and `alias`/`alias_ambiguous` in every place `DedupPathCounts` is published, verified by the existing contract completeness tests.

## Assumptions

- Part A (#958) is merged, so the short-name merge and the `short_name_resolution` ontology flag exist.
- Alias matching applies to every entity type, not only types with `short_name_resolution`. The flag controls only whether the short-name merge happens, so host-asserted and merged-away aliases work on any type.
- A primary-name exact match wins over an alias match; alias matching is considered only when no primary-name match is found.
- Aliases are scoped by group and by entity type (or kind), exactly like the exact-name step. They are not matched across groups.
- Re-asserting an entity with `aliases` adds to the existing alias set; there is no way in this issue to remove an alias.
- When an entity is merged away, its aliases carry over to the survivor and the chain stays resolvable if the survivor is later merged.
- Alias resolution happens before the embedding and LLM steps and therefore skips them; the identifier-mismatch veto is not applied to alias matches because the host or an earlier merge asserted the identity.
- The change ships as a minor version bump (0.22.0) since it adds a storage migration; the exact version is set at release.

## Out of Scope *(optional)*

- Fuzzy, nickname, initial or surname-only matching.
- Repairing existing graphs. Hosts can merge existing duplicates with `knowledge_merge_entities`, which now also records aliases.
- A way to remove or edit aliases individually.
- Changes to how the short-name rule itself chooses candidates (part A).

## Source References *(optional)*

- Community report #952 (the parent report), part A #958.
- ADR-0650 (identifier-mismatch veto), ADR-0652 (LLM-verified extraction dedup), ADR-0666 (exact graph match), and the project's migration framework docs.
