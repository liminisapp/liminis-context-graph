# Feature Specification: Lean edge and entity reads (endpoint mentions opt-in, capped entity mentions, `fields` projection)

**Feature Branch**: `fabrik/issue-1033`
**Created**: 2026-12-04
**Status**: Specified
**Input**: User description:

> Implements community request #1022. That issue is the reporter-facing record, with the measurements; this one is the spec.
>
> ## Problem
>
> Every edge a read returns carries the mention lists of **both of its endpoint entities**: `GraphEdge.episode_uuids` and `GraphEdge.source_descriptions` (`crates/core/src/contract/graph.rs`, documented as endpoint mentions, not provenance, since #953/#960). Every entity carries its full mention list: `GraphEntity.episode_uuids` and `source_descriptions`.
>
> On a hub entity these lists run to thousands of entries and repeat on every edge. Reported on lcg 0.24.1 (about 21k entities and 24k episodes):
>
> - `knowledge_get_entity_neighbors` with `num_results: 150` returns 7 MB for a small entity, 45 MB for a medium one, and over 50 MB for a hub;
> - one edge whose own `episodes` held 1 uuid had an `episode_uuids` of 3,357;
> - one entity has 10,279 mentions.
>
> Hosts buffering one JSON-RPC line never finish such a reply, and MCP agents exceed tool-result limits.
>
> ## Change
>
> 1. **Endpoint mentions become opt-in on edge reads.** `knowledge_get_entity_neighbors`, `knowledge_find_relationships`, `knowledge_list_relationships`, `knowledge_get_edges_by_uuids`, `knowledge_get_edges_by_group` and `knowledge_walk` omit `episode_uuids` and `source_descriptions` from each edge by default.
>    - A new param `include: ["endpoint_mentions"]` returns them as today.
>    - The edge's own provenance (`episodes`, `episode_source_descriptions`, `belief`) stays in the default shape.
>    - Check the list of edge-returning reads against the code; it must cover every method that returns `GraphEdge`.
> 2. **Entity mention lists are capped, with a count.** Every read that returns entities (`GraphEntity`, and `ListedEntity` when its mention fields are requested) returns at most N mentions:
>    - newest first, index-aligned as today;
>    - plus `mention_count` (the total) and `mentions_truncated: true` when cut.
>    - The default N is 20. A `mentions_limit` param raises it, up to a documented maximum.
>    - Callers that need every mention page through `knowledge_get_episodes` filtered by entity. If that filter does not exist, add it, or say in Plan why another existing read already serves.
> 3. **`fields` projection** on the edge reads in (1) and the entity-returning reads, consistent with ADR-0667's `fields` on `knowledge_get_episodes` and `knowledge_list_entities`: only the named keys are returned. `fields` composes with `include`: a field that needs an include is returned only when the include is given, or the request is an invalid-params error. Pick one, and document it.
> 4. **The MCP tools follow the IPC methods** (the tools in `crates/service/src/mcp/tools.rs` and their descriptions).
> 5. **Compatibility.** This changes a default reply shape, so it is a minor release.
>    - Add a feature string in `knowledge_capabilities` (for example `lean_reads`).
>    - Update the published params and result JSON Schemas (ADR-0852, ADR-0937).
>    - Add a changelog fragment under **Changed**, with an Upgrading note saying how to get the old shape.
>    - Specify decides whether an extra transition flag is needed beyond `include: ["endpoint_mentions"]` plus `mentions_limit`. The default is no extra flag.
> 6. **An ADR** records the default and the cap, and why endpoint mentions are not provenance. Reference ADR-0001's either-endpoint traversal note.
>
> ## Constraints
>
> - Reads only: no storage, WAL or migration change. Writes and ingest are untouched.
> - Don't change ranking or which edges and entities are returned; only their shape.
> - Paging and a response-size guard are out of scope: #1023 has its own implementation issue, blocked by this one.
> - Keep reads fast. The cap should come from the query (limit plus count) where the storage layer allows it, not by loading the full list and truncating. State in the PR which it is for each read.
>
> ## Acceptance criteria
>
> 1. A test graph with one entity holding at least 10,000 mentions and 150 edges: a default `knowledge_get_entity_neighbors` reply is proportional to its edges and nodes (kilobytes per edge), with the byte size asserted in the test. `include: ["endpoint_mentions"]` on the same call returns today's shape.
> 2. Every listed edge read omits the endpoint lists by default and returns them with the include. A test enumerates the methods, so a new edge read can't silently miss it.
> 3. Entity replies carry `mention_count`, cap at the default, honour `mentions_limit` up to the maximum, and set `mentions_truncated` correctly at the boundary (N-1, N, N+1).
> 4. `fields` works on every listed read and composes with `include` as documented.
> 5. The schemas, `docs/ipc-mcp-reference.md`, the MCP tool descriptions and the capabilities feature string are updated, and the contract tests pass.
> 6. Full suite and e2e jobs pass. Cassette replays are unaffected, since there are no ingest changes.
>
> ## References
>
> #1022 (measurements), #1023 (paging and size guard, next), #953, #960, ADR-0001, ADR-0667, ADR-0852, ADR-0937; `crates/core/src/contract/graph.rs` (`GraphEdge`, `GraphEntity`, `ListedEntity`, `EntityNeighborsResult`), `crates/core/src/handlers.rs`, `crates/core/src/db.rs` (`get_entity_neighbors`), `crates/service/src/mcp/tools.rs`.

## Background

Graph reads attach to every edge the mention lists (`episode_uuids`, `source_descriptions`) of both endpoint entities, and to every entity its full mention list. These are endpoint mentions, not provenance (#953/#960): the edge's own provenance is `episodes`, `episode_source_descriptions` and `belief`. On hub entities the lists run to thousands of entries and repeat on every edge, so a `knowledge_get_entity_neighbors` reply with `num_results: 150` reaches 7 MB (small entity), 45 MB (medium) and over 50 MB (hub) on a graph of about 21k entities and 24k episodes. One edge with a single producing episode carried 3,357 endpoint mentions; one entity has 10,279 mentions. Hosts that buffer one JSON-RPC line never finish such a reply, and MCP agents exceed tool-result limits. The reporter-facing record with the measurements is #1022. Paging and a response-size guard are a separate follow-up (#1023, blocked by this issue).

Findings from reading the published contract, which shape the requirements below:

- `knowledge_walk` edges (`WalkEdgeOut`) do not carry `episode_uuids` or `source_descriptions` at all today; they already expose provenance only behind `include_provenance`. The issue's list of "edges that carry endpoint mentions" is therefore wrong for walk, and the "check the list against the code" instruction applies.
- `knowledge_find_relationships` returns `RelationshipEdge`, and `knowledge_find_entities` returns `EntityNode`, which are distinct shapes from `GraphEdge`/`GraphEntity` but carry the same mention fields. `find_entities` already has its own capped, newest-first mention mode (`include_episodes`, #857) with an `episodes_truncated` flag.
- `knowledge_get_nodes_by_group` and `knowledge_resolve_entity` already return empty mention lists; only reads that enrich mentions (e.g. `knowledge_get_entity_neighbors`, `knowledge_list_entities`) are affected by a cap.
- `knowledge_get_episodes` has no entity filter today (its params are `cursor`, `fields`, `group_id(s)`, `last_n`, `name_prefix`, `uuids`).
- ADR-0667 already established `fields` projection (a key filter over the serialized item) on `knowledge_get_episodes` and `knowledge_list_entities`.
- The "either-endpoint traversal" rationale lives in the edge-episode-via-entity-traversal ADR (ADR-0012; the "ADR-0001" cited in the issue is likely a pre-consolidation number, see the historical numbering appendix in `docs/adr/index.md`).

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Neighbourhood reads stay small by default (Priority: P1)

A host or MCP agent calls `knowledge_get_entity_neighbors` (or another edge read) on a hub entity and gets a reply whose size depends on the number of edges and nodes, not on how many episodes mention the endpoints.

**Why this priority**: This is the reported failure: replies of tens of megabytes that hosts cannot buffer.

**Independent Test**: Build a graph with one entity of at least 10,000 mentions and 150 edges; call `knowledge_get_entity_neighbors` with defaults and assert the reply byte size is within a kilobytes-per-edge budget.

**Acceptance Scenarios**:

1. **Given** an entity with 10,000+ mentions and 150 edges, **When** `knowledge_get_entity_neighbors` is called with defaults, **Then** no edge contains `episode_uuids` or `source_descriptions`, edges still carry `episodes`, `episode_source_descriptions` and `belief` where they did before, and the reply size is proportional to edges plus nodes.
2. **Given** the same call with `include: ["endpoint_mentions"]`, **When** the reply is returned, **Then** each edge carries `episode_uuids` and `source_descriptions` exactly as before this change.
3. **Given** each edge-returning read, **When** called with defaults, **Then** its edges omit the endpoint lists; **When** called with `include: ["endpoint_mentions"]`, **Then** they are present.

---

### User Story 2 - Entity mentions are capped, with a count (Priority: P1)

A caller reading entities gets the newest mentions up to a cap, knows the true total, and knows whether the list was cut.

**Why this priority**: Entity lists are the second source of the size problem (10,279 mentions on one entity) and are repeated per node in neighbour replies.

**Independent Test**: Seed entities with N-1, N, and N+1 mentions (N = the cap in force) and assert `mention_count`, list length and `mentions_truncated` for each.

**Acceptance Scenarios**:

1. **Given** an entity with 5 mentions, **When** read with defaults, **Then** it returns 5 mentions, `mention_count: 5`, and no `mentions_truncated`.
2. **Given** an entity with 20 mentions and one with 21, **When** read with defaults, **Then** the first returns 20 mentions untruncated and the second returns the newest 20 with `mention_count: 21` and `mentions_truncated: true`.
3. **Given** an entity with 10,279 mentions, **When** read with `mentions_limit: 100`, **Then** it returns the newest 100, index-aligned `episode_uuids` and `source_descriptions`, `mention_count: 10279` and `mentions_truncated: true`.
4. **Given** `mentions_limit` above the documented maximum, **When** the call is made, **Then** the result is capped at the maximum and `mentions_truncated`/`mention_count` still describe the truth.

---

### User Story 3 - Page through every mention of an entity (Priority: P2)

A caller that needs all of an entity's mentions can get them, newest first, by paging, without relying on the removed bulk lists.

**Why this priority**: The cap removes the only way to see everything in one call; without a paging path the change would lose capability.

**Independent Test**: For an entity with more mentions than one page, page to exhaustion and assert the union equals the entity's full mention set with no duplicates.

**Acceptance Scenarios**:

1. **Given** an entity with 10,279 mentions, **When** a caller pages the episode read filtered by that entity, **Then** every mentioning episode is returned exactly once across pages.

---

### User Story 4 - Projection with `fields` (Priority: P2)

A caller names only the keys it needs on edge and entity reads and receives only those.

**Why this priority**: Lets MCP agents shrink replies further, consistent with ADR-0667.

**Independent Test**: Call each listed read with `fields` and assert only the named keys appear on each item.

**Acceptance Scenarios**:

1. **Given** `fields: ["uuid", "fact"]` on an edge read, **When** called, **Then** each edge contains exactly `uuid` and `fact`.
2. **Given** `fields: ["episode_uuids"]` on an edge read without `include`, **When** called, **Then** the request is an invalid-params error naming `include: ["endpoint_mentions"]`.
3. **Given** the same `fields` with `include: ["endpoint_mentions"]`, **When** called, **Then** each edge contains `episode_uuids`.
4. **Given** `fields: ["name", "episode_uuids"]` on an entity read, **When** called, **Then** each entity contains `name` and the capped `episode_uuids`.

---

### User Story 5 - Clients can detect and discover the new shape (Priority: P2)

An integrator can tell the server has lean reads, and an upgrader knows how to restore the old shape.

**Why this priority**: This changes a default reply shape; a minor release must be discoverable and reversible by the caller.

**Independent Test**: `knowledge_capabilities` lists the feature string; the changelog fragment and reference docs describe the migration.

**Acceptance Scenarios**:

1. **Given** the new server, **When** `knowledge_capabilities` is called, **Then** `features` contains `lean_reads`.
2. **Given** a client needing the old edge shape, **When** it passes `include: ["endpoint_mentions"]` and a large `mentions_limit`, **Then** it gets the old edge shape and entity lists up to the maximum.

---

### Edge Cases

- An unknown `include` value, a non-array `include`, a non-integer or negative `mentions_limit`, or an unknown `fields` key is an invalid-params error, consistent with ADR-0667.
- `mentions_limit: 0` returns no mentions but still returns `mention_count` (and `mentions_truncated: true` when the count is above zero).
- An entity with no mentions returns empty lists and `mention_count: 0`.
- `include` on `knowledge_walk` is not meaningful (walk edges never carry endpoint mentions) and must not change walk replies.
- Edge reads with `include: ["endpoint_mentions"]` return the endpoint lists as before, in full: the entity cap does not apply to edge endpoint lists.
- `believed_only`/`as_of` filtering and ranking are unaffected: the same edges and entities are returned in the same order, only their shape changes.
- Reads that already return empty mention lists (`knowledge_get_nodes_by_group`, `knowledge_resolve_entity`) keep doing so and do not report a misleading `mention_count: 0`.
- `knowledge_find_entities` with `include_episodes` keeps its existing behaviour; its truncation signalling must not be left inconsistent with the new fields.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: Every read that returns edges omits each edge's `episode_uuids` and `source_descriptions` by default. The covered set is every method that returns `GraphEdge` or `RelationshipEdge`: `knowledge_get_entity_neighbors`, `knowledge_find_relationships`, `knowledge_list_relationships`, `knowledge_get_edges_by_uuids` and `knowledge_get_edges_by_group`, plus any other method found in the code that returns these shapes.
- **FR-002**: Those reads accept `include`, an array whose only defined value is `"endpoint_mentions"`; with it each edge carries `episode_uuids` and `source_descriptions` exactly as before this change. Unknown values are an invalid-params error.
- **FR-003**: The default edge shape keeps the edge's own provenance (`episodes`, `episode_source_descriptions`, `belief`, `warrant`, `valid_at_source`) unchanged.
- **FR-004**: `knowledge_walk` edges carry no endpoint mentions today and continue to carry none; walk is covered by FR-009 (`fields`) only, and is recorded as not subject to FR-001/FR-002 in the ADR and reference docs.
- **FR-005**: Every entity read that populates mention lists (`GraphEntity`, `EntityNode`, and `ListedEntity` when its mention fields are requested) returns at most N mentions, newest first, with `episode_uuids` and `source_descriptions` index-aligned as today. The default N is 20.
- **FR-006**: Such entities also carry `mention_count` (the total number of mentions) and, only when the list was cut, `mentions_truncated: true`. `mentions_truncated` is omitted when the list is complete.
- **FR-007**: Entity reads accept `mentions_limit`, a non-negative integer that sets N. Values above the documented maximum (500) are clamped to the maximum, not rejected; the clamp is documented. A non-integer or negative value is an invalid-params error. `mentions_limit` does not change which entities are returned.
- **FR-008**: A caller can enumerate every mention of an entity, newest first, with keyset paging: `knowledge_get_episodes` gains an entity filter (`entity_uuid`) that composes with its existing `cursor`, `fields` and paging semantics (ADR-0667). Plan may instead show that an existing read already serves this and document it, but the capability must exist and be tested.
- **FR-009**: The edge reads in FR-001, `knowledge_walk`, and the entity-returning reads accept `fields`, returning only the named keys per item, consistent with ADR-0667 (a key filter over the serialized item; membership and order unchanged). An unknown key is an invalid-params error.
- **FR-010**: `fields` composes with `include` as follows: naming a key that requires an include (`episode_uuids` or `source_descriptions` on an edge) without that include is an invalid-params error that names the missing include. It is never silently dropped and never silently enables the include. The choice is documented in the reference docs and the ADR.
- **FR-011**: The MCP tools in `crates/service/src/mcp/tools.rs` expose the new params (`include`, `mentions_limit`, `fields`) on the affected tools, with input schemas and descriptions that state the new defaults, the cap and the way to get the old shape.
- **FR-012**: `knowledge_capabilities` lists the feature string `lean_reads`. No further transition flag is added: `include: ["endpoint_mentions"]` plus `mentions_limit` fully restores the old shape (up to the maximum cap on entities).
- **FR-013**: The published params and result JSON Schemas (`contract/params/`, result mirrors, ADR-0852/ADR-0937), the method table, `docs/ipc-mcp-reference.md`, and the MCP tool counts/tests are updated; the contract-completeness tests pass.
- **FR-014**: A changelog fragment under `changelog.d/` records the change under **Changed**, flags the default-shape change as affecting raw-socket clients (naming them), and includes an Upgrading note on restoring the old shape.
- **FR-015**: An ADR named for issue #1033 (`docs/adr/1033-<slug>.md`) records the default, the cap (default 20, maximum 500), the `fields`/`include` composition rule, the walk finding, and why endpoint mentions are not provenance, referencing the either-endpoint traversal ADR (ADR-0012, historically cited as ADR-0001).
- **FR-016**: The change is read-shape only: no storage, WAL, migration, ranking, or membership change; writes and ingest are untouched; cassette replays are unaffected.
- **FR-017**: The cap is applied in the query (limit plus count) where the storage layer allows it rather than by loading the full list and truncating; the PR states, per read, which approach is used.
- **FR-018**: A test enumerates the edge-returning methods so that a new edge read cannot be added without the opt-in behaviour.

### Key Entities *(if applicable)*

- **Edge (`GraphEdge` / `RelationshipEdge`)**: a fact between two entities; its own provenance is `episodes`/`episode_source_descriptions`/`belief`; `episode_uuids`/`source_descriptions` are the mentions of its endpoints (now opt-in).
- **Entity (`GraphEntity` / `EntityNode` / `ListedEntity`)**: a node with a mention list (episodes that mention it), now capped and accompanied by `mention_count` and `mentions_truncated`.
- **Mention**: an episode that mentions an entity, paired with its `source_description`.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: On a graph with an entity of 10,000+ mentions and 150 edges, a default `knowledge_get_entity_neighbors` reply is within a kilobytes-per-edge budget asserted in the test (versus tens of megabytes before).
- **SC-002**: With `include: ["endpoint_mentions"]` the same call returns the pre-change edge shape (same keys and values).
- **SC-003**: 100% of the enumerated edge reads omit endpoint mentions by default and return them with the include, verified by an enumerating test.
- **SC-004**: `mention_count` and `mentions_truncated` are correct at N-1, N and N+1 mentions for the default cap and for an explicit `mentions_limit`, and at the maximum.
- **SC-005**: `fields` returns exactly the named keys on every listed read, and the `fields` + `include` rule behaves as specified (error without include, value with it).
- **SC-006**: Paging by entity returns every mention of a 10,000+ mention entity exactly once.
- **SC-007**: `knowledge_capabilities` reports `lean_reads`; schemas, reference docs, MCP descriptions and the contract tests are consistent and passing.
- **SC-008**: The full suite and e2e jobs pass with no change to cassette replays.

## Assumptions

- The `fields`/`include` conflict is resolved as an invalid-params error (explicit, no silent empty or silent enable); this is a reversible documentation-level choice.
- The maximum `mentions_limit` is 500; values above are clamped. The default of 20 is as specified in the issue.
- `include` accepts only `"endpoint_mentions"` for now; the array form leaves room for later values.
- With `include: ["endpoint_mentions"]`, edge endpoint lists are returned uncapped ("as today"); bounding them is #1023's concern.
- `mention_count` and `mentions_truncated` appear only on reads that populate mention lists today; reads that return empty lists (`get_nodes_by_group`, `resolve_entity`) are unchanged.
- `knowledge_find_entities` gets the same default cap and fields (`mention_count`, `mentions_truncated`, `mentions_limit`) while `include_episodes` and its `episodes_truncated` flag keep working unchanged; Plan decides how the two signals coexist.
- `knowledge_walk` has no endpoint mentions to omit; the issue's listing of it under (1) is treated as an error and recorded, not implemented.
- The entity filter for paging is added to `knowledge_get_episodes` as `entity_uuid`, since no existing read serves; Plan may substitute an existing read if one is found that does.
- Minor-version release; no extra transition flag.

## Out of Scope *(optional)*

- Paging for edge/entity reads, and a response-size guard (#1023).
- Capping or paging the endpoint lists returned under `include: ["endpoint_mentions"]`.
- Any storage, WAL, migration, ranking, or result-membership change; any write or ingest change.
- Changing edge provenance fields (`episodes`, `episode_source_descriptions`, `belief`).

## Source References *(optional)*

- #1022 (reporter measurements), #1023 (paging and size guard), #953, #960
- ADR-0667 (`fields`/paging on episodes and entities), ADR-0852, ADR-0937 (published schemas), ADR-0012 (edge episode via entity traversal; "ADR-0001" in the issue)
- `crates/core/src/contract/graph.rs`, `crates/core/src/contract/find.rs`, `crates/core/src/methods.rs`, `crates/core/src/handlers.rs`, `crates/core/src/db.rs`, `crates/service/src/mcp/tools.rs`
