# Feature Specification: Correct the `knowledge_process_document` deadline wording (units are pending, not committed)

**Feature Branch**: `fabrik/issue-997`
**Created**: 2026-12-02
**Status**: Specified
**Input**: User description: "Docs and error-text fix for #996. No behaviour change.

## Problem

The `-32006` `deadline_exceeded` error and the `deadline_ms` tool descriptions say that, for `knowledge_process_document`, \"units already committed stay\". In document mode, the units written before a deadline are **pending**. Their revision never commits, belief never sees them, and no later call reuses them: a retry re-extracts every new or changed chunk ([ADR-0785](docs/adr/0785-document-mode-revisions-and-commit-boundary.md) \"Abandoned attempts are not cleaned up\"). The current wording leads clients to treat `partial: true` as resumable. One client did, and retried 20 full extractions per document.

## Change

Reword every place that makes this claim, so it says what happens today: the units extracted so far are left as **pending rows that are never believed and are not reused by a retry**; nothing is retired; the previous revision (if any) stays believed; a retry starts again from the last committed revision.

Known places (search for others, including docs/ and the README):
- `crates/core/src/error.rs` (~L45 doc comment, ~L183 message)
- `crates/service/src/mcp/tools.rs` (~L1132 `knowledge_process_document` description, ~L1153 `deadline_ms` description)
- `docs/adr/0914-process-deadline-and-inflight-join.md` \"Error shape\" bullet (add a clarifying note; don't rewrite the decision)
- the protocol / tool reference pages under `docs/` that describe `-32006` or `partial`

Wording for `knowledge_process_chunk` is out of scope unless it makes the same claim.

## Acceptance criteria

1. No user-facing text says or implies that a document-mode deadline leaves *committed* units, or that a retry resumes.
2. Tests that assert the exact error message are updated to the new text; `error.data` fields (`reason`, `phase`, `committed`, `partial`) are unchanged.
3. Changelog fragment under **Fixed**: \"The `knowledge_process_document` deadline error no longer says units were committed: they are left pending and a retry extracts them again (#996).\"
4. Patch-safe: no feature string, no schema or response-shape change, no storage migration.

## Out of scope

Reusing or reclaiming the pending units: that is the companion implementation issue for #996."

## Background

When a `knowledge_process_document` call exceeds its `deadline_ms`, the service returns a `-32006` `deadline_exceeded` error carrying `partial: true`. The error message and the `deadline_ms` / tool descriptions currently say "units already committed stay" (and in places "stay in place"). That is inaccurate for document mode (ADR-0785, "Abandoned attempts are not cleaned up"):

- Units written before the deadline are **pending** rows. Their revision never commits.
- Belief never sees them.
- No later call reuses them, so a retry re-extracts every new or changed chunk.

The wording led one client to treat `partial: true` as resumable. That client retried 20 full extractions per document. This issue corrects the text only. Reusing or reclaiming the pending units is a separate implementation issue under #996.

A repo search shows the claim in at least these places, and the implementer should search for others:
- the error doc comment and message in `crates/core/src/error.rs`
- the tool and `deadline_ms` descriptions in `crates/service/src/mcp/tools.rs`
- the generated `contract/params/knowledge_process_document.params.schema.json`, which repeats the `deadline_ms` description
- `docs/adr/0914-process-deadline-and-inflight-join.md` ("Error shape" bullet)
- `docs/ipc-mcp-reference.md` (around the `-32006` sections)
- `specs/914-…/spec.md`: a historical spec, so likely left as-is
- `docs/releases/0.21.0.md`: a published release note, so likely left as-is
- past `CHANGELOG.md` entries: history, not to be rewritten
- the comment on the test in `crates/core/tests/it/process_deadline_and_join.rs`

## User Scenarios & Testing *(mandatory)*

### User Story 1 - A client reads the deadline error and does not treat it as resumable (Priority: P1)

An integrator's client receives `-32006 deadline_exceeded` with `partial: true` from `knowledge_process_document`. The message tells them that the extracted units are left pending, are never believed, and are not reused. It also says the previous revision (if any) stays believed and a retry starts again from the last committed revision. They can plan retry cost correctly (a full re-extraction) and decide to raise `deadline_ms` or split the document.

**Why this priority**: This is the defect that caused real wasted work (20 full extractions per document).

**Independent Test**: Trigger a document-mode deadline and assert that the error message uses the new wording. It must not contain "committed stay" or "stay in place". `error.data` fields are unchanged.

**Acceptance Scenarios**:

1. **Given** a `knowledge_process_document` call whose deadline passes before the revision commits, **When** the error is returned, **Then** the message says the units extracted so far are left pending, are never believed and are not reused by a retry, that nothing is retired, and that a retry starts again from the last committed revision.
2. **Given** the same error, **When** a client inspects `error.data`, **Then** `reason`, `phase`, `committed` and `partial` have exactly the values and shapes they had before.

---

### User Story 2 - A tool-schema or reference-doc reader gets the same, correct description (Priority: P1)

An integrator or LLM agent reads the MCP tool description, the `deadline_ms` parameter description, the published contract schema, or `docs/ipc-mcp-reference.md`. None of them claims that document-mode units are committed or that a retry resumes.

**Why this priority**: The wrong claim lives in several surfaces. Fixing only the runtime message would leave clients that read descriptions misled.

**Independent Test**: Search the repo's user-facing surfaces (`crates/`, `contract/`, `docs/`, `README`) for "already committed stay" and equivalent phrasings that relate to document-mode deadlines. None should remain, apart from the exclusions listed in Out of Scope.

**Acceptance Scenarios**:

