# Feature Specification: knowledge_entity_context — one LLM-free read of an entity's excerpts, facts and neighbours

**Feature Branch**: `fabrik/issue-1041`
**Created**: 2026-12-07
**Status**: Specified
**Input**: User description: "Implements community request #841. #841 is the reporter-facing record; this is the spec. The design must leave room for #846 (a one-call budgeted context tool), but #846 is not built here.

## Problem

To gather the context for one concept, a client doing its own synthesis (WebBrain's Liminis plugin, for example) makes several calls and applies a heuristic:

- `knowledge_find_entities`;
- a 500-episode `knowledge_get_episodes` scan;
- attributing entity names to episodes by substring match;
- `knowledge_get_entity_neighbors` for each of several seeds.

Each client reinvents this, and the substring attribution is wrong whenever a name is ambiguous. lcg already stores the exact answers (`MENTIONS`, edge provenance), so one read can return them.

## What exists to build on

- `knowledge_resolve_entity` (name to entity).
- `knowledge_get_episodes` with `entity_uuid` (#1033): every episode that mentions an entity, newest first, paged.
- Entity mention caps with `mention_count` / `mentions_truncated` (#1033).
- `knowledge_list_relationships` with `endpoint_uuid` (#1034), and `knowledge_get_entity_neighbors` with paging and `fields` (#1033, #1034).
- Edge provenance: `episodes`, `episode_source_descriptions` and `belief`. `support` and `corroboration` come from `knowledge_find_relationships`.
- The reply-size guard and `truncated` (#1034).
- ADR-0820: no LLM call on the read path.

## Change

1. **`knowledge_entity_context` (read scope).**
   - **Params:**
     - `entity_uuid`, or `name` plus an optional `kind` (resolved as `knowledge_resolve_entity` does; an unresolved name returns `found: false`, not an error);
     - `group_ids`;
     - `max_excerpts` (default 10), `max_facts` (default 20) and `max_neighbors` (default 20), each with a documented maximum;
     - `excerpt_chars` (the length of each excerpt);
     - `as_of`, and the belief params the edge reads already take.
   - **Result:**
     - `entity`: the entity with capped mentions, `mention_count` and `mentions_truncated`;
     - `excerpts`: the newest live mentioning episodes, each `{episode_uuid, source_file, source_description, created_at, valid_at, text}`. `text` is the passage around the entity's mention, or the episode's leading text when no offset is known; Plan decides which, and says why;
     - `facts`: the entity's top edges, either direction, with the edge's own provenance (`episodes`, `episode_source_descriptions`, `belief`) and no endpoint mentions. Plan picks the ordering (for example belief, support, then recency) and documents it;
     - `neighbors`: the entities at the other end of those facts, with capped mentions, no duplicates, each carrying the relation types that link them;
     - counts with `truncated` flags for each list, and `next` hints naming the paged read that continues each list (`knowledge_get_episodes` with `entity_uuid`, `knowledge_list_relationships` with `endpoint_uuid`).
   - The reply fits the size guard. Lists are cut at item boundaries with their `truncated` flags set, never failed.
2. **Composition, not new storage:** it is built from the existing queries. Plan states the query count, which must stay bounded and not grow with mention count.
3. **Capabilities, schemas and docs:**
   - a feature string (for example `entity_context`);
   - params and result schemas (ADR-0852, ADR-0937);
   - `ipc-mcp-reference`;
   - `integrator-guide` (caller-side synthesis: replace the multi-call recipe);
   - an MCP tool;
   - a changelog fragment;
   - an ADR that also sketches how #846 would sit on top of this read, without committing to it.

## Constraints

- No LLM call (ADR-0820). No storage, WAL or migration change.
- Ranking and selection reuse existing scoring; no new retrieval tuning.
- Additive only.

## Acceptance criteria

1. On a test graph (an entity with more mentions, facts and neighbours than the defaults), the reply holds:
   - exactly the newest `max_excerpts` live mentioning episodes;
   - `max_facts` edges in the documented order;
   - neighbours without duplicates;
   - correct counts and `truncated` flags.
2. `name` resolution matches `knowledge_resolve_entity`; an unknown name gives `found: false`.
3. Superseded episodes and edges that aren't believed are excluded or marked, consistently with the existing belief params and `as_of`.
4. With a low reply-size ceiling, the reply is cut with `truncated` flags and stays within the ceiling.
5. The query count is constant in the entity's mention count, shown in the test or measured in the PR.
6. Schemas, docs, MCP and capabilities are updated, and the contract tests pass. Full suite and e2e jobs pass.

## Out of scope

- #846's budgeted multi-source tool (passages, community pages, character budget).
- Any LLM summarisation.

## References

#841, #846, #857, #860, #854, #1033, #1034, ADR-0820, ADR-0667, ADR-0852, ADR-0937; `crates/core/src/handlers.rs`, `crates/core/src/db.rs`, `crates/service/src/mcp/tools.rs`."

## Background

A client that does its own synthesis over lcg (WebBrain's Liminis plugin is the reporter's example, request #841) needs "everything the graph knows about this one concept". Today it has to chain several calls and apply a heuristic of its own:

- find the entity with `knowledge_find_entities`;
- scan up to 500 episodes with `knowledge_get_episodes`;
- guess which episodes concern the entity by substring-matching its name against episode text;
- call `knowledge_get_entity_neighbors` for each of several seeds.

Every client reinvents this recipe. The substring attribution is wrong whenever a name is ambiguous (two entities sharing a name, or a name that is a substring of another word). lcg already stores the exact answers: `MENTIONS` links from episodes to entities, and edge provenance (`episodes`, `episode_source_descriptions`, `belief`). One read can return them without any heuristic.

Existing building blocks:

- `knowledge_resolve_entity` maps a name to an entity.
- `knowledge_get_episodes` with `entity_uuid` (#1033) lists every episode that mentions an entity, newest first, paged.
- Entity mention caps with `mention_count` / `mentions_truncated` (#1033).
- `knowledge_list_relationships` with `endpoint_uuid` (#1034) and `knowledge_get_entity_neighbors` with paging and `fields` (#1033, #1034).
- Edge provenance fields and `belief`; `support` and `corroboration` come from `knowledge_find_relationships`.
- The reply-size guard with `truncated` (#1034).
- ADR-0820: no LLM call on the read path.

#841 is the reporter-facing record. A later request, #846 (a one-call budgeted context tool), will want to sit on top of this read. This issue designs for that without building it.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Get an entity's context in one call by UUID (Priority: P1)

A client that already holds an entity UUID (from a search or from an earlier reply) calls `knowledge_entity_context` once and receives the entity, its newest mentioning-episode excerpts, its top facts and its neighbours. It replaces the multi-call recipe above.

**Why this priority**: This is the core value: one exact, LLM-free read replacing a multi-call heuristic. Everything else extends it.

**Independent Test**: On a test graph where one entity has more mentions, facts and neighbours than the defaults, call with `entity_uuid` only and check the excerpts, facts, neighbours, counts and `truncated` flags against the graph.

**Acceptance Scenarios**:

1. **Given** an entity mentioned by more than 10 live episodes, **When** the caller omits `max_excerpts`, **Then** `excerpts` holds exactly the 10 newest live mentioning episodes, each with `episode_uuid`, `source_file`, `source_description`, `created_at`, `valid_at` and `text`, and the excerpt list's count and `truncated: true` report that more exist.
2. **Given** an entity with more than 20 edges, **When** the caller omits `max_facts`, **Then** `facts` holds 20 edges in the documented order, each with its own `episodes`, `episode_source_descriptions` and `belief`, and no endpoint mentions.
3. **Given** several of those facts link the entity to the same other entity (different relation types), **When** the reply is built, **Then** that other entity appears once in `neighbors`, carrying every relation type that links it to the focus entity.
4. **Given** a list was cut, **When** the caller reads the reply, **Then** a `next` hint names the paged read that continues that list: `knowledge_get_episodes` with `entity_uuid` for excerpts, `knowledge_list_relationships` with `endpoint_uuid` for facts.
5. **Given** the entity has more mentions than the per-entity mention cap, **When** the reply is built, **Then** `entity` carries the capped mentions with `mention_count` and `mentions_truncated`, as other entity reads do.

---

### User Story 2 - Resolve by name (Priority: P1)

A client has only a concept name (and optionally a kind). It passes `name` (plus optional `kind`) and gets the same context, with the name resolved exactly as `knowledge_resolve_entity` resolves it.

**Why this priority**: The motivating client starts from a name, not a UUID; without this the call still needs a separate lookup.

**Independent Test**: Call with a `name` that `knowledge_resolve_entity` resolves and check the result is identical to the `entity_uuid` call for that entity; call with an unknown name and check the reply.

**Acceptance Scenarios**:

1. **Given** a name that `knowledge_resolve_entity` resolves to entity E, **When** the caller passes that `name` (and `kind` if given), **Then** the reply is the context of E, the same as for `entity_uuid` = E.
2. **Given** a name that resolves to no entity, **When** the caller passes it, **Then** the reply is a successful result with `found: false`, not an error.
3. **Given** a caller passes neither `entity_uuid` nor `name`, **When** the call is made, **Then** it fails with the usual invalid-params error.
4. **Given** a caller passes `entity_uuid` for an entity that does not exist, **When** the call is made, **Then** the reply is `found: false`, consistent with an unresolved name.

---

### User Story 3 - Time and belief consistency (Priority: P2)

A client reads context "as of" a past instant, or with the belief settings it uses for other edge reads, and gets results consistent with those reads: superseded episodes and not-believed edges are excluded or marked the way existing reads do.

**Why this priority**: A new read that disagrees with `knowledge_find_relationships` and `knowledge_get_episodes` on what is live or believed would erode trust; it is needed for correctness but sits on top of the basic read.

**Independent Test**: Build a graph with a superseded episode and an edge below the belief threshold; compare the reply with and without `as_of` and the belief params against the existing reads.

**Acceptance Scenarios**:

1. **Given** a mentioning episode that has been superseded, **When** the context is read, **Then** that episode is not among the excerpts (same liveness rule as `knowledge_get_episodes` with `entity_uuid`).
2. **Given** an edge that is not believed under the supplied belief params, **When** the context is read, **Then** it is excluded or marked exactly as the existing edge reads treat it.
3. **Given** `as_of` is set to a past instant, **When** the context is read, **Then** facts and excerpts reflect the graph as of that instant, consistently with other reads that accept `as_of`.

---

### User Story 4 - Bounded replies (Priority: P2)

A client calls with large limits, or against a small reply-size ceiling, and always gets a valid reply: lists are cut at item boundaries with `truncated` set, never an error, and never above the ceiling.

**Why this priority**: The reply combines several lists and could be large; the guard keeps it safe for clients and MCP transports.

**Independent Test**: Configure a low reply-size ceiling, call on a large entity, check the reply size and the `truncated` flags.

**Acceptance Scenarios**:

1. **Given** a reply-size ceiling lower than the full reply, **When** the context is read, **Then** the reply is within the ceiling, each list is cut at an item boundary, and the affected lists carry `truncated: true` and a `next` hint.
2. **Given** a `max_*` value above its documented maximum, **When** the call is made, **Then** the value is clamped to the documented maximum (or rejected as invalid params, whichever the other paged reads do), never silently unbounded.
3. **Given** an entity with 10 mentions and an entity with 10,000 mentions otherwise identical in facts and neighbours, **When** each is read, **Then** the number of queries issued is the same.

---

### User Story 5 - Discoverable by integrators and MCP clients (Priority: P2)

An integrator can find the capability by feature string, read its params and result schemas, call it as an MCP tool, and follow documentation that replaces the old multi-call recipe.

**Why this priority**: Without schemas, capability advertisement, MCP exposure and docs the method is not usable by its intended audience.

**Independent Test**: Run the contract and method-table tests; list MCP tools; check the capabilities reply and docs.

**Acceptance Scenarios**:

1. **Given** a running service, **When** a client asks for capabilities, **Then** a feature string (for example `entity_context`) is advertised.
2. **Given** the MCP-over-stdio transport with a read-scope token, **When** tools are listed, **Then** `knowledge_entity_context` is present in the read bucket.
3. **Given** the published contract, **When** contract tests run, **Then** params and result schemas for the method exist and match the handler.
4. **Given** the integrator guide, **When** a developer looks for how to gather context for one concept, **Then** it points to `knowledge_entity_context` instead of the multi-call recipe.

---

### Edge Cases

- Entity exists but has no live mentioning episodes, no edges, or both: the reply is a normal success with empty lists, zero counts and `truncated: false`.
- An episode has no known mention offset for the entity: `text` is the episode's leading text, truncated to `excerpt_chars`.
- An episode is shorter than `excerpt_chars`: `text` is the whole episode text.
- An edge's other endpoint is the entity itself (self-loop): it is a fact but the entity is not listed as its own neighbour.
- An edge's other endpoint is itself superseded or not visible under `group_ids`: the fact/neighbour handling follows the existing edge-read rules for hidden endpoints.
- Multiple relation types, and both directions, between the same pair: one neighbour, all relation types listed.
- `group_ids` limits the groups consulted; the focus entity outside those groups yields `found: false`.
- `max_*` of 0: returns an empty list for that section with correct count and `truncated` set according to whether anything exists.
- `name` matches ambiguously: resolution follows `knowledge_resolve_entity`'s rule exactly, whatever it is.
- Both `entity_uuid` and `name` supplied: behaviour must be deterministic and documented (see Assumptions).
- Cut by the reply-size guard in the middle of a list: the cut is at an item boundary; counts still report the true totals.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: The service MUST provide a read-scope method `knowledge_entity_context` that returns, for one entity, the entity, a list of excerpts, a list of facts and a list of neighbours in a single call.
- **FR-002**: The method MUST accept either `entity_uuid`, or `name` with an optional `kind`; `name` resolution MUST behave exactly as `knowledge_resolve_entity`.
- **FR-003**: When the entity cannot be found (unresolved name or unknown UUID), the method MUST return a successful reply with `found: false` and not an error.
- **FR-004**: The method MUST accept `group_ids`, `max_excerpts` (default 10), `max_facts` (default 20), `max_neighbors` (default 20) and `excerpt_chars`, each limit with a documented maximum and `excerpt_chars` with a documented default and maximum.
- **FR-005**: The method MUST accept `as_of` and the belief params that existing edge reads accept, and apply them consistently with those reads.
- **FR-006**: `entity` MUST be the focus entity with capped mentions, `mention_count` and `mentions_truncated`, as other entity reads return them.
- **FR-007**: `excerpts` MUST be exactly the newest `max_excerpts` live episodes that mention the entity (same set and order as `knowledge_get_episodes` with `entity_uuid`), each as `{episode_uuid, source_file, source_description, created_at, valid_at, text}`. Superseded episodes MUST NOT appear.
- **FR-008**: Each excerpt's `text` MUST be at most `excerpt_chars` characters and MUST be the passage around the entity's mention when a mention offset is known, or the episode's leading text otherwise. The spec of which is chosen, and why, MUST be documented in the ADR/docs.
- **FR-009**: `facts` MUST be at most `max_facts` of the entity's edges in either direction, ordered by a documented, deterministic ranking that reuses existing scoring (belief, support, corroboration, recency). Each fact MUST carry its own provenance (`episodes`, `episode_source_descriptions`, `belief`) and MUST NOT include endpoint mentions.
- **FR-010**: Edges that are not believed or are superseded MUST be excluded or marked consistently with the existing belief params and `as_of`.
- **FR-011**: `neighbors` MUST be the distinct entities at the other end of the returned facts, at most `max_neighbors`, with no duplicates, each with capped mentions (with `mention_count`/`mentions_truncated`) and the set of relation types linking it to the focus entity.
- **FR-012**: The reply MUST report, for each of excerpts, facts and neighbours, the total count available and a `truncated` flag that is true exactly when the list holds fewer items than exist.
- **FR-013**: For each truncated list, the reply MUST include a `next` hint naming the existing paged read that continues it: `knowledge_get_episodes` with `entity_uuid` for excerpts, and `knowledge_list_relationships` with `endpoint_uuid` for facts (and the equivalent for neighbours, as Plan decides).
- **FR-014**: The reply MUST fit the existing reply-size guard. When the full reply would exceed the ceiling, lists MUST be cut at item boundaries with their `truncated` flags set; the method MUST NOT fail because of size.
- **FR-015**: The number of database queries per call MUST be bounded and independent of the entity's mention count; Plan MUST state the query count, and a test or PR measurement MUST show it is constant in mention count.
- **FR-016**: The method MUST NOT call an LLM, embedding model or any external service on its path (ADR-0820), and MUST NOT change storage, the WAL or require a migration.
- **FR-017**: Ranking and selection MUST reuse existing scoring and queries; no new retrieval tuning is introduced.
- **FR-018**: The method MUST be additive: no existing method's params, results or behaviour changes.
- **FR-019**: The method MUST be advertised by a capabilities feature string (for example `entity_context`).
- **FR-020**: The method MUST have a row in the method table, published params and result schemas (and any mirror the contract requires) per ADR-0852 and ADR-0937, and the contract tests MUST pass.
- **FR-021**: The method MUST be exposed as an MCP tool in the read scope, with the registry counts updated.
- **FR-022**: `ipc-mcp-reference` MUST document the method; `integrator-guide` MUST replace the multi-call caller-side synthesis recipe with this call.
- **FR-023**: A changelog fragment `changelog.d/1041-<slug>.md` MUST be added; `CHANGELOG.md` MUST NOT be edited.
- **FR-024**: An ADR named `docs/adr/1041-<slug>.md` MUST record the decisions (excerpt selection, fact ordering, query composition, size-guard behaviour) and sketch how #846 would sit on top of this read without committing to it.
- **FR-025**: The design MUST leave room for #846: result sections and per-list counts/`truncated`/`next` MUST be composable into a budgeted multi-source tool without changing this method's contract.

### Key Entities *(if applicable)*

- **Focus entity**: The entity the context is about, with capped mentions, `mention_count` and `mentions_truncated`.
- **Excerpt**: A live episode mentioning the focus entity, with identifiers, source information, timestamps and a bounded `text` passage.
- **Fact**: An edge incident to the focus entity (either direction) with its own provenance and belief, without endpoint mentions.
- **Neighbour**: A distinct entity at the other end of one or more returned facts, with capped mentions and the relation types linking it to the focus entity.
- **Continuation hint (`next`)**: A pointer naming the existing paged read and its arguments that continues a truncated list.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: A client replaces the multi-call recipe (entity search, 500-episode scan, substring attribution, per-seed neighbour calls) with a single `knowledge_entity_context` call.
- **SC-002**: On a test graph where an entity exceeds every default limit, the reply contains exactly the newest `max_excerpts` live mentioning episodes, `max_facts` edges in the documented order, duplicate-free neighbours, and counts and `truncated` flags that match the graph in 100% of checked cases.
- **SC-003**: Excerpt attribution has no false positives from name ambiguity: every returned excerpt is an episode with a stored mention of the focus entity, and none are included by text match.
- **SC-004**: `name` resolution yields the same entity as `knowledge_resolve_entity` for every tested name, and an unknown name yields `found: false` with no error.
- **SC-005**: Superseded episodes never appear, and edge inclusion/marking under belief params and `as_of` matches the existing edge reads on the same graph.
- **SC-006**: With a reply-size ceiling lower than the full reply, the serialized reply is at or below the ceiling, no list is cut mid-item, and every cut list is flagged `truncated`.
- **SC-007**: The count of queries per call is identical for an entity with few mentions and one with many, shown in a test or measured in the PR.
- **SC-008**: The method, its schemas, capability string, MCP tool, docs, ADR and changelog fragment are all present; contract tests, the full suite and e2e jobs pass.

## Assumptions

- If both `entity_uuid` and `name` are supplied, `entity_uuid` takes precedence and `name`/`kind` are ignored (deterministic and documented); Plan may instead reject the combination if existing methods do.
- Over-limit `max_*` values are handled the way existing paged reads handle them (clamp or invalid params); Plan follows the existing convention.
- "Live" episodes means the same liveness rule as `knowledge_get_episodes` with `entity_uuid`; excerpts reuse that query's ordering (newest first).
- Which passage `text` carries (around the mention when an offset is known, otherwise the leading text) is a Plan decision; the spec only requires it to be bounded by `excerpt_chars`, deterministic and documented.
- The default and maximum of `excerpt_chars`, and the maximum for each `max_*`, are chosen in Plan and documented.
- The fact ordering is chosen in Plan (belief, then support, then recency is the suggested starting point), reuses existing scoring, and is documented.
- The method ships in the read scope in the MCP bucket table; the MCP count tests are updated accordingly.
- Entity mention caps follow the existing #1033 cap and are not re-tuned here.

## Out of Scope *(optional)*

- #846's budgeted multi-source tool (passages, community pages, character budget).
- Any LLM summarisation or synthesis on the read path.
- New storage, WAL, migration, or schema changes.
- New retrieval scoring or tuning.
- Changes to existing methods' params, results or behaviour.

## Source References *(optional)*

- Issues: #841 (community request), #846 (budgeted context tool), #857, #860, #854, #1033, #1034
- ADRs: ADR-0820 (no LLM on the read path), ADR-0667, ADR-0852 and ADR-0937 (published schemas and method table)
- Code areas: `crates/core/src/handlers.rs`, `crates/core/src/db.rs`, `crates/core/src/methods.rs`, `crates/service/src/mcp/tools.rs`
- Docs: `docs/ipc-mcp-reference.md`, `docs/integrator-guide.md`
