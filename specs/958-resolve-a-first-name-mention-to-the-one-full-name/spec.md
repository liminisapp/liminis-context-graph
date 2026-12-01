# Feature Specification: Resolve a first-name mention to the one full-name entity of the same type in the same episode

**Feature Branch**: `fabrik/issue-958`
**Created**: 2026-11-30
**Status**: Specified
**Input**: User description: "Implements part A of community report #952. Part B, entity aliases, is a separate issue.

## Problem

Within a single episode, a person named in full once and by first name afterwards becomes two Person entities (\"Dana W.\" and \"Dana\"). After ~100 episodes of a real rebuild, 18 of 100 Person entities were first-name duplicates of a full-name Person.

Phase B resolution in `crates/core/src/episode.rs` (see `DedupPathCounts`) works in this order:
1. an exact case-insensitive name match;
2. embedding candidates with the identifier veto (ADR-0650);
3. the LLM check (ADR-0652).

Nothing ties a bare first name to a longer name of the same type, and \"Dana\" and \"Dana W.\" embed too far apart to become candidates.

## Change

### 1. Ontology field

Add `short_name_resolution: bool` to entity types in `crates/core/src/ontology.rs` (default `false`, not inherited through `parent`). It goes into the ontology hash only when set, following the existing append-only-when-present rule, so existing ontologies keep their hash. `knowledge_get_ontology` returns it.

### 2. Rule applied within one episode

Before the usual resolution steps, look at each extracted entity whose type has `short_name_resolution: true`. If its name is a **whole-token prefix** of exactly one other entity name of the same type extracted from the **same episode**, resolve it to that entity.

Matching rules:
- compare case-insensitively, after trimming and collapsing whitespace;
- whole tokens only, so \"Dana\" matches \"Dana W.\" and \"Dana Whitfield\", \"Da\" matches neither, and \"Dana W.\" matches \"Dana W. Smith\";
- the shorter name must have fewer tokens than the longer one.

Outcomes:
- **Two or more candidates:** nothing merges. Count the case as ambiguous.
- **A merge:** facts the model attached to the short name go to the full-name entity. The full-name entity then resolves against the graph by the normal steps.

### 3. Reporting

Add `short_name` and `short_name_ambiguous` to `DedupPathCounts`, and to everywhere it is reported (process result, schemas, telemetry). Add a feature string (e.g. `short_name_resolution`).

## Acceptance criteria

1. With `short_name_resolution: true` on Person, a canned-output fixture that names \"Dana Whitfield\" once and \"Dana\" afterwards in one episode yields a single Person entity, and every edge points at it.
2. \"Dana Whitfield\" and \"Dana Brandt\" in the same episode, plus a bare \"Dana\": no merge, and `short_name_ambiguous` is 1.
3. Without the flag, or on a type without it, behaviour is unchanged (existing dedup tests pass unmodified).
4. The ontology hash is unchanged for ontologies that don't set the field (regression test).
5. Docs (`docs/ontology.md`, `docs/ipc-mcp-reference.md`) and a changelog fragment. It ships as a patch, with no storage migration.

## Out of scope

- Initials, surname-only mentions, and nicknames.
- Mentions in other episodes. That's part B, which adds entity aliases.
- Repairing existing graphs."

## Background

Community report #952 found that when an episode names a person in full once and by first name afterwards, ingestion produces two separate Person entities (e.g. "Dana W." and "Dana"). In a real rebuild, after about 100 episodes, 18 of 100 Person entities were first-name duplicates of a full-name Person. This fragments the graph: facts about one person are split across entities, and counts and searches are skewed.

Entity resolution today tries, in order: an exact case-insensitive name match; embedding-similarity candidates with the identifier veto (ADR-0650); then the LLM check (ADR-0652). Nothing links a bare first name to a longer name of the same type, and the two names embed too far apart to become candidates, so none of the existing steps catches it.

This issue is part A of #952: a deterministic, opt-in, within-episode rule. Part B (entity aliases, to resolve mentions across episodes) is a separate issue.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - First-name mention merges into the full-name entity (Priority: P1)

An ontology author turns on short-name resolution for the Person type. When an episode names "Dana Whitfield" in full and later refers to "Dana", ingestion produces one Person entity, and every fact the model attached to "Dana" belongs to "Dana Whitfield".

**Why this priority**: This is the reported defect and the core value of the change.

**Independent Test**: Ingest a canned-output episode that extracts "Dana Whitfield" and "Dana" as Person entities, with edges attached to each. Use an ontology with the flag set on Person. Assert there is one Person entity and that every edge points at it.

**Acceptance Scenarios**:

1. **Given** Person has `short_name_resolution: true` and an episode extracts "Dana Whitfield" and "Dana", **When** the episode is processed, **Then** one Person entity results and all edges that referenced either name point at it.
2. **Given** the same setup and an episode extracting "Dana W." and "Dana", **When** processed, **Then** they merge (whole-token prefix, trailing punctuation belongs to the token).
3. **Given** the merged full-name entity, **When** resolution continues, **Then** it resolves against the existing graph by the normal steps (exact match, embedding candidates with identifier veto, LLM check), exactly as if the model had only ever extracted the full name.

---

### User Story 2 - Ambiguous short names are left alone (Priority: P1)

When a bare name could belong to more than one full-name entity in the same episode, the system makes no guess, and the operator can see how often this happens.

**Why this priority**: A wrong merge corrupts the graph and is hard to undo. A missed merge is just the status quo.

**Independent Test**: Ingest an episode extracting "Dana Whitfield", "Dana Brandt" and "Dana". Assert that no merge happens, all three entities remain, and `short_name_ambiguous` is 1.

**Acceptance Scenarios**:

1. **Given** the flag is set on Person and an episode extracts "Dana Whitfield", "Dana Brandt" and "Dana", **When** processed, **Then** nothing is merged and `short_name_ambiguous` is 1.
2. **Given** an episode extracting "Dana", "Dana W." and "Dana W. Smith", **When** processed, **Then** "Dana" has two candidates and is counted as ambiguous, while "Dana W." has exactly one candidate and resolves to "Dana W. Smith".

---

### User Story 3 - Existing ontologies and behaviour are unaffected (Priority: P1)

Existing users upgrade with no change in behaviour, no hash change, and no migration unless they opt in.

**Why this priority**: It ships as a patch release. A changed ontology hash or changed dedup behaviour would be a breaking change.

**Independent Test**: Run the existing dedup tests unmodified. Compute the ontology hash for ontologies that don't set the field and compare it with the pre-change value.

**Acceptance Scenarios**:

1. **Given** no entity type sets the flag, **When** any episode is processed, **Then** behaviour is identical to before and both new counters are 0.
2. **Given** the flag is set on Person but not on Organization, **When** an episode has "Acme" and "Acme Corp" as Organization entities, **Then** they are not merged by this rule.
3. **Given** an ontology that never mentions the field, **When** its hash is computed, **Then** it equals the hash from before this change.

---

### User Story 4 - Operators can observe and discover the rule (Priority: P2)

Operators can see how often short-name merges and ambiguities occur, and clients can read the flag from the ontology.

**Why this priority**: Without the counters and the flag in the ontology response, the feature can't be verified or tuned in a live deployment. They do not change the merge outcome.

**Independent Test**: Process an episode that triggers one merge and one ambiguity. Check that the counts appear in the process result and telemetry, and that `knowledge_get_ontology` returns the flag.

**Acceptance Scenarios**:

1. **Given** an episode with one merge and one ambiguous case, **When** the result is reported, **Then** `short_name` is 1 and `short_name_ambiguous` is 1 wherever the dedup path counts are reported.
2. **Given** an ontology with the flag set on Person, **When** `knowledge_get_ontology` is called, **Then** the Person type shows `short_name_resolution: true`.
3. **Given** the rule is active, **When** feature strings are reported, **Then** `short_name_resolution` appears.

---

### Edge Cases

- **Case and whitespace**: "  dana   whitfield " and "Dana" compare equal after trimming, collapsing whitespace and ignoring case.
- **Partial-token prefix**: "Da" is not a match for "Dana W." or "Dana Whitfield"; matching is whole-token only.
- **Equal token counts**: "Dana Whitfield" and "Dana Brandt" never match each other, because the shorter name must have strictly fewer tokens.
- **Identical names**: names that are equal after normalisation are not a short/long pair. The existing exact-match step handles them.
- **Different types**: a Person "Dana" and an Organization "Dana Industries" in the same episode never match, because the types differ.
- **Flag on the short name's type only**: the rule is driven by the type of the short name. Because candidates must be the same type, it applies to the pair only when that type has the flag.
- **Type inheritance**: the flag is not inherited through `parent`. A subtype of Person without the flag is unaffected, and a subtype with the flag set on its own is eligible.
- **Name in another episode**: if the full name only appears in a different episode, nothing merges (part B).
- **Facts on the short name**: attributes, summaries and edges the model attached to the short-name mention go to the full-name entity and are not lost.
- **Chain of prefixes**: with "Dana", "Dana W." and "Dana W. Smith", each name is evaluated against all other same-type names in the episode, as described in User Story 2.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: Entity types in an ontology MUST support an optional boolean `short_name_resolution`, default `false`.
- **FR-002**: `short_name_resolution` MUST NOT be inherited through `parent`. Each type's value is its own.
- **FR-003**: The ontology hash MUST include the field only when it is set to `true`. An ontology that does not set it MUST hash to the same value as before this change.
- **FR-004**: `knowledge_get_ontology` MUST return the `short_name_resolution` value for entity types.
- **FR-005**: Before the existing resolution steps, the system MUST consider each entity extracted from an episode whose type has `short_name_resolution: true`, and compare its name against the other same-type entities extracted from that same episode.
- **FR-006**: Names MUST be compared case-insensitively, after trimming and collapsing runs of whitespace.
- **FR-007**: A name is a match candidate for a longer name only if its tokens are a whole-token prefix of the longer name's tokens and it has strictly fewer tokens.
- **FR-008**: If exactly one other same-type entity name in the episode has the short name as a whole-token prefix, the short-name entity MUST be resolved to that entity.
- **FR-009**: If two or more such entities exist, the system MUST NOT merge any of them and MUST count the case as ambiguous.
- **FR-010**: On a merge, facts the model attached to the short name (including edges) MUST be attached to the full-name entity.
- **FR-011**: After a merge, the full-name entity MUST go through the normal resolution against the existing graph (exact match, embedding candidates with identifier veto, LLM check), unchanged.
- **FR-012**: The rule MUST NOT consider entities of a different type, entities from other episodes, or entities already in the graph.
- **FR-013**: When no entity type sets the flag, processing behaviour MUST be identical to before this change.
- **FR-014**: `short_name` (merges performed) and `short_name_ambiguous` (cases skipped for ambiguity) MUST be added to the dedup path counts, and MUST appear everywhere those counts are reported: the process result, the published schemas, and telemetry.
- **FR-015**: A feature string (e.g. `short_name_resolution`) MUST be added to the reported feature list.
- **FR-016**: `docs/ontology.md` and `docs/ipc-mcp-reference.md` MUST document the field, the matching rules, the ambiguity behaviour and the new counters.
- **FR-017**: A changelog fragment MUST be added under `changelog.d/`. The change is a patch release and requires no storage migration.

### Key Entities *(if applicable)*

- **Entity type (ontology)**: gains the optional `short_name_resolution` flag, scoped to the type itself.
- **Dedup path counts**: per-episode tally of how entities were resolved. It gains `short_name` and `short_name_ambiguous`.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: With the flag on Person, an episode naming "Dana Whitfield" and later "Dana" produces exactly one Person entity, and every edge points to it.
- **SC-002**: An episode with "Dana Whitfield", "Dana Brandt" and a bare "Dana" produces no merge, and `short_name_ambiguous` is 1.
- **SC-003**: With the flag unset or on a different type, the existing dedup tests pass unmodified.
- **SC-004**: A regression test shows the ontology hash is unchanged for ontologies that don't set the field.
- **SC-005**: The new counters are present in the process result, schemas and telemetry, and `knowledge_get_ontology` returns the flag.
- **SC-006**: The documentation and changelog fragment are present, and no storage migration is needed.

## Assumptions

- The rule runs on the entities extracted from a single episode, before any graph lookup.
- Tokens are whitespace-separated after normalisation. Punctuation stays attached to its token, so "A." is a different token from "A". This is why "Dana W." matches "Dana W. Smith" but is not a plain prefix of "Dana Walsh".
- Normalisation is case-insensitive and trims and collapses whitespace only. It does not remove diacritics or punctuation.
- If an episode extracts several entities with the same normalised full name, they are the same entity for this rule. This case is reached through the existing exact-match handling, and the rule does not treat them as separate candidates that cause ambiguity.
- "Resolve to that entity" means the short-name entity is merged into the full-name one, so a single entity remains.
- The ambiguous counter counts each short-name entity that was skipped because of multiple candidates once per episode.
- Setting the flag on a type that is a subtype or supertype of another type does not widen matching across types. Only same-type pairs are considered.
- The flag is opt-in per type and defaults to off, so existing deployments see no change.

## Out of Scope *(optional)*

- Initials, surname-only mentions, and nicknames.
- Mentions in other episodes (part B, entity aliases, tracked separately).
- Repairing duplicates already present in existing graphs.
- Any storage migration.

## Source References *(optional)*

- Community report #952 (parent report; part B is a separate issue)
- ADR-0650 (identifier veto) and ADR-0652 (LLM check), the existing resolution steps this rule runs ahead of