1. **Given** the `knowledge_process_document` tool description and its `deadline_ms` description, **When** read, **Then** they use the corrected wording.
2. **Given** `docs/ipc-mcp-reference.md` and any other `docs/` reference page that describes `-32006` or `partial` for document mode, **When** read, **Then** they use the corrected wording.
3. **Given** ADR-0914's "Error shape" bullet, **When** read, **Then** it carries a clarifying note that the units are pending and not reused (pointing at ADR-0785), and the original decision text is not rewritten.

---

### User Story 3 - Release notes record the correction (Priority: P2)

A changelog fragment under **Fixed** records the wording correction so integrators who relied on the old text can find out.

**Why this priority**: It is required by repo policy, but it does not affect behaviour.

**Independent Test**: A fragment file exists under `changelog.d/` for this issue, in the format given in `changelog.d/README.md`, with the specified text under **Fixed**.

**Acceptance Scenarios**:

1. **Given** the PR, **When** its changes are listed, **Then** it contains `changelog.d/997-<slug>.md` with the **Fixed** entry, and `CHANGELOG.md` is not edited.

---

### Edge Cases

- `knowledge_process_chunk` wording: left unchanged unless it makes the same "committed units stay" claim for document mode. If it does make that claim, it is corrected.
- A deadline that passes after the commit has started: the call finishes and returns a result with `deadline_exceeded: true`. This is unchanged, and the new wording must not contradict it.
- A document with no previous revision: the wording is conditional ("the previous revision, if any, stays believed").
- Historical artifacts (published release notes, past `CHANGELOG.md` entries, the old spec for #914) describe what was said at the time and are not rewritten.
- Tests that assert error-message text exactly must be found and updated, including tests in `crates/core/tests/it/` and `crates/service`.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: The `-32006` `deadline_exceeded` error message and its doc comment for `knowledge_process_document` MUST state that the units extracted so far are left as pending rows that are never believed and are not reused by a retry. They MUST also state that nothing is retired, that the previous revision (if any) stays believed, and that a retry starts again from the last committed revision.
- **FR-002**: The `knowledge_process_document` tool description and its `deadline_ms` description in the MCP tool registry MUST use the corrected wording and MUST NOT say or imply that units are committed or that a retry resumes.
- **FR-003**: The published contract schema text that repeats the `deadline_ms` description MUST match the corrected tool description, so no generated artifact drifts from the source.
- **FR-004**: Every `docs/` reference page and README passage that describes `-32006` or `partial` for `knowledge_process_document` MUST use the corrected wording.
- **FR-005**: ADR-0914's "Error shape" bullet MUST gain a clarifying note that the units are pending and not reused, with a pointer to ADR-0785. The recorded decision MUST NOT be rewritten.
- **FR-006**: Any test that asserts the exact deadline error message text MUST be updated to the new text. The values and shapes of `error.data` fields (`reason`, `phase`, `committed`, `partial`) MUST remain unchanged.
- **FR-007**: `knowledge_process_chunk` wording MUST be left unchanged unless it makes the same claim about committed document units.
- **FR-008**: A changelog fragment `changelog.d/997-<slug>.md` MUST record under **Fixed**: "The `knowledge_process_document` deadline error no longer says units were committed: they are left pending and a retry extracts them again (#996)." `CHANGELOG.md` MUST NOT be edited.
- **FR-009**: The change MUST be patch-safe: no new feature string, no change to the shape of any request, response or `error.data`, and no storage migration. The only behaviour-adjacent change is human-readable text.

### Key Entities *(if applicable)*

- **Pending unit**: An extracted chunk row written during a document-mode attempt whose revision has not committed. It is never believed and is not reused by later calls (ADR-0785).
- **Committed revision**: The last revision of a document that completed its commit. It remains the believed revision after a failed attempt.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: A search of `crates/`, `contract/`, `docs/` and the README for the old claim ("units already committed stay" and equivalent phrasings about document-mode deadlines) returns no hits, other than the historical artifacts excluded in Out of Scope.
- **SC-002**: The full local test gate (`cargo fmt --all`, `cargo test`, `cargo clippy --all-targets -- -D warnings`) passes with the updated message assertions. No assertion on `error.data` fields changes.
- **SC-003**: Both generated and hand-maintained descriptions of `deadline_ms` carry the same corrected statement, with no drift between the tool registry and the contract schema.
- **SC-004**: A reader who sees only the error message can correctly say what a retry will cost (a full re-extraction of new or changed chunks) without reading ADR-0785.

## Assumptions

- Older `CHANGELOG.md` entries, `docs/releases/0.21.0.md` and `specs/914-*/spec.md` are historical records and are not edited. Only current reference docs and live source text are corrected.
- The contract schema file is regenerated from, or kept consistent with, the tool description by the repo's existing generation process. Editing its description text is not a schema or response-shape change.
- The new text is a single consistent statement across surfaces. Exact phrasing is left to implementation, provided it covers the points in FR-001.
- "Pending" is the established ADR-0785 term and is used as-is.

## Out of Scope *(optional)*

- Reusing, reclaiming or cleaning up the pending units. This is the companion implementation issue under #996.
- Any change to deadline behaviour, `error.data` contents, error codes or retry semantics.
- Rewriting past changelog entries, published release notes or historical specs.
- `knowledge_process_chunk` wording, unless it makes the same claim (see FR-007).

## Source References *(optional)*

- Issue #996 (parent), ADR-0785 "Abandoned attempts are not cleaned up", ADR-0914 "Error shape"
- Places found by a repo search: `crates/core/src/error.rs`, `crates/service/src/mcp/tools.rs`, `contract/params/knowledge_process_document.params.schema.json`, `docs/ipc-mcp-reference.md`, `docs/adr/0914-process-deadline-and-inflight-join.md`, `crates/core/tests/it/process_deadline_and_join.rs`
