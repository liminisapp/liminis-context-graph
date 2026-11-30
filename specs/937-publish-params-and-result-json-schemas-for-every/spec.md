# Feature Specification: Publish params and result JSON Schemas for every JSON-RPC method

**Feature Branch**: `fabrik/issue-937`
**Created**: 2026-11-29
**Status**: Specified
**Input**: User description: "## Summary

Publish a JSON Schema for the params and result of every JSON-RPC method, not just the seven that ship today, so consumers can contract-test the whole API.

## Motivation
Liminis Notes vendors lcg's published response schemas and checks its TypeScript types against them (shadoworg/liminis-notes#1385). Only seven methods have schemas, so the check covers a small part of the surface Notes uses (about 42 methods).

An audit of Notes against v0.21.0 found about 20 latent mismatches in the uncovered methods. Nearly all would have failed a schema check:
- **Wrong field names:**
  - `mutations_replayed` vs `mutations_replayed_so_far` in rebuild/recover progress;
  - `expired_at`, which isn't serialized on `RelatesToEdge`.
- **Shape errors:** `corrections.aliases` written as objects instead of strings.
- **Ignored params:**
  - `offset` (lcg uses `cursor`);
  - `center_node_uuid`;
  - `group_ids` vs `group_id` on `knowledge_reprocess_entity_types`;
  - `corrections_file`;
  - `queryCypher` `params`.
- **Non-existent method:** `knowledge_recover_autonomous`. Its absence was masked by the degraded-mode guard returning `DbUnavailable` before dispatch.
- **Undocumented format:** `source_description` = `\"<source_file>:<chunk_id>\"`.

## Request
1. **Schemas:** generate request (params) and response schemas for every public method (e.g. derived from the Rust types with `schemars`), published with each release alongside the existing ones. Include progress-notification frames (`build_progress_fn` and the backfill progress).
2. **Unknown params:** reject them, or at least report them in a `warnings` field, instead of silently ignoring them. Make that strict mode opt-in if needed for compatibility.
3. **Method-not-found before the degraded guard:** in degraded mode, return `Method not found` for a method lcg doesn't have, rather than `DbUnavailable`. That means checking method existence before the guard.
4. **Document string formats:** document the `source_description` format and the zone-less timestamp format in the schemas, or switch timestamps to RFC 3339.

## Acceptance criteria
- Each release ships params and result schemas for every method in the dispatch table, and a test fails if a method lacks one.
- In degraded mode, an unknown method returns `Method not found`.
- An unknown param is reported, not silently dropped."

## Background

Since #852 (ADR-0852), lcg publishes one draft-07 JSON Schema per result for seven methods (`health_check`, `knowledge_status`, `knowledge_search_passages`, `knowledge_find_entities`, `knowledge_find_relationships`, `knowledge_process_chunk`, `knowledge_lint`). The files live under `contract/`, are generated from schema-only mirror types, are checked for drift in CI and are attached to each GitHub release. They describe only the `result`, not request params, streamed progress frames or errors.

The dispatch table has roughly 60 methods, and consumers such as Liminis Notes use about 42. For everything outside the seven, the only source of truth is the code. A consumer audit against v0.21.0 found about 20 latent mismatches, nearly all of which a schema check would have caught: wrong field names in progress frames and edges, wrongly shaped corrections payloads, and params that lcg silently ignores because they are misspelled or unsupported. Silent ignoring is the dangerous part: a client that sends `offset` instead of `cursor`, or `group_ids` instead of `group_id`, gets a successful response that does something other than what it asked for. A client that calls a method that does not exist (`knowledge_recover_autonomous`) gets `DbUnavailable` in degraded mode, so the missing method looks like a transient outage and the bug stays hidden until the service is healthy.

This issue closes those gaps: complete, machine-checkable params and result schemas for every method, a guarantee that new methods cannot be added without them, and run-time feedback when a client sends something lcg does not understand.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Contract-test the whole API from a release (Priority: P1)

