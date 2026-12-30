# Feature Specification: Cursor paging and a response-size guard on every read that returns edges or entities

**Feature Branch**: `fabrik/issue-1034`
**Created**: 2026-12-04
**Status**: Specified
**Input**: User description (issue #1034, verbatim):

> Implements community request #1023, and absorbs #691 (`knowledge_list_relationships` paging, projection and filters), which closes in its favour. #1023 and #691 are the reporter-facing records; this is the spec. It is blocked by the #1022 implementation issue, which removes most of the reply size and adds `fields` projection. This issue makes the rest bounded.
>
> ## Problem
>
> Apart from `knowledge_get_episodes` and `knowledge_list_entities` (ADR-0667), reads that return edges or entities have no cursor and no size ceiling. A caller that needs many results gets them in one JSON-RPC line, however large: a hub's neighbors, or a full `knowledge_list_relationships` walk (#691 measured about 20 MB for 15.3k edges). Neither side gets an error. The only existing guard is on incoming requests (`request_too_large` in `crates/service/src/connection.rs`).
>
> ## Change
>
> 1. **Cursor paging** on `knowledge_list_relationships`, `knowledge_get_edges_by_group`, `knowledge_get_nodes_by_group`, `knowledge_get_entity_neighbors`, `knowledge_walk`, `knowledge_find_relationships` and `knowledge_find_entities`, in the ADR-0667 shape:
>    - `cursor: ""` starts; follow `next_cursor` until `null`;
>    - a malformed cursor, or one from another method or another set of params, is an invalid-params error;
>    - list reads order by `created_at` then `uuid`;
>    - ranked search uses a stable rank with ties broken by `uuid`, and pages within the ranked result set. Plan states how stability is kept across pages, for example a snapshot of the ranked uuids encoded in the cursor, or re-ranking with a bound;
>    - for **neighbors**, the edges page, not only the nodes: a hub's first page and then "more", with a fixed page size.
> 2. **#691's filters on `knowledge_list_relationships`:**
>    - `relation_types` (exact match);
>    - `source_uuid`, `target_uuid` and `endpoint_uuid` (either side);
>    - `source_kind` and `target_kind`;
>    - optionally `valid_at` / `invalid_at` bounds.
>    - All of them compose with paging and `fields`.
> 3. **A response-size guard on every read.**
>    - A configurable byte ceiling (env var, documented in `docs/configuration.md`, with a sensible default such as 16 MiB that Plan justifies) and optionally a row ceiling.
>    - A pageable read that would exceed it is cut at an item boundary and returned with `truncated: true` and `next_cursor`.
>    - A read that can't be paged fails with a distinct error, `response_too_large`, naming the limit, alongside the existing `request_too_large`. It never emits the oversized line.
>    - The guard applies on the socket and on the MCP surface.
> 4. **Report the limits** (byte ceiling, row ceiling, default and maximum page sizes) in `knowledge_capabilities`, with a feature string (for example `read_paging`).
> 5. **Schemas, docs, MCP:** published params and result schemas (ADR-0852, ADR-0937), `docs/ipc-mcp-reference.md`, `docs/integrator-guide.md` (how a host walks a group), the MCP tool descriptions, and a changelog fragment. An ADR amends or extends ADR-0667.
>
> ## Constraints
>
> - Additive where possible. With no `cursor` passed, a read keeps today's result except that the size guard may now truncate it with `truncated: true`. Say in the changelog that this is the one behavioural change.
> - Reads only: no storage, WAL or migration change.
> - Paging must not load the whole result set to slice it when the storage layer can limit. State per read what it does.
>
> ## Acceptance criteria
>
> 1. For each listed read, paging to the end over a test graph yields every item exactly once (no duplicates, no gaps), including while other connections read concurrently.
> 2. A full `knowledge_list_relationships` walk with `fields` yields exactly `relationship_count` edges (#691's acceptance). The filters return only matching edges and compose with paging.
> 3. With the ceiling set low in a test, no reply from any read exceeds it. Each read either truncates with a cursor or fails with `response_too_large`, and a test enumerates the reads.
> 4. A hub entity's neighbors and edges can be fetched in pages of a fixed size.
> 5. A malformed or mismatched cursor gives invalid-params on every paged read.
> 6. The capabilities report the limits. The schemas, docs and MCP descriptions are updated, and the contract tests pass. Full suite and e2e jobs pass.
>
> ## References
>
> #1023, #691, #1022 and its implementation issue; ADR-0667 (`crates/core/src/read_page.rs`), ADR-0852, ADR-0937; `crates/core/src/handlers.rs`, `crates/core/src/db.rs`, `crates/service/src/connection.rs` (`request_too_large`), `crates/service/src/mcp/tools.rs`.

## Background

Today the only reads with a cursor and a bounded page are `knowledge_get_episodes` and `knowledge_list_entities` (ADR-0667, keyset cursor, `next_cursor` emitted only when the request carried `cursor`, `fields` or `name_prefix`). Every other read that returns edges or entities emits its whole result as a single newline-delimited JSON-RPC line, however large. Reporter #691 measured a full `knowledge_list_relationships` walk at about 20 MB for 15.3k edges, and #1023 reports the same for a hub's neighbors. Neither the server nor the client gets an error; a large reply can exceed a host's tool-result or line-buffer limits and fail on the receiving side, far from the cause. The only size guard that exists protects the server from large *requests* (`LCG_REQUEST_MAX_BYTES`, error `request_too_large`, `-32005`, ADR-0293); there is nothing symmetrical for *replies*.

The blocking issue #1033 (implements #1022: endpoint mentions opt-in, capped entity mentions, `fields` projection) is closed, so the reply-size reduction and the projection this work builds on are in place. This issue makes whatever remains bounded, gives hosts a way to walk a whole group or a hub in fixed-size pages, and absorbs #691's filters on `knowledge_list_relationships`, so #691 closes in its favour.

Prior art in this repository: ADR-0667 fixes the cursor shape (hex-encoded JSON with a shape hash that rejects a cursor replayed against a different query, keyset ordering with a `uuid` tiebreaker, `limit + 1` fetch to decide the last page). ADR-0852 and ADR-0937 require published params and result schemas for every method. `LCG_REQUEST_MAX_BYTES` and `LCG_DOCUMENT_MAX_BYTES` set the grammar and documentation pattern for byte-limit environment variables.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Walk every edge in a group in bounded pages (Priority: P1)

A host (or a script such as #691's reporter's) needs every relationship in a group. It calls `knowledge_list_relationships` with `cursor: ""` and a `fields` projection, then follows `next_cursor` until it is `null`. Each reply is small and bounded, and across the walk it receives each edge exactly once.

**Why this priority**: This is the headline failure in both community reports (#691: ~20 MB for 15.3k edges) and the clearest acceptance test.

**Independent Test**: Build a test graph with several thousand edges, walk `knowledge_list_relationships` with a small page size and `fields`, and compare the collected uuids with `relationship_count` from `knowledge_status`.

**Acceptance Scenarios**:

1. **Given** a graph with N edges, **When** the host pages `knowledge_list_relationships` to the end, **Then** it receives exactly N distinct edges, ordered by `created_at` then `uuid`, with no duplicates and no gaps.
2. **Given** another connection is reading the graph at the same time, **When** the walk runs, **Then** the walk is unaffected and still yields every edge exactly once.
3. **Given** the same walk with `fields` set, **When** each page is returned, **Then** only the requested fields appear and paging membership and order are identical to the walk without `fields`.

---

### User Story 2 - Filter the relationship list and page the filtered set (Priority: P1)

A caller wants only some edges: a given relation type, those touching a given entity, those between entities of given kinds, or those valid at a given time. It passes the filters and pages through the matching edges.

**Why this priority**: #691 asks for filters so clients do not have to download and discard the whole edge set; filters are what make a bounded walk useful.

**Independent Test**: On a graph containing a mix of relation types, endpoints and kinds, run each filter alone and in combination, with and without paging and `fields`, and check that every returned edge matches and every matching edge is returned.

**Acceptance Scenarios**:

1. **Given** edges of several relation types, **When** the caller passes `relation_types: ["X"]`, **Then** only edges whose type is exactly `X` are returned.
2. **Given** an entity E, **When** the caller passes `endpoint_uuid: E`, **Then** every edge with E as source or target, and no other, is returned; `source_uuid` and `target_uuid` restrict to one side.
3. **Given** `source_kind` and/or `target_kind`, **When** the caller lists, **Then** only edges whose source and/or target entity has that kind are returned.
4. **Given** `valid_at` / `invalid_at` bounds, **When** the caller lists, **Then** only edges whose validity interval satisfies the bounds are returned.
5. **Given** any combination of filters, **When** the caller pages with a cursor and `fields`, **Then** the pages together contain exactly the matching edges, once each.

---

### User Story 3 - Fetch a hub's neighbors and edges in fixed-size pages (Priority: P1)

An agent inspecting a hub entity with thousands of connections asks `knowledge_get_entity_neighbors` for the first page of edges (and the nodes they reach), then asks for "more" until done, with a fixed page size.

**Why this priority**: #1023's motivating case; a hub is the easiest way to produce an oversized reply, and today it cannot be bounded by the caller.

**Independent Test**: Create a hub with a few hundred edges, page its neighbors at a fixed size, and verify every edge appears exactly once and each page has at most the page size of edges.

**Acceptance Scenarios**:

1. **Given** a hub with E edges, **When** the caller pages neighbors with page size P, **Then** each page holds at most P edges (the last holds the remainder) and the pages together cover all E edges exactly once.
2. **Given** a neighbors page, **When** it is returned, **Then** it carries the edges of that page and the nodes those edges reach, not only a node list.

---

### User Story 4 - Page group reads, graph walks and ranked searches (Priority: P2)

A host reading a whole group (`knowledge_get_edges_by_group`, `knowledge_get_nodes_by_group`), expanding from an entity (`knowledge_walk`), or running a search (`knowledge_find_relationships`, `knowledge_find_entities`) can page the result with the same cursor protocol.

**Why this priority**: Completes the paging surface the issue lists. The list reads are mechanically similar to User Story 1; ranked search and walk are harder (stability across pages) but less often walked to the end.

**Independent Test**: For each of the five reads, page to the end over a test graph and compare with the unpaged full result set.

**Acceptance Scenarios**:

1. **Given** a group, **When** the caller pages `knowledge_get_edges_by_group` or `knowledge_get_nodes_by_group` to the end, **Then** every edge or node of the group is returned exactly once, ordered by `created_at` then `uuid`.
2. **Given** a ranked search, **When** the caller pages to the end, **Then** every hit of the ranked result set appears exactly once, in a stable rank order with ties broken by `uuid`, even if the underlying graph receives writes between pages.
3. **Given** a `knowledge_walk`, **When** the caller pages it, **Then** the pages together cover the walk's result exactly once in a deterministic order.

---

### User Story 5 - Replies can never exceed a configured size (Priority: P1)

An operator sets a byte ceiling for replies (or relies on the default). No read, on the socket or over MCP, ever emits a line larger than the ceiling. A pageable read that would exceed it is cut at an item boundary and says so; a read that cannot be paged fails with a clear, distinct error.

**Why this priority**: This is the guard the title promises and the safety net for callers that do not page; without it the size problem recurs for any new or unpaged read.

**Independent Test**: Start the service with a very low ceiling and call every read method against a graph that would exceed it; assert no reply line is longer than the ceiling and that each read is either truncated with `truncated: true` plus `next_cursor`, or fails with `response_too_large`.

**Acceptance Scenarios**:

1. **Given** a pageable read whose result would exceed the ceiling, **When** it is called (with or without `cursor`), **Then** the reply is cut at an item boundary, carries `truncated: true` and a `next_cursor`, and following the cursor continues exactly where the cut was made.
2. **Given** a read that cannot be paged and whose result would exceed the ceiling, **When** it is called, **Then** it fails with error reason `response_too_large` naming the limit and the variable that sets it, and no oversized line is emitted.
3. **Given** the same limit, **When** the call arrives over `--mcp-stdio`, **Then** the same guard applies.
4. **Given** a single item larger than the ceiling on its own, **When** it is the next item to emit, **Then** the call fails with `response_too_large` rather than returning an empty page that never advances.

---

### User Story 6 - Discover the limits (Priority: P2)

A host asks `knowledge_capabilities` and learns whether the server pages reads and what the limits are (byte ceiling, row ceiling if any, default and maximum page sizes), so it can size its requests without trial and error.

**Why this priority**: Without it the limits are discoverable only by hitting them; hosts and old servers are told apart by the feature registry (ADR-0854).

**Independent Test**: Call `knowledge_capabilities` and check the new feature string and limits against the configured values; start with a different ceiling and check the reported value changes.

**Acceptance Scenarios**:

1. **Given** a server with this feature, **When** `knowledge_capabilities` is called, **Then** `features` contains the paging feature string and the limits are reported with the values actually in force.
2. **Given** a non-default ceiling configured through the environment, **When** `knowledge_capabilities` is called, **Then** the reported byte ceiling equals it.

---

### User Story 7 - Bad cursors are rejected, not guessed at (Priority: P2)

A caller that passes a cursor that is malformed, from a different method, or from a call with different filter or scope params gets an invalid-params error rather than silently paging a different result set.

**Why this priority**: Safety property that makes the paging protocol trustworthy; mirrors ADR-0667's shape-hash behaviour.

**Independent Test**: For every paged read, send garbage, a cursor minted by a different paged read, and a cursor minted by the same read with different params; assert invalid-params each time.

**Acceptance Scenarios**:

1. **Given** each paged read, **When** `cursor` is not a valid cursor, **Then** the reply is an invalid-params error.
2. **Given** a cursor minted by read A, **When** it is sent to read B, **Then** the reply is an invalid-params error.
3. **Given** a cursor minted with certain filters or group scope, **When** it is replayed with different filters or scope, **Then** the reply is an invalid-params error. Changing only `fields` does not invalidate a cursor.

---

### User Story 8 - Documented for integrators and contract-checked (Priority: P2)

An integrator reads the reference, integrator guide and MCP tool descriptions and can implement a complete group walk, handle `truncated` and `response_too_large`, and rely on published schemas.

**Why this priority**: Required by the issue and by the repository's contract rules; a feature that hosts cannot discover does not fix the community report.

**Independent Test**: The existing contract tests (method table, contract completeness, schema drift, MCP tool registry counts) pass with the updated schemas; docs name every new parameter, field and error.

**Acceptance Scenarios**:

1. **Given** the new params and result fields, **When** the contract tests run, **Then** they pass.
2. **Given** the docs, **When** read, **Then** they cover the paging protocol, filters, the ceiling variable, `truncated`, `response_too_large`, and the walk recipe.

---

### Edge Cases

- A page boundary falls between rows with equal `created_at`: the `uuid` tiebreaker keeps order total and no row is skipped or repeated.
- Rows are inserted or deleted between pages: no error; deleted items simply do not appear, and items present for the whole walk appear exactly once.
- A cursor is replayed after the result set is exhausted: returns an empty page with `next_cursor: null`, not an error.
- A ranked search whose rank changes between pages because of concurrent writes: the walk still yields each hit of the originally ranked set at most once, in the originally ranked order.
- A request with no `cursor` whose result exceeds the ceiling: it is truncated with `truncated: true` and `next_cursor`, so the caller can continue (this is the one behavioural change for existing callers).
- A caller-supplied page size above the maximum: clamped to the maximum or rejected with invalid-params; behaviour is stated in the docs and reported in capabilities.
- A caller-supplied page size of zero or negative: invalid-params.
- A single item whose serialized size exceeds the ceiling: `response_too_large`, never an empty non-advancing page.
- Filters that match nothing: empty page, `next_cursor: null`.
- `source_uuid`, `target_uuid` and `endpoint_uuid` given together: they combine as a conjunction (all must hold).
- `valid_at` / `invalid_at` with an unparseable timestamp: invalid-params.
- A degraded-mode or write-policy-blocked server: existing refusals are unchanged; the guard adds no new availability dependency.
- The ceiling is applied to the final serialized reply line, including the JSON-RPC envelope, so `truncated` and `next_cursor` fit within it.
- A read whose result is a single value or small fixed-size object (status, capabilities) is never truncated; the guard is a no-op below the ceiling.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: `knowledge_list_relationships`, `knowledge_get_edges_by_group`, `knowledge_get_nodes_by_group`, `knowledge_get_entity_neighbors`, `knowledge_walk`, `knowledge_find_relationships` and `knowledge_find_entities` MUST each accept `cursor` (empty string starts a walk) and return `next_cursor` (`null` when exhausted), in the shape of ADR-0667.
- **FR-002**: A cursor that is malformed, was minted by a different method, or was minted for a different set of membership- or order-affecting params (group scope, filters, query) MUST be rejected with an invalid-params error on every paged read. A change to `fields` alone MUST NOT invalidate a cursor.
- **FR-003**: List reads (`knowledge_list_relationships`, `knowledge_get_edges_by_group`, `knowledge_get_nodes_by_group`) MUST order results by `created_at` then `uuid`, so paging over equal timestamps is deterministic.
- **FR-004**: Ranked searches (`knowledge_find_relationships`, `knowledge_find_entities`) MUST page within a stable ranked result set, with rank ties broken by `uuid`, such that paging to the end yields each hit of that set exactly once even when the graph changes between pages. The plan MUST state how stability is kept.
- **FR-005**: `knowledge_get_entity_neighbors` MUST page the edges (not only the nodes) with a fixed page size, returning for each page the edges and the nodes they reach.
- **FR-006**: `knowledge_walk` MUST be pageable over its result in a deterministic order, with a cursor that is valid only for the same walk params.
- **FR-007**: `knowledge_list_relationships` MUST accept the filters `relation_types` (exact match on relation type), `source_uuid`, `target_uuid`, `endpoint_uuid` (either side), `source_kind` and `target_kind`, and optional `valid_at` / `invalid_at` bounds.
- **FR-008**: All filters in FR-007 MUST compose with each other, with `cursor` and with `fields`, and a walk of any filter set MUST return exactly the matching edges, once each.
- **FR-009**: A full `knowledge_list_relationships` walk with `fields` over all groups MUST yield exactly `relationship_count` edges as reported by `knowledge_status`.
- **FR-010**: Page size MUST be controllable by the caller within a documented default and maximum, with invalid values rejected as invalid-params.
- **FR-011**: A configurable reply-size byte ceiling MUST exist, set by an environment variable documented in `docs/configuration.md`, with a documented default (16 MiB unless the plan justifies another value) and the same value grammar and startup validation conventions as the existing byte-limit variables. An optional row ceiling MAY exist on the same terms.
- **FR-012**: The ceiling MUST apply to every read method, on both the socket / named-pipe transport and `--mcp-stdio`, measured on the serialized reply.
- **FR-013**: A pageable read whose reply would exceed the ceiling MUST be cut at an item boundary and returned with `truncated: true` and a `next_cursor` that continues from the cut. This applies with or without a request `cursor`.
- **FR-014**: A read that cannot be paged and whose reply would exceed the ceiling MUST fail with a distinct error whose reason is `response_too_large`, naming the limit and the variable that sets it, alongside the existing `request_too_large`. The oversized reply MUST never be written.
- **FR-015**: When one item alone exceeds the ceiling, the read MUST fail with `response_too_large` rather than return an empty page that cannot advance.
- **FR-016**: `knowledge_capabilities` MUST report the byte ceiling, the row ceiling (when one exists), and the default and maximum page sizes, and MUST list a feature string (for example `read_paging`) in `features`.
- **FR-017**: With no `cursor` passed and a result under the ceiling, every read MUST return the same result as today. The size guard truncating an over-ceiling reply is the sole intended behavioural change for existing callers and MUST be called out in the changelog fragment.
- **FR-018**: The change MUST be read-only: no storage, WAL or migration change.
- **FR-019**: Paging MUST NOT load an entire result set to slice it where the storage layer can limit; for each paged read the design records whether it pushes the limit into storage or must materialize (and why).
- **FR-020**: Published params schemas and result schemas for every changed method, the method table, MCP tool descriptions and the tool registry counts MUST be updated so the contract tests pass (ADR-0852, ADR-0937).
- **FR-021**: `docs/ipc-mcp-reference.md`, `docs/integrator-guide.md` (including how a host walks a group and handles `truncated` and `response_too_large`) and `docs/configuration.md` MUST be updated, and a changelog fragment added under `changelog.d/`.
- **FR-022**: A new ADR named by the issue number MUST amend or extend ADR-0667 and record the cursor design for ranked reads and the ceiling default's justification.
- **FR-023**: A test MUST enumerate every read method and assert, with the ceiling set low, that no reply exceeds it, each read either truncating with a cursor or failing with `response_too_large`.

### Key Entities *(if applicable)*

- **Read cursor**: Opaque token minted by a paged read; binds to the method and to the membership/order-affecting params; carries the resume position (keyset position, or a ranked-set snapshot or bound for searches).
- **Reply-size ceiling**: Server-wide limit on the serialized size of any read reply; reported in `knowledge_capabilities`.
- **Page**: A bounded slice of a result set with `count`, `next_cursor` and, when cut by the ceiling, `truncated: true`.
- **Relationship filter set**: The `relation_types`, endpoint, kind and validity filters accepted by `knowledge_list_relationships`.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: For each of the seven listed reads, paging to the end over a test graph returns every item exactly once (zero duplicates, zero gaps), including while other connections read concurrently.
- **SC-002**: A full `knowledge_list_relationships` walk with `fields` returns exactly `relationship_count` edges; each filter returns only matching edges and returns all of them, alone and combined with paging.
- **SC-003**: With the ceiling set low in a test, no reply line from any read exceeds it, on the socket and over MCP; every read is either truncated with a cursor or fails with `response_too_large`.
- **SC-004**: A hub entity's edges and neighbor nodes can be retrieved in pages of a fixed size, each page at most that size.
- **SC-005**: A malformed, wrong-method or changed-params cursor produces an invalid-params error on all seven paged reads.
- **SC-006**: `knowledge_capabilities` reports the limits in force and the paging feature string; the full test suite, contract tests and e2e jobs pass.
- **SC-007**: A calling that passes no `cursor` and gets a reply under the ceiling receives a byte-identical result to the previous release.

## Assumptions

- #1033 (implements #1022: `fields` projection, endpoint-mention opt-in, capped mentions) is closed and merged into `main`; `fields` projection exists on the reads that gain paging.
- "Invalid-params" means JSON-RPC `-32602`, as the issue states. ADR-0667 used `-32000` for its two existing paged reads because core then had no `-32602` path; core now has one (`_strict`, ADR-0937). Whether the existing two reads are aligned to `-32602` is a Plan decision, recorded in the ADR; the new paged reads use `-32602`.
- `response_too_large` is a new error alongside `request_too_large` (`-32005`); its code is chosen at Plan, and it is distinguishable by `error.data.reason`.
- The default ceiling is 16 MiB, matching `LCG_REQUEST_MAX_BYTES`'s default; Plan may justify a different value. Its variable name and grammar follow the existing byte-limit variables.
- The row ceiling is optional per the issue; the plan decides whether to include it. If included, it is reported in capabilities; if not, capabilities say so.
- As in ADR-0667, `next_cursor` is emitted only when the request carries `cursor` (for the seven new reads `fields` alone does not page; `get_episodes` and `list_entities` also page on `fields`), except that a size-guard truncation always emits `truncated: true` and `next_cursor` so the caller can continue.
- "Every read" in the guard means every read-scope method, including those not listed for paging; Plan enumerates them and assigns each to "pageable, truncate" or "not pageable, fail with `response_too_large`".
- Walk ordering is deterministic but its exact key is a Plan decision, since `knowledge_walk` results are produced by traversal.
- Only the keys that change membership or order (group scope, filters, query, kind) enter the cursor's shape check; `fields` does not (consistent with ADR-0667).

## Out of Scope *(optional)*

- Any storage, WAL, schema or migration change.
- New projection capabilities (delivered by #1033).
- Paging reads other than the seven listed (they are covered by the guard only: truncate if pageable, else `response_too_large`), unless the plan finds the guard cannot be met without it.
- Server-side streaming of replies in chunks.
- Client-side (host application) changes to use the new cursors.
- Changing the request-size guard (`LCG_REQUEST_MAX_BYTES`).

## Source References *(optional)*

- #1023 (community request), #691 (absorbed), #1022 / #1033 (reply reduction and `fields`)
- ADR-0667 (read-path paging cursor and projection), ADR-0293 (request line limit), ADR-0852, ADR-0937 (published schemas), ADR-0854 (capabilities and feature registry)
- `docs/configuration.md` (`LCG_REQUEST_MAX_BYTES`), `docs/ipc-mcp-reference.md`, `docs/integrator-guide.md`
