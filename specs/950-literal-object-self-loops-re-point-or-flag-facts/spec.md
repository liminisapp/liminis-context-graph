# Feature Specification: Literal-object self-loops — re-point or flag facts that name another entity, add `literal_object` / `literal_target` relation fields

**Feature Branch**: `fabrik/issue-950`
**Created**: 2026-11-30
**Status**: Specified
**Input**: User description: "Implements community report #949. The decisions below were agreed on that issue (comments 7299381540 and the reporter's reply).

## Problem

ADR-0823 (#823) lets ontology-mode extraction store a literal-valued fact as a self-loop marked `attributes.literal_object = true`.

On a real workspace under a strict ontology (30 entity and 30 relation types, Haiku 4.5), about 10% of extracted edges were literal-object self-loops, and 6 of the first 14 were misattached:
- 5 of the 6 name another entity extracted from the same episode, so the edge should have gone to that entity:
  - `Program X —RELATED_TO→ Program X`: \"Program X has Person A as a key stakeholder\"
  - `Person B —COLLABORATES_WITH→ Person B`: \"Person B is Person C's counterpart on …\"
- 1 states no value at all, only a page description: `Product T —FOCUSES_ON→ Product T`, \"Subject of strategic direction and engineering oversight\".

Why it happens:
1. **Prompt.** `SINGLE_ENTITY_RULES_LITERAL` in `crates/core/src/prompts/mod.rs` already says to use the same-entity form only when \"no other listed entity takes part\", but the model doesn't follow it reliably.
2. **No check when the edge is stored.** In `crates/core/src/episode.rs` (around L1920–2030), a name-level self-loop becomes `literal_object` whenever literal-object mode is on. The `suspected_misattachment` check is skipped for literal-object edges (`!literal_object && …`), and so is the direction and signature check (`direction_onto … .filter(|_| !literal_object)`).
3. **Any relation can hold a literal self-loop.** That includes symmetric relations such as `COLLABORATES_WITH`, which can never sensibly point an entity at itself.

## Change

### 1. Prompt (ontology mode only)
Strengthen `SINGLE_ENTITY_RULES_LITERAL` and `TASK_ENDPOINT_CLAUSE_LITERAL`:
- The same-entity form is **only** for a literal value: a number, amount, date, duration, status, role or title.
- It is **never** used when the object is another entity in the ENTITIES list, or when the fact names one. Emit the edge to that entity instead.
- A description of an entity that contains no value isn't a fact. Don't extract it. Do **not** add \"description\" or \"quality\" to the allowed list.
- Add BAD and GOOD examples modelled on the misattachments above, using the prompt's existing fictional names (Marlin Core, Lena Moreau, …), not the report's.

The free-form (no ontology) prompt must stay byte-identical, pinned by `testdata/extract_edges_no_ontology.golden.txt`.

### 2. Check when a literal-object edge is stored
When an edge would be stored as `literal_object`, check its fact text against the other entities resolved in the same episode. Matching rules:
- whole words, case-insensitive;
- allow a possessive (`Person B's`);
- match an entity's name or any of its aliases;
- exclude the subject's own name and aliases, and any candidate name that is contained in the subject's name.

Outcomes:
- **Exactly one other entity matches, and the relation accepts the edge:** re-point the target to that entity. Run the re-pointed edge through the same direction and signature check (`crate::direction::check_orientation`, swap or mismatch) as any two-entity edge. Store it without `literal_object`, with `attributes.repointed_from_literal = true`.
- **Several candidates match, or none fits:** keep the self-loop, and set `literal_object = true` and `suspected_misattachment = true`.
- **No other entity is named:** behaviour is unchanged.

### 3. Ontology fields
On relation types in `crates/core/src/ontology.rs`, beside `symmetric` and `extract`:
- **`literal_object: bool`.** Whether a literal-object self-loop may be stored on this relation.
  - The default is `true`, except for relations declared `symmetric: true`, where it defaults to `false`.
  - An explicit value always wins.
  - On a relation with `literal_object: false`, a self-loop is re-pointed per (2). If it can't be re-pointed, it's handled as described under `literal_target` below. It is never stored as a sanctioned literal-object edge.
- **`literal_target: bool`** (default `false`). At most one extractable relation per ontology may set it; more than one is a load error that names the relations.
  - When a self-loop states a genuine value but its relation has `literal_object: false`, the self-loop is stored on the `literal_target` relation instead. `relation_type` becomes that relation, the model's original choice is kept in `attributes.original_relation_type`, and `literal_object` stays `true`.
  - If the ontology declares no `literal_target` relation, the self-loop is kept on the model's relation with `suspected_misattachment = true`.

lcg adds **no built-in relation type**. Hosts declare the attribute relation in their own base ontology. Document `HAS_ATTRIBUTE` with `literal_target: true` as the recommended pattern.

Both fields go into the ontology hash, following the existing append-only-when-present rule (ADR-0032), so an ontology that doesn't use them keeps its hash.

### 4. Reporting
Add `edges_literal_repointed` and `edges_literal_misattached` (flagged literal-object edges) to the process result, alongside `edges_literal_object`. Cover every place `edges_literal_object` is reported today:
- `episode.rs`, `handlers.rs` and `contract/process_chunk.rs`;
- the published result schemas and `contract/`;
- the MCP tool description in `crates/service/src/mcp/tools.rs`;
- telemetry.

Add a feature string (e.g. `literal_object_repoint`) to `FEATURES` and to the reference table.

## Acceptance criteria
(see Success Criteria below; original list: misattachment fixture in `crates/core/tests/it/literal_object_edges.rs`; strict-ontology test with a symmetric relation and a `literal_object: false` relation; no regression for \"joined as CEO in 2017\" and \"monthly budget of $4,200\"; free-form prompt golden unchanged; live eval via `lcg-eval graph-integrity` before/after on the ADR-0823 corpus with numbers posted on the PR and re-recorded cassettes named; reporting in result/schemas/telemetry/feature string; docs, ontology format reference, ADR and changelog fragment — shipped as a patch release with no storage migration.)

## Out of scope
- Repairing existing graphs. Re-extraction fixes them.
- A base ontology or any built-in relation type in lcg.
- The Liminis ontology composer, which will pass the new fields through and declare `HAS_ATTRIBUTE`. That change is a separate issue in the app repo.
- Changes to the free-form (no ontology) extraction path."

## Background

ADR-0823 (#823) lets ontology-mode extraction store a literal-valued fact ("joined as CEO in 2017", "monthly budget of $4,200") as a self-loop marked `attributes.literal_object = true`, so values that have no entity to point at aren't dropped or forced onto a wrong entity.

Community report #949 measured this on a real workspace under a strict ontology (30 entity types, 30 relation types, Haiku 4.5): about 10% of extracted edges were literal-object self-loops, and 6 of the first 14 were misattached. Five of the six named another entity extracted from the same episode (for example "Program X has Person A as a key stakeholder" stored as `Program X —RELATED_TO→ Program X`; "Person B is Person C's counterpart on …" stored as a `COLLABORATES_WITH` self-loop), so the edge should have connected two entities. One stated no value at all, only a description of the page.

Three causes were identified:
1. The ontology-mode prompt already says to use the same-entity form only when no other listed entity takes part, but the model does not follow it reliably.
2. Nothing checks the edge at storage time: for literal-object edges the misattachment check and the direction/signature check are both skipped.
3. Any relation can hold a literal self-loop, including symmetric relations such as `COLLABORATES_WITH`, which can never sensibly point an entity at itself.

The result is silent graph damage: relationships between real entities are lost or recorded as self-loops, and the literal-object marker lends them an air of legitimacy. The decisions in this spec were agreed on #949.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Facts that name another entity become real relationships (Priority: P1)

As a person whose ontology-mode extraction produces literal-object self-loops, I want a self-loop whose fact text names exactly one other extracted entity to be re-pointed to that entity, so the relationship lands in the graph between the two entities instead of as a self-loop.

**Why this priority**: This is the dominant failure in the report (5 of 6 misattachments) and the one that loses real information.

**Independent Test**: Feed canned model output containing a self-loop whose fact names exactly one other entity of the episode; confirm the stored edge targets that entity, has no `literal_object`, carries `repointed_from_literal = true`, and passed the direction/signature check.

**Acceptance Scenarios**:

1. **Given** an episode with entities A and B and a model edge `A —REL→ A` with fact "A has B as a key stakeholder", **When** the episode is processed, **Then** the stored edge is `A —REL→ B` with `repointed_from_literal = true` and no `literal_object` marker.
2. **Given** the same case but the fact says "B's role on A", **When** processed, **Then** the possessive form matches and the edge is re-pointed to B.
3. **Given** a re-pointed edge whose direction or signature does not fit the relation, **When** the orientation check runs, **Then** it is swapped or treated as a mismatch exactly as any two-entity edge would be.
4. **Given** the fact names B only through one of B's aliases, **When** processed, **Then** B still matches.

---

### User Story 2 - Ambiguous literal self-loops are flagged, genuine values are untouched (Priority: P1)

As a maintainer reviewing graph quality, I want self-loops whose fact names several candidate entities (or whose re-pointing doesn't fit) to be kept but flagged as suspected misattachments, and I want genuine value facts to keep working as today.

**Why this priority**: Prevents silent guessing and guarantees ADR-0823's purpose (storing real values) does not regress.

**Independent Test**: Run canned output with (a) a fact naming two other entities, (b) "joined as CEO in 2017", (c) "monthly budget of $4,200", and (d) a subject whose own name contains another entity's name.

**Acceptance Scenarios**:

1. **Given** a self-loop fact naming two other entities, **When** processed, **Then** the self-loop is kept with `literal_object = true` and `suspected_misattachment = true`, and it is counted in `edges_literal_misattached`.
2. **Given** "joined as CEO in 2017" or "monthly budget of $4,200" and no other entity named, **When** processed, **Then** it is stored as a literal-object self-loop exactly as before, unflagged.
3. **Given** a subject "Marlin Core Platform" and another entity "Marlin Core", **When** the fact mentions the subject's own name, **Then** "Marlin Core" is not treated as a candidate (name contained in the subject's name is excluded).
4. **Given** partial-word overlap (candidate "Lena" in "Lenanalytics"), **When** matched, **Then** no match is made (whole words only).

---

### User Story 3 - Ontology authors control where literal self-loops may live (Priority: P2)

As an ontology author, I want to declare per relation whether a literal self-loop is allowed (`literal_object`) and which single relation receives genuine value facts from relations that don't allow them (`literal_target`), so symmetric and structural relations never carry values and values land on an attribute-style relation.

**Why this priority**: Closes the structural cause (any relation can hold a literal self-loop) but depends on the checks from Stories 1–2.

**Independent Test**: Load a strict ontology with a `symmetric: true` relation, a `literal_object: false` relation and a `literal_target: true` relation (and a variant without the target); process canned self-loops on each.

**Acceptance Scenarios**:

1. **Given** a symmetric relation with no explicit `literal_object`, **When** the ontology loads, **Then** its effective `literal_object` is `false`; a non-symmetric relation defaults to `true`; an explicit value always wins.
2. **Given** a genuine value self-loop on a `literal_object: false` relation and a declared `literal_target` relation, **When** processed, **Then** the edge is stored on the `literal_target` relation with `original_relation_type` set to the model's choice and `literal_object = true`.
3. **Given** the same case with no `literal_target` declared, **When** processed, **Then** the self-loop stays on the model's relation, flagged `suspected_misattachment = true`.
4. **Given** a self-loop on a `literal_object: false` relation that names exactly one other entity, **When** processed, **Then** it is re-pointed (Story 1) rather than moved to the `literal_target`.
5. **Given** an ontology with two relations declaring `literal_target: true`, **When** loaded, **Then** loading fails with an error naming both relations.
6. **Given** an ontology that declares neither field, **When** its hash is computed, **Then** it is unchanged from before this feature.

---

### User Story 4 - The model is steered away from the failure at extraction time (Priority: P2)

As an operator, I want the ontology-mode prompt to say clearly that the same-entity form is only for literal values and never for facts naming another listed entity, and that value-free descriptions are not facts, so fewer bad edges are produced in the first place.

**Why this priority**: Reduces the volume the storage check has to catch, but the model remains unreliable, so it is not sufficient alone.

**Independent Test**: Inspect the ontology-mode prompt for the new rule and BAD/GOOD examples; confirm the free-form golden prompt is byte-identical; run the live graph-integrity eval before and after.

**Acceptance Scenarios**:

1. **Given** ontology mode with literal-object edges enabled, **When** the extraction prompt is built, **Then** it restricts the same-entity form to number, amount, date, duration, status, role or title, forbids it when another listed entity is involved, tells the model not to extract value-free descriptions, and includes BAD/GOOD examples using the prompt's existing fictional names.
2. **Given** free-form (no ontology) mode, **When** the prompt is built, **Then** it matches `testdata/extract_edges_no_ontology.golden.txt` byte for byte.

---

### User Story 5 - Operators can see how often re-pointing and flagging happen (Priority: P2)

As an operator, I want the process result, published schemas, MCP tool description and telemetry to report `edges_literal_repointed` and `edges_literal_misattached` next to `edges_literal_object`, and I want the capability advertised as a feature, so I can measure the effect and detect support.

**Why this priority**: Needed to verify the fix on real workspaces and for clients to feature-detect.

**Independent Test**: Process an episode with one re-pointed and one flagged edge; check counts appear in the result, schemas, MCP description and telemetry, and the feature string is in `FEATURES` and the reference table.

**Acceptance Scenarios**:

1. **Given** an episode producing one re-pointed and one flagged edge, **When** the result is returned, **Then** `edges_literal_repointed = 1` and `edges_literal_misattached = 1` appear wherever `edges_literal_object` appears today.
2. **Given** the service is queried for its features, **When** the list is returned, **Then** it includes the new literal-object re-point feature string.

---

### Edge Cases

- A fact naming the subject only (own name or alias): no candidates, behaviour unchanged.
- A candidate whose name is contained in the subject's name is excluded; a candidate whose alias equals the subject's alias is excluded.
- The same candidate matched via both name and alias counts as one candidate, not several.
- Possessive forms (`Person B's`) match; mid-word and substring matches do not.
- A re-pointed edge that fails the direction/signature check is handled like any two-entity edge (swap or mismatch), not silently stored as literal.
- A value-free description self-loop that names no entity (the `FOCUSES_ON` example) is addressed by the prompt only; the storage check has no value-detection step and behaviour is unchanged.
- A relation with `extract: false` cannot be a `literal_target`; the one-per-ontology limit counts extractable relations only.
- A fact on a `literal_object: false` relation naming several entities is flagged, not moved to the `literal_target`.
- Free-form (no ontology) mode: no changes.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: In ontology mode, the extraction prompt MUST state that the same-entity (literal-value) form is only for a literal value (number, amount, date, duration, status, role or title) and MUST NOT be used when the object is another entity in the ENTITIES list or when the fact names one; in that case the edge to that entity is emitted instead.
- **FR-002**: The ontology-mode prompt MUST state that a description containing no value is not a fact and must not be extracted, and MUST NOT add "description" or "quality" to the allowed literal kinds.
- **FR-003**: The ontology-mode prompt MUST include BAD and GOOD examples modelled on the reported misattachments, using the prompt's existing fictional names (not the report's names).
- **FR-004**: The free-form (no ontology) prompt MUST remain byte-identical to `testdata/extract_edges_no_ontology.golden.txt`.
- **FR-005**: When an edge would be stored as `literal_object`, the system MUST match its fact text against the other entities resolved in the same episode, by whole word, case-insensitively, allowing a possessive, on entity name or any alias.
- **FR-006**: Matching MUST exclude the subject's own name and aliases, and any candidate name contained in the subject's name.
- **FR-007**: If exactly one other entity matches and the relation accepts the edge, the target MUST be re-pointed to that entity, the edge MUST pass through `crate::direction::check_orientation` (swap/mismatch) like any two-entity edge, and it MUST be stored without `literal_object` and with `attributes.repointed_from_literal = true`.
- **FR-008**: If several candidates match, or no candidate fits, the self-loop MUST be kept with `literal_object = true` and `suspected_misattachment = true`.
- **FR-009**: If no other entity is named, behaviour MUST be unchanged from today.
- **FR-010**: Relation types MUST support a boolean `literal_object` field: default `true`, except `false` for relations declared `symmetric: true`; an explicit value always wins.
- **FR-011**: A self-loop on a relation with effective `literal_object: false` MUST first be re-pointed per FR-005–FR-008 and MUST never be stored there as a sanctioned literal-object edge.
- **FR-012**: Relation types MUST support a boolean `literal_target` field (default `false`). More than one extractable relation with `literal_target: true` in an ontology MUST be a load error naming the offending relations.
- **FR-013**: When a self-loop states a genuine value (cannot be re-pointed) but its relation has `literal_object: false` and a `literal_target` relation exists, the edge MUST be stored on the `literal_target` relation, with the model's original relation kept in `attributes.original_relation_type` and `literal_object` remaining `true`.
- **FR-014**: When no `literal_target` relation is declared in that situation, the self-loop MUST stay on the model's relation with `suspected_misattachment = true`.
- **FR-015**: lcg MUST NOT add any built-in relation type; hosts declare the attribute relation. Documentation MUST recommend `HAS_ATTRIBUTE` with `literal_target: true` as the pattern.
- **FR-016**: `literal_object` and `literal_target` MUST participate in the ontology hash under the existing append-only-when-present rule (ADR-0032), so an ontology using neither field keeps its existing hash.
- **FR-017**: The process result MUST report `edges_literal_repointed` and `edges_literal_misattached` (count of flagged literal-object edges) alongside `edges_literal_object`, in every place `edges_literal_object` is reported today: the episode processing result, the handler response, the process-chunk contract, the published result schemas and `contract/`, the MCP tool description, and telemetry.
- **FR-018**: A feature string (e.g. `literal_object_repoint`) MUST be added to `FEATURES` and to the reference table.
- **FR-019**: Genuine value facts (e.g. "joined as CEO in 2017", "monthly budget of $4,200") MUST continue to be stored as literal-object self-loops, and the existing `literal_object_edges` tests MUST continue to pass.
- **FR-020**: `docs/ontology.md#literal-valued-facts` MUST document the narrowed rule, both fields, their defaults and the `HAS_ATTRIBUTE` pattern; the ontology format reference MUST list both fields.
- **FR-021**: A record of the narrowed contract MUST be added (amend ADR-0823 or add a new ADR), and a changelog fragment under `changelog.d/` MUST be added; the change ships as a patch release and requires no storage migration.
- **FR-022**: The `lcg-eval graph-integrity` harness MUST gain a metric for literal-object self-loops whose fact names another extracted entity.

### Key Entities *(if applicable)*

- **Literal-object self-loop**: An edge whose source and target are the same entity, marked `attributes.literal_object = true`, carrying a literal value in its fact text.
- **Relation type (ontology)**: Gains `literal_object` and `literal_target` flags beside `symmetric` and `extract`.
- **Edge attributes**: `repointed_from_literal`, `suspected_misattachment`, `original_relation_type` (new or newly applied to literal edges).

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: On a misattachment fixture (canned model output in `crates/core/tests/it/literal_object_edges.rs`) covering one edge naming exactly one other entity, one naming two, a possessive, and a subject whose own name contains another entity's name, no literal-object self-loop is stored whose fact names another extracted entity unless it is flagged; every single-candidate case is re-pointed and has passed the direction and signature check; the ambiguous cases are flagged.
- **SC-002**: With a strict ontology containing a `symmetric: true` relation and a `literal_object: false` relation, a self-loop on either is never stored as a sanctioned literal-object edge; with a `literal_target` relation declared a genuine value fact lands on it keeping `original_relation_type`; without one the fact is flagged.
- **SC-003**: "joined as CEO in 2017" and "monthly budget of $4,200" are still stored as literal-object self-loops, and all pre-existing `literal_object_edges` tests pass.
- **SC-004**: The free-form prompt golden file is unchanged.
- **SC-005**: Running `lcg-eval graph-integrity` on the ADR-0823 corpus before and after, with results posted on the PR: `value_facts.misattached` is at or below its current count, and the new "literal-object self-loop naming another extracted entity" metric decreases. The PR names which ontology-mode cassettes were re-recorded because of the prompt change.
- **SC-006**: The process result, published schemas, MCP tool description and telemetry report the new counts, and the new feature string is advertised.
- **SC-007**: An ontology that uses neither new field has an unchanged hash; an ontology with two `literal_target` relations fails to load with an error naming both.
- **SC-008**: The docs, ontology format reference, ADR record and changelog fragment are present, and the change needs no storage migration.

## Assumptions

- Per the repository convention that ADR numbers are the motivating issue number, a new ADR is named for this issue (`docs/adr/0950-…`) rather than `0949`, unless the narrowed contract is recorded by amending ADR-0823; the choice is the implementer's. The issue text's "ADR-0949" refers to the community report number.
- The "relation accepts the edge" condition in FR-007 means the relation's declared signature and direction allow the re-pointed endpoints (as checked by the existing orientation logic), not any new rule.
- Value detection is not performed at storage time: a self-loop that names no other entity is treated as before, and a value-free description is addressed only by the prompt.
- "Genuine value" in FR-013 means a self-loop that could not be re-pointed because no other entity is named (not one flagged for ambiguity).
- Existing graphs are not repaired; re-extraction picks up the new behaviour.
- The re-pointed edge's other attributes and episode provenance are carried over unchanged from the original edge.
- Re-recording cassettes, and the live eval, require model access and are performed in the Implement/Validate stages, not in this spec stage.

## Out of Scope *(optional)*

- Repairing existing graphs (re-extraction fixes them).
- A base ontology or any built-in relation type in lcg.
- The Liminis ontology composer (passing the new fields through and declaring `HAS_ATTRIBUTE`) — a separate issue in the app repo.
- Changes to the free-form (no ontology) extraction path.
- Adding "description" or "quality" to the allowed literal kinds.

## Source References *(optional)*

- Community report #949 and its agreed decisions (comments 7299381540 and the reporter's reply)
- `docs/adr/0823-literal-object-edges-as-self-loops.md`, `docs/adr/0637-extract-false-assert-only-types.md`, ADR-0032 (ontology hash rule)
- `docs/ontology.md#literal-valued-facts`
- `crates/core/src/prompts/mod.rs` (`literal_object_edges_enabled`, `SINGLE_ENTITY_RULES_LITERAL`, `TASK_ENDPOINT_CLAUSE_LITERAL`)
- `crates/core/src/episode.rs`, `crates/core/src/literal.rs` (`is_suspected_misattachment`), `crates/core/src/ontology.rs` (`RelationType`), `crates/core/src/direction.rs` (`check_orientation`)
- `crates/eval/src/graph_integrity/` (`value_facts.misattached`)
