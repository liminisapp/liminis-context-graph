# Feature Specification: Edge provenance source descriptions (`episode_source_descriptions`)

**Feature Branch**: `fabrik/issue-960`
**Created**: 2026-11-30
**Status**: Specified
**Input**: User description: "Edges: return episode_source_descriptions aligned with episodes, and document provenance vs endpoint mentions (implements #953). Implements the accepted part of community report #953. On edges, `episode_uuids` and `source_descriptions` are by design the episodes that mention **either endpoint** (ADR-0012), and the published schema says they are not provenance. Provenance lives in `episodes`: the episode or episodes that produced the edge (#705). It is returned by `knowledge_list_relationships` and `knowledge_get_entity_neighbors`. A host building 'show sources' read the wrong field. Changing `episode_uuids` would break clients, so it stays as it is. `episodes` carries uuids only, so a host has to look up each episode's `source_description` itself. Change: (1) New field: add `episode_source_descriptions` to edges returned by `knowledge_list_relationships` and `knowledge_get_entity_neighbors`, index-aligned with `episodes`. Fill it in the same queries that enrich edges today (`handle_list_relationships`, `handle_get_entity_neighbors` in `crates/core/src/handlers.rs`): only the episodes listed in `episodes` are looked up, not the endpoints' episodes; like `episodes`, it is omitted when empty; an episode that no longer exists, or has no description, gives an empty string, so the two arrays stay aligned. (2) Schemas: declare the field in the result schemas and `contract/`; extend the `episodes` description to point at it. (3) Docs: in `docs/ipc-mcp-reference.md`, put a short table in the edge-fields section, before any other detail: `episodes` / `episode_source_descriptions`: provenance; `episode_uuids` / `source_descriptions`: endpoint mentions, not provenance. (4) Feature string, e.g. `edge_provenance_descriptions`. Acceptance criteria: (1) An edge extracted from one episode returns exactly that episode in `episodes` and its `source_description` in `episode_source_descriptions`, from both methods. (2) Two edges asserted by different episodes each report only their own episode. (3) `episode_uuids` and `source_descriptions` are unchanged, so existing parity tests pass unmodified. (4) Direct assertions and legacy rows with empty `episodes` don't carry the new field. (5) Schemas, docs, the feature string and a changelog fragment are present. It ships as a patch (additive). Out of scope: changing the meaning of `episode_uuids`; deduplicating edges."

## Background