A consumer maintainer (for example Liminis Notes) downloads the published schemas for a release and validates their client's request payloads and expected response shapes against them for every method they call, not just seven.

**Why this priority**: This is the core ask. Every other item makes the schemas trustworthy or helps clients while they use them.

**Independent Test**: Take a release's schema assets, and for each method in the dispatch table confirm a params schema and a result schema exist, are valid draft-07, and validate a real request/response pair captured from the running service.

**Acceptance Scenarios**:

1. **Given** a release, **When** a consumer lists its schema assets, **Then** every method in the dispatch table has a params schema and a result schema, fetchable by method name.
2. **Given** a real `knowledge_*` call and the response lcg returned, **When** both are validated against the published schemas, **Then** both pass.
3. **Given** a client payload using a wrong field name or shape (e.g. `corrections.aliases` as objects), **When** it is validated against the params schema, **Then** validation fails and names the offending path.
4. **Given** a developer adds a new method to the dispatch table without schemas, **When** CI runs, **Then** a test fails naming the method.

---

### User Story 2 - Streamed progress frames are described (Priority: P1)

A consumer that streams long operations with `_progress_token` validates each `{"type":"progress",...}` frame against a published schema, so field renames in progress payloads (e.g. `mutations_replayed` vs `mutations_replayed_so_far`) are caught by contract tests.

**Why this priority**: Progress frames were an explicit source of audited mismatches and are not covered by any result schema.

**Independent Test**: Run each progress-emitting method with a `_progress_token`, capture the frames, and validate each against the published progress schema for that method.

**Acceptance Scenarios**:

1. **Given** a method that streams progress (rebuild, recover, reprocess/backfill/canonicalize/reembed operations, document and chunk processing), **When** it is run with `_progress_token`, **Then** every emitted frame validates against that method's published progress schema.
2. **Given** a progress frame whose field is renamed, **When** validated, **Then** it fails.

---

### User Story 3 - Unknown params are reported instead of silently dropped (Priority: P1)

A client sends a request containing a param lcg does not recognise for that method (typo, wrong casing, an unsupported name such as `offset`). By default the call proceeds as today but the response carries a `warnings` entry naming each unrecognised param; a client may opt in to strict mode so the call is rejected with an invalid-params error and nothing is executed.

**Why this priority**: Direct acceptance criterion, and the silent-success failure mode hid many of the audited bugs.

**Independent Test**: Call a method with a valid request plus one extra param, once without and once with strict mode.

**Acceptance Scenarios**:

1. **Given** a request with an unknown param and no strict mode, **When** the method succeeds, **Then** the result is unchanged except for a `warnings` entry that names the unknown param and the method.
2. **Given** the same request with strict mode on, **When** it is sent, **Then** lcg returns an invalid-params error naming the unknown param(s), and no side effect (no DB write, WAL event, embedding or extraction) occurs.
3. **Given** a request containing only recognised params, **When** it is sent, **Then** no `warnings` entry is added and behaviour is byte-for-byte as before.
4. **Given** transport-level reserved keys (e.g. `_progress_token`), **When** present, **Then** they are not reported as unknown.
5. **Given** a method that already returns a `warnings` field, **When** an unknown param is also present, **Then** the new entries are merged with the existing ones, not overwriting them.

---

### User Story 4 - Unknown method is reported as such, even when degraded (Priority: P2)

A client calls a method lcg does not have while the service is in degraded mode. It gets `Method not found`, the same as when healthy, instead of `DbUnavailable`.

**Why this priority**: Small, but it prevents a nonexistent method from masquerading as an outage. It is independent of the schema work.

**Independent Test**: Start the service in degraded mode and call `knowledge_recover_autonomous`; then call a real DB-requiring method and confirm it still returns `DbUnavailable`.

**Acceptance Scenarios**:

