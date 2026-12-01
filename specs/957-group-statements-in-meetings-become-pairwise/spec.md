# Feature Specification: Collapse group statements into participant→topic facts instead of pairwise person cliques

**Feature Branch**: `fabrik/issue-957`
**Created**: 2026-11-30
**Status**: Specified
**Input**: User description: "Implements community report #951. The decisions below were agreed on that issue.

## Problem

In ontology-mode extraction, a statement about a group of people ("A, B, C and D discussed X") is extracted as every pairwise person-to-person edge, all carrying the same fact text: `A —COLLABORATES_WITH→ B`, `A —DISCUSSED→ C`, and so on. That's n(n-1)/2 edges per sentence, so 6 for four people and 45 for ten.

On one 5 KB meeting note (strict ontology, Haiku 4.5), 26 of 51 edges were pairwise links like this. They bury the participant→topic facts and turn `COLLABORATES_WITH` into "were in the same room".

Neither the edge prompt (`crates/core/src/prompts/extract_edges.txt`, plus the ontology-mode rules in `prompts/mod.rs`) nor the commit path in `crates/core/src/episode.rs` handles group statements.

## Change

### 1. Prompt (ontology mode only)

A group statement produces an edge from each participant to the topic (or to the meeting, when the topic isn't an entity), using the relation the text supports (`DISCUSSED`, `DECIDED`, …). It never produces pairwise participant↔participant edges unless the text states a relationship between two specific people ("A and B will pair on X", "A reports to B").

- Add one GOOD and one BAD example using the prompt's existing fictional names.
- **Don't** add any rule asking for `ATTENDED` edges. The host asserts attendance itself from the note's attendee list, so a prompt rule would create duplicates.
- The free-form (no ontology) prompt stays byte-identical, pinned by `testdata/extract_edges_no_ontology.golden.txt`.

### 2. Collapse cliques when an episode's edges are stored

An episode's extracted edges form a **group clique** when all of these hold:
- there are at least 3 edges;
- they share one relation type and identical normalised fact text (trimmed, case-folded, whitespace collapsed);
- their endpoints, taken as unordered pairs, cover every pair of a set of at least 3 participants.

For each group clique:
- **If every participant also has an edge from the same episode to an entity outside the participant set** (the topic or the meeting), the clique's edges aren't stored. Count them in `edges_group_collapsed`.
- **Otherwise**, store them with `attributes.group_statement = true` and count them in `edges_group_flagged`. Nothing is dropped without a fallback.

Edges outside a clique are unaffected, including two-person edges with the same fact text.

### 3. Reporting

- Add `edges_group_collapsed` and `edges_group_flagged` to the process result. Cover every place `edges_literal_object` is reported today: `episode.rs`, `handlers.rs`, `contract/process_chunk.rs`, the published result schemas, and the MCP tool description in `crates/service/src/mcp/tools.rs`.
- Add a feature string (e.g. `group_statement_collapse`).

## Acceptance criteria

1. **Unit and integration tests with canned model output**, in a new module under `crates/core/tests/it/`:
   - a 4-person clique with a participant→topic fallback is collapsed;
   - the same clique without a fallback is flagged, not dropped;
   - a 2-person edge pair and a 3-edge set that isn't a complete graph are left alone;
   - an explicit pairwise statement ("A reports to B") inside a meeting note is kept.
2. **The free-form prompt is byte-identical** (golden file unchanged).
3. **Meeting fixture for `lcg-eval graph-integrity`:** add a fictional meeting note with group statements and an attendee list, and a metric for clique edges (pairwise edges sharing one fact text). Post live before/after numbers on the PR, naming the model used. The `value_facts` metrics must not regress.
4. **Reporting:** the process result, the schemas and the feature string are present. A changelog fragment is added. It ships as a patch, with no storage migration.

## Out of scope

- `ATTENDED` edges. The host asserts these from frontmatter.
- Changes to free-form extraction.
- Repairing existing graphs.

## Sequencing

This is blocked by #950, which changes the same ontology-mode prompt constants. Build on top of it.

## References

- `crates/core/src/prompts/mod.rs`, `crates/core/src/prompts/extract_edges.txt`
- `crates/core/src/episode.rs` (where edges are stored), `crates/core/src/direction.rs` (`signature_mismatch`)
- `docs/graph-integrity-evaluation.md`"

## Background

In ontology-mode extraction, a sentence about a group of people ("A, B, C and D discussed X") is turned into every pairwise person-to-person edge, all carrying the same fact text. That is n(n-1)/2 edges per sentence: 6 for four people, 45 for ten. On one 5 KB meeting note (strict ontology, Haiku 4.5), 26 of 51 edges were pairwise links of this kind.

Two harms follow:

- The useful facts (each participant → the topic) are buried among the pairwise edges.
- Relations such as `COLLABORATES_WITH` stop meaning a working relationship and come to mean "were in the same room".

The edge-extraction prompt and the episode commit path do not currently handle group statements. This issue (implementing community report #951, with decisions agreed there) fixes it in two layers: steer the model away from producing the cliques, and, because models will still emit some, collapse them when an episode's edges are stored. The prerequisite #950, which changes the same ontology-mode prompt text, is already closed, so this work builds on it.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Group statements yield participant→topic facts, not pairwise cliques (Priority: P1)

A user ingests a meeting note in ontology mode. Where the note says several named people discussed or decided something, the graph contains one fact per participant linking them to the topic (or to the meeting when the topic is not an entity), and no participant↔participant edges for that sentence.

**Why this priority**: This is the core defect. The pairwise cliques make up about half of the edges in a sample meeting note and distort the meaning of the relation types.

**Independent Test**: Feed canned model output containing a 4-person pairwise clique plus each participant's edge to the topic. Process the episode and check that none of the clique edges are stored and that the participant→topic edges are.

**Acceptance Scenarios**:

1. **Given** an episode whose extracted edges include a complete pairwise clique over 4 people with one relation type and one fact text, and each of those people also has an edge to a topic entity from the same episode, **When** the episode is processed, **Then** none of the 6 clique edges are stored, the participant→topic edges are stored, and `edges_group_collapsed` is 6.
2. **Given** the ontology-mode edge prompt, **When** it is rendered, **Then** it instructs the model to link each participant to the topic (or the meeting) for group statements and not to emit pairwise participant↔participant edges unless the text states a relationship between two specific people, and it includes one GOOD and one BAD example using the prompt's existing fictional names.

---

### User Story 2 - A clique with no fallback is kept but flagged (Priority: P1)

When the model emits a clique but did not give every participant an edge to a non-participant entity, nothing is lost: the clique edges are stored and marked so consumers can tell them apart.

**Why this priority**: The collapse must never lose information with no fallback. It carries the same priority as User Story 1 because it is the safety half of the same rule.

**Independent Test**: Process canned output with the same 4-person clique but with no participant→topic edges (or with only some participants having one). Check that all clique edges are stored with `attributes.group_statement = true` and that `edges_group_flagged` equals the clique size.

**Acceptance Scenarios**:

1. **Given** a complete 4-person clique and no edge from any participant to an entity outside the participant set, **When** the episode is processed, **Then** all 6 edges are stored with `attributes.group_statement = true` and `edges_group_flagged` is 6.
2. **Given** a complete 4-person clique where only 3 of the 4 participants have an edge to an outside entity, **When** the episode is processed, **Then** the clique is flagged, not collapsed.

---

### User Story 3 - Legitimate pairwise edges are untouched (Priority: P1)

Edges that merely look similar to a clique, and explicit statements about two specific people, are stored exactly as before.

**Why this priority**: False positives would silently drop real facts, so this protects data integrity.

**Independent Test**: Process canned output containing (a) two people linked by two edges with the same fact text, (b) a 3-edge set over 4 people that is not a complete graph, and (c) an explicit "A reports to B" edge inside a meeting note. Check that all are stored unmodified and that both counters are 0.

**Acceptance Scenarios**:

1. **Given** only a pair of edges between two people with the same fact text, **When** the episode is processed, **Then** both are stored with no flag and neither counter changes.
2. **Given** 3 edges with one relation type and one fact text whose endpoints do not cover every pair of a set of at least 3 participants, **When** the episode is processed, **Then** they are stored unmodified.
3. **Given** a meeting-note episode containing an explicit pairwise statement ("A reports to B") alongside group-statement edges, **When** the episode is processed, **Then** the "A reports to B" edge is kept and not counted as collapsed or flagged.

---

### User Story 4 - Operators can see collapse and flag counts (Priority: P2)

Operators and host applications can see how many edges were collapsed or flagged per processed episode, and can detect that the running service supports the behaviour.

**Why this priority**: Visibility is needed to tune and trust the behaviour, but the behaviour itself ships value without it.

**Independent Test**: Process an episode that triggers collapse and flag, and check that both counters appear in the process result, the published result schemas and the MCP tool description, and that the feature string is advertised.

**Acceptance Scenarios**:

1. **Given** any processed episode, **When** the result is returned, **Then** it contains `edges_group_collapsed` and `edges_group_flagged` (0 when nothing was affected), in every place where `edges_literal_object` is reported today.
2. **Given** the service's feature list, **When** a client reads it, **Then** it includes a group-statement-collapse feature string.

---

### User Story 5 - Measurable improvement on a meeting fixture (Priority: P2)

Maintainers can measure clique edges on a meeting note with group statements and confirm that the change reduces them without hurting other graph-integrity metrics.

**Why this priority**: It gives live evidence for the change, but it is not needed for the behaviour to work.

**Independent Test**: Run the graph-integrity evaluation on the new fixture before and after the change with the same model, and compare the clique-edge metric and the `value_facts` metrics.

**Acceptance Scenarios**:

1. **Given** the new fictional meeting-note fixture (with group statements and an attendee list), **When** the graph-integrity evaluation runs, **Then** it reports a metric counting clique edges (pairwise edges sharing one fact text).
2. **Given** before and after live runs with the model named, **When** results are posted on the PR, **Then** clique edges go down and the `value_facts` metrics do not regress.

---

### Edge Cases

- A clique of exactly 3 participants (3 edges) qualifies. A set of 3 edges that does not form a triangle over 3 participants does not qualify.
- Edges with the same endpoints but different relation types, or different normalised fact text, never form a clique together.
- Fact texts that differ only in case, surrounding whitespace or internal whitespace runs count as identical.
- A participant with an edge only to another participant (no outside entity) does not satisfy the fallback condition.
- An edge from a participant to an outside entity in a different episode does not count; the fallback must come from the same episode.
- Several group cliques in one episode (different relation types or fact texts) are each evaluated independently; one may be collapsed while another is flagged.
- Edges already carrying other attributes keep them; the group-statement flag is added alongside.
- A two-person pair with the same fact text, however many such pairs exist, is never treated as a clique.
- Free-form (no ontology) extraction is unaffected, including its prompt text.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: In ontology mode, the edge-extraction prompt MUST instruct the model that a statement about a group of people produces an edge from each participant to the topic (or to the meeting when the topic is not an entity), using the relation the text supports, and MUST NOT produce pairwise participant↔participant edges unless the text states a relationship between two specific people.
- **FR-002**: The ontology-mode prompt MUST include exactly one GOOD and one BAD example for group statements, using the prompt's existing fictional names.
- **FR-003**: The ontology-mode prompt MUST NOT contain any rule asking for `ATTENDED` edges.
- **FR-004**: The free-form (no ontology) edge prompt MUST remain byte-identical to its current pinned golden file.
- **FR-005**: When an episode's extracted edges are stored, the system MUST detect group cliques: at least 3 edges sharing one relation type and identical normalised fact text (trimmed, case-folded, whitespace collapsed), whose endpoints, taken as unordered pairs, cover every pair of a set of at least 3 participants.
- **FR-006**: For a detected group clique where every participant has at least one edge, from the same episode, to an entity outside the participant set, the system MUST NOT store the clique's edges and MUST add their number to `edges_group_collapsed`.
- **FR-007**: For a detected group clique where at least one participant lacks such an edge, the system MUST store all of the clique's edges with `attributes.group_statement = true` and add their number to `edges_group_flagged`.
- **FR-008**: Edges that are not part of a detected group clique MUST be stored exactly as before, including two-person edges that share a fact text, sets of edges that are not a complete graph, and explicit pairwise statements between two specific people.
- **FR-009**: The process result MUST include `edges_group_collapsed` and `edges_group_flagged` in every place `edges_literal_object` is reported today: the episode-processing result, the request handler result, the chunk-processing contract, the published result schemas, and the MCP tool description.
- **FR-010**: The service MUST advertise a new feature string (e.g. `group_statement_collapse`) indicating support for the behaviour.
- **FR-011**: Automated tests using canned model output, in a new module in the integration-test suite, MUST cover: a 4-person clique with fallback is collapsed; the same clique without fallback is flagged and not dropped; a 2-person edge pair is left alone; a 3-edge non-complete set is left alone; an explicit pairwise statement ("A reports to B") inside a meeting note is kept.
- **FR-012**: A fictional meeting-note fixture with group statements and an attendee list MUST be added for the graph-integrity evaluation, together with a metric counting clique edges (pairwise edges sharing one fact text).
- **FR-013**: A changelog fragment MUST be added for this change, treated as a patch release, requiring no storage migration. Because the process result gains new fields, the fragment text MUST name the affected clients.

### Key Entities

- **Group clique**: A set of at least 3 edges from one episode, sharing a relation type and normalised fact text, whose endpoints cover every pair among at least 3 participant entities.
- **Participant set**: The entities that are endpoints of a group clique's edges.
- **Fallback edge**: An edge from the same episode from a participant to an entity outside the participant set (the topic or the meeting).
- **`group_statement` attribute**: A boolean marker on stored edges of a flagged clique.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: For every canned-output scenario in FR-011, the stored edges and both counters match the expected values exactly.
- **SC-002**: The free-form edge prompt is byte-identical to its golden file.
- **SC-003**: On the new meeting fixture, with the same live model before and after, the number of clique edges drops. The PR records both numbers and names the model.
- **SC-004**: On the same before/after comparison, no `value_facts` metric regresses.
- **SC-005**: The process result, published result schemas, MCP tool description and feature list all expose the new counters or feature string, and the existing contract-completeness checks pass.
- **SC-006**: Existing graphs are unchanged by deploying this change, and no storage migration is required.

## Assumptions

- A participant's fallback edge is any edge from the same episode between that participant and an entity outside the participant set, regardless of relation type or direction.
- Clique detection groups edges first by relation type and normalised fact text, then looks for a complete graph over at least 3 participants within each group. Edges with different relations or fact text are never merged into one clique.
- Where one group contains a complete graph over a participant set plus extra edges that are not part of it, only the edges that make up the complete graph are treated as the clique; the rest are unaffected.
- The collapse and flag logic applies in ontology mode, where the commit path is aware of an ontology. Free-form extraction is out of scope.
- The `group_statement` attribute is stored with the edge's existing attributes and needs no schema or storage migration.
- The existing fictional names in the prompt are reused for the examples so the prompt text stays consistent.
- The live before/after evaluation needs model access that the implementer may not have. If it is unavailable, the PR states this and supplies the deterministic fixture and metric.

## Out of Scope *(optional)*

- Asserting or prompting for `ATTENDED` edges; the host asserts attendance from the note's attendee list.
- Any change to free-form extraction or its prompt.
- Repairing or rewriting group cliques already present in existing graphs.
- Changes to relation-type definitions in any ontology.

## Source References *(optional)*

- Community report #951 (agreed decisions) and blocking issue #950 (closed).
- `docs/graph-integrity-evaluation.md`
- The recently added literal-object handling (#949), whose reporting path this change follows.