On edges, `episode_uuids` and `source_descriptions` list the episodes that mention **either endpoint** of the edge (ADR-0012, edge-episode-via-entity-traversal). The published schema already says they are not provenance. The real provenance of an edge, meaning the episode or episodes that produced it (#705), is in the `episodes` field. `knowledge_list_relationships` and `knowledge_get_entity_neighbors` return it.

Community report #953 showed the consequence. A host building a "show sources" view read `episode_uuids` and `source_descriptions`, the wrong pair, and displayed endpoint mentions as if they were where the fact came from. `episodes` holds uuids only, so a host that reads the right field must look up each episode's `source_description` itself.

Changing the meaning of `episode_uuids` would break existing clients, so it stays as it is. The fix is additive:

- Return the source descriptions of the provenance episodes next to `episodes`.
- State the provenance-versus-mention distinction at the top of the edge-fields documentation.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - See where an edge came from in one call (Priority: P1)

A host application calls `knowledge_list_relationships` or `knowledge_get_entity_neighbors` and wants to show the user the sources of each returned edge. Each edge carries `episodes` (provenance uuids) and a new `episode_source_descriptions`, index-aligned with it. The host can render sources without a second lookup per episode.

**Why this priority**: This is the whole point of the issue, and it removes the lookup that made the wrong field tempting.

**Independent Test**: Ingest one episode with a known `source_description` that produces one edge. Call both methods. The edge has `episodes` equal to that single episode's uuid and `episode_source_descriptions` equal to that episode's `source_description`.

**Acceptance Scenarios**:

1. **Given** an edge extracted from one episode, **When** the host calls `knowledge_list_relationships`, **Then** the edge's `episodes` holds exactly that episode's uuid and `episode_source_descriptions` holds exactly that episode's `source_description`.
2. **Given** the same edge, **When** the host calls `knowledge_get_entity_neighbors`, **Then** the edge shows the same `episodes` and `episode_source_descriptions`.
3. **Given** an edge whose `episodes` lists several episodes, **When** it is returned, **Then** `episode_source_descriptions[i]` is the `source_description` of `episodes[i]` for every `i`, and both arrays have the same length.

---

### User Story 2 - Edges from different episodes report only their own provenance (Priority: P1)

Two edges are asserted by different episodes. Each edge reports only its own episode and description. Neither picks up the other's, and neither picks up episodes that merely mention its endpoints.

**Why this priority**: The bug in #953 is exactly this confusion between provenance and endpoint mentions. The new field must not reintroduce it.

**Independent Test**: Ingest two episodes with different `source_description`s, each asserting a different edge between entities that both episodes mention. Each edge's `episodes` and `episode_source_descriptions` contain only its own episode.

**Acceptance Scenarios**:

1. **Given** edge A asserted by episode E1 and edge B asserted by episode E2, **When** both edges are returned, **Then** edge A reports only E1 and its description, and edge B reports only E2 and its description.
2. **Given** an endpoint mentioned by an unrelated episode E3, **When** an edge touching that endpoint is returned, **Then** E3 appears in `episode_uuids` and `source_descriptions` as before, but not in `episodes` or `episode_source_descriptions`.

---

### User Story 3 - Existing clients are unaffected (Priority: P1)

A client written against the current contract keeps working. `episode_uuids` and `source_descriptions` return the same values as before, and edges with no provenance episodes do not gain a new key.

**Why this priority**: Backwards compatibility is the reason the change is additive. The service is consumed by the Liminis app over a stable socket protocol.

**Independent Test**: Run the existing parity tests unmodified. They pass. For a directly asserted edge or a legacy edge with empty `episodes`, the response contains no `episode_source_descriptions` key.

**Acceptance Scenarios**:

1. **Given** any edge, **When** it is returned before and after this change, **Then** `episode_uuids` and `source_descriptions` are identical.
2. **Given** a direct assertion or a legacy row whose `episodes` is empty, **When** it is returned, **Then** neither `episodes` nor `episode_source_descriptions` is present.

---

### User Story 4 - Developers can tell provenance from endpoint mentions from the docs (Priority: P2)

A developer reading the IPC/MCP reference learns, before any other edge detail, which field pair is provenance and which is endpoint mentions. The published schemas say the same thing.

**Why this priority**: The misreading in #953 came from ambiguity. Documentation prevents recurrence, but it delivers no behavior change by itself.

**Independent Test**: Open the edge-fields section of `docs/ipc-mcp-reference.md`. A short table is the first content, and it maps `episodes` / `episode_source_descriptions` to provenance and `episode_uuids` / `source_descriptions` to endpoint mentions, not provenance. The `episodes` description in the result schemas points to the new field.

**Acceptance Scenarios**:

1. **Given** the edge-fields section of the reference doc, **When** a reader opens it, **Then** the provenance table appears before any other detail.
2. **Given** the published result schemas and `contract/`, **When** they are inspected, **Then** `episode_source_descriptions` is declared and the `episodes` description references it.

---

### Edge Cases

- **Provenance episode no longer exists** (deleted or superseded away): its slot in `episode_source_descriptions` is an empty string, so the arrays stay aligned.
- **Provenance episode has no `source_description`**: its slot is an empty string.
- **`episodes` is empty or absent** (direct assertions, legacy rows): `episode_source_descriptions` is omitted. It is never an empty array.
- **Same episode listed more than once in `episodes`**: the descriptions stay index-aligned, with one entry per `episodes` entry.
- **Endpoints mentioned by many episodes**: the lookup covers only the episodes listed in `episodes`, so the cost does not grow with the number of endpoint mentions.
- **Partial result sets** (pagination, limits): each returned edge's two arrays are aligned independently of other edges.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: Edges returned by `knowledge_list_relationships` MUST include `episode_source_descriptions` whenever the edge's `episodes` is non-empty.
- **FR-002**: Edges returned by `knowledge_get_entity_neighbors` MUST include `episode_source_descriptions` whenever the edge's `episodes` is non-empty.
- **FR-003**: `episode_source_descriptions` MUST be index-aligned with `episodes`: the same length, and entry `i` is the `source_description` of the episode at `episodes[i]`.
- **FR-004**: Only episodes listed in the edge's `episodes` MAY contribute to `episode_source_descriptions`. Episodes that merely mention either endpoint MUST NOT.
- **FR-005**: When an episode in `episodes` no longer exists or has no `source_description`, its entry in `episode_source_descriptions` MUST be an empty string, not omitted.
- **FR-006**: When `episodes` is empty or absent (direct assertions, legacy rows), `episode_source_descriptions` MUST be omitted, matching how `episodes` itself is omitted.
- **FR-007**: The values and semantics of `episode_uuids` and `source_descriptions` MUST remain unchanged. Existing parity tests MUST pass without modification.
- **FR-008**: Two edges asserted by different episodes MUST each report only their own episode in `episodes` and `episode_source_descriptions`.
- **FR-009**: The published result schemas and the `contract/` artifacts MUST declare `episode_source_descriptions`, and the `episodes` description MUST point to it.
- **FR-010**: `docs/ipc-mcp-reference.md` MUST open the edge-fields section with a short table, before any other detail, mapping `episodes` / `episode_source_descriptions` to provenance and `episode_uuids` / `source_descriptions` to endpoint mentions, not provenance.
- **FR-011**: The service MUST advertise a new feature string (suggested: `edge_provenance_descriptions`) so hosts can detect that the field is available.
- **FR-012**: A changelog fragment MUST be added, and the change MUST be classified as an additive patch release.

### Key Entities *(if applicable)*

- **Edge (relationship)**: A fact between two entities. It carries `episodes` (provenance: the episodes that produced it) and `episode_uuids` / `source_descriptions` (endpoint mentions: episodes that mention either endpoint).
- **Episode**: A unit of ingested content with a uuid and a `source_description` (`<source_file>:<chunk_id>`).
- **`episode_source_descriptions`** (new): A list of strings, one per entry in an edge's `episodes`, in the same order.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: For an edge extracted from a single episode, both methods return that episode in `episodes` and its `source_description` in `episode_source_descriptions`. This holds in 100% of tested cases.
- **SC-002**: For any returned edge with provenance, `len(episode_source_descriptions) == len(episodes)`, with correct positional correspondence, including when an episode is missing or has no description.
- **SC-003**: Two edges from different episodes each report exactly their own episode, with no cross-contamination from the other edge or from endpoint-mention episodes.
- **SC-004**: The existing test suite, including the parity tests, passes with no modification to existing assertions. `episode_uuids` and `source_descriptions` are byte-for-byte unchanged for the same inputs.
- **SC-005**: Edges with empty `episodes` (direct assertions, legacy rows) contain no `episode_source_descriptions` key.
- **SC-006**: The reference doc, result schemas, `contract/`, feature string and changelog fragment are all present. The method-table and contract-completeness checks pass.
- **SC-007**: A host can render per-edge sources from a single call to either method, with no additional per-episode lookups.

## Assumptions

- **Both methods are the complete set.** `knowledge_list_relationships` and `knowledge_get_entity_neighbors` are the only edge-returning methods that currently expose `episodes`, so these two are the scope. Other edge-returning methods are not changed.
- **No capability flag is needed.** The field is always populated when `episodes` is non-empty and is not behind an opt-in. It is additive and safe for clients that ignore unknown keys.
- **Superseded episodes still resolve.** An episode that is superseded but still stored keeps its description. Only a truly absent episode yields an empty string.
- **Duplicates are not collapsed.** The new array mirrors `episodes` one-to-one, as `source_descriptions` does for `episode_uuids`, even if the same episode repeats.
- **Release classification.** The change adds an optional response key and a feature string, so it is a patch release, as the issue states. The changelog fragment text says so and does not flag it as breaking.
- **Feature-string name.** `edge_provenance_descriptions` is the suggested name from the issue and is used unless it conflicts with an established naming convention.

## Out of Scope *(optional)*

- Changing the meaning, ordering or contents of `episode_uuids` or `source_descriptions`.
- Deduplicating edges.
- Adding the new field to other methods or to node/entity rows.
- Returning anything beyond `source_description` for provenance episodes (for example timestamps or content).

## Source References *(optional)*

- Community report #953 (the "show sources" misreading)
- #705 (provenance in `episodes`)
- ADR-0012, edge-episode-via-entity-traversal (the meaning of `episode_uuids` and `source_descriptions` on edges)
- `docs/ipc-mcp-reference.md`, edge-fields section