1. **Given** degraded mode, **When** a method not in the dispatch table is called, **Then** the error is `Method not found: <name>`.
2. **Given** degraded mode, **When** an existing DB-requiring method is called, **Then** the error is still `DbUnavailable`.
3. **Given** degraded mode, **When** a degraded-exempt method is called, **Then** it behaves as before.
4. **Given** the attached/standalone MCP transport, **When** an unknown tool is called in degraded mode, **Then** it likewise reports the method as unknown rather than unavailable.

---

### User Story 5 - String and timestamp formats are documented in the schemas (Priority: P2)

A consumer reading the schemas can tell that `source_description` has the form `"<source_file>:<chunk_id>"` and exactly which timestamp format each timestamp field uses (including the zone-less form), without reading lcg's source.

**Why this priority**: Closes the last audited class of mismatch, but is documentation-only and depends on the schemas existing.

**Independent Test**: Inspect the published schemas for every field that carries a source description or timestamp and confirm each has a description (and pattern or format where applicable) stating the format; validate real values against the stated patterns.

**Acceptance Scenarios**:

1. **Given** a schema containing `source_description`, **When** read, **Then** its description states the `<source_file>:<chunk_id>` format.
2. **Given** a schema containing a timestamp field, **When** read, **Then** its description states whether a timezone offset is present, and real values emitted by lcg match the stated pattern.

---

### Edge Cases

- A method that takes no params: its params schema is an empty-object schema, and any supplied param is reported as unknown.
- Params that are legitimately free-form (`attributes`, `queryCypher` `params`, ontology/corrections payloads): unknown-param detection applies to the method's own param names, not inside declared free-form members.
- Aliases or deprecated param names that lcg still accepts are listed in the params schema and are not reported as unknown.
- Methods whose results are streamed, non-JSON-object, or have multiple shapes (e.g. degraded versus healthy) are expressed with `oneOf`/`anyOf` as the existing schemas already do.
- A request that is both unknown-method and has unknown params returns `Method not found`; no param warnings are produced.
- Strict mode requested on a method where a param was removed in a later version: the error names the param so the client can adapt.
- Unknown-param reporting must not change the response for requests over MCP in ways that break the MCP envelope.
- Methods that exist in the dispatch table but are intentionally non-public: they must be explicitly listed as excluded in the completeness test, with a reason, rather than silently skipped.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: Every method in the JSON-RPC dispatch table MUST have a published params schema and a published result schema (draft-07, self-contained, in the same style as the existing seven).
- **FR-002**: A test MUST fail when a method in the dispatch table has no params schema or no result schema, and when a schema exists for a method that is not in the dispatch table.
- **FR-003**: Every method that can stream progress MUST have a published progress-frame schema covering the frames it emits, including the rebuild/recover progress and the backfill/reprocess/canonicalize/reembed progress.
- **FR-004**: The schemas MUST be derived from, or mechanically checked against, the types and handlers they describe, so that drift fails CI (the same guarantee as the existing drift check).
- **FR-005**: Schemas MUST be validated in CI against real request/response pairs and real progress frames from the running handlers, and negative cases (renamed, dropped or retyped fields) MUST be rejected.
- **FR-006**: All schemas MUST be published with each release as individually fetchable assets alongside the existing ones, listed in the release manifest with checksums, and described in `contract/README.md` and the IPC/MCP reference.
- **FR-007**: Params schemas MUST list every param each method actually reads, including accepted aliases, with types, required-ness, and defaults/units where they exist.
- **FR-008**: When a request contains a top-level param the method does not recognise, lcg MUST by default process the request as before and add a `warnings` entry that names each unknown param and the method.
- **FR-009**: Strict mode MUST be available as an explicit opt-in. When on, a request with an unknown param MUST be rejected with an invalid-params error naming the unknown param(s), before any side effect.
- **FR-010**: Reserved transport-level keys (such as `_progress_token`) and the strict-mode switch itself MUST NOT be reported as unknown.
- **FR-011**: Requests with only recognised params MUST produce unchanged responses (no `warnings` key added, no other change).
- **FR-012**: The `warnings` field introduced or extended by FR-008 MUST be described in the result schemas as optional, and MUST merge with any `warnings` a method already returns.
- **FR-013**: Method existence MUST be checked before the degraded-mode guard, so an unknown method returns `Method not found: <name>` in degraded mode and when healthy. Existing methods keep their current degraded behaviour (`DbUnavailable` or exempt).
- **FR-014**: The MCP transports MUST agree with FR-013 for unknown tools.
- **FR-015**: The schemas MUST document the `source_description` format (`<source_file>:<chunk_id>`) on every field that carries it.
- **FR-016**: The schemas MUST document the format of every timestamp field, including those emitted without a timezone offset, with a pattern or description that real emitted values satisfy.
- **FR-017**: A PR that changes the schemas MUST satisfy the existing contract changelog rule (a `changelog.d/` fragment that names affected raw-socket clients and flags any **BREAKING** change).
- **FR-018**: Schemas stay open (additional properties allowed) in the result direction, so adding an optional result field is not a breaking change.

### Key Entities *(if applicable)*

- **Params schema**: the JSON Schema for a method's `params` object.
- **Result schema**: the JSON Schema for a method's `result`.
- **Progress-frame schema**: the JSON Schema for the `{"type":"progress",...}` lines a method streams when called with `_progress_token`.
- **Unknown param**: a top-level key in `params` that the method does not read and that is not a reserved transport key.
- **Strict mode**: a per-request opt-in that turns unknown-param warnings into rejections.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: 100% of methods in the dispatch table have a params schema and a result schema in each release, enforced by a CI test that fails on any gap.
- **SC-002**: 100% of progress-emitting methods have a progress-frame schema, and frames captured from real runs validate against them.
- **SC-003**: Re-running the consumer audit that found about 20 mismatches against the new schemas flags every one of the audited field-name, shape and ignored-param mismatches (the wrong field names, the object-shaped `aliases`, and the unsupported params).
- **SC-004**: In degraded mode, 100% of calls to a nonexistent method return `Method not found`, and 0% return `DbUnavailable`.
- **SC-005**: A request with an unknown param never produces a silently clean response: it yields a warning (default) or a rejection with no side effects (strict) in every case.
- **SC-006**: Requests with only known params produce responses identical to the previous release.
- **SC-007**: A reader of the schemas alone can determine the `source_description` format and every timestamp format without consulting lcg source.

## Assumptions

- Default unknown-param behaviour is **report in `warnings` and continue**; strict (reject) is opt-in. This keeps existing clients that send extra keys working, and matches the issue's "opt-in if needed for compatibility" allowance.
- Strict mode is selected per request (a reserved param), with an optional service-level default; the exact mechanism is left to planning.
- Unknown-param detection covers top-level `params` keys only; nested objects are validated by the schemas on the client side, not by run-time warnings.
- Timestamps are **documented, not changed**: switching the zone-less format to RFC 3339 would be a wire-format change for existing consumers, so it is out of scope here. Any later switch would be its own breaking-change issue.
- The existing seven result schemas are kept (extended only as needed, e.g. `warnings`), and the new files follow the same naming, draft-07 and drift-test conventions.
- "Public method" means every method reachable in the dispatch table; any exclusion must be listed explicitly in the completeness test.
- The existing release asset mechanism (manifest with checksums) is extended rather than replaced.

## Out of Scope *(optional)*

- Changing any wire format, including switching timestamps to RFC 3339.
- Fixing the audited consumer-side bugs in Liminis Notes (separate repository).
- Adding the nonexistent `knowledge_recover_autonomous` method.
- Validating requests against the params schemas at run time (beyond unknown-param detection).
- Describing JSON-RPC error objects or the MCP envelope.
- Making result schemas closed (`additionalProperties: false`).
- Generating TypeScript or other language bindings.

## Source References *(optional)*

- ADR-0852 (published response JSON schemas) and `contract/README.md`
- `docs/ipc-mcp-reference.md` (Progress notifications, Response contract sections)
- shadoworg/liminis-notes#1385 (consumer-side schema checks)
