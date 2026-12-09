# Feature Specification: Detached `knowledge_process_batch` with job id, status and cancel

**Feature Branch**: `fabrik/issue-1039`
**Created**: 2026-12-07
**Status**: Specified
**Input**: User description:

> Implements community request #925: the part of it that 0.24.0's `knowledge_process_batch` does not already cover. #925 is the reporter-facing record; this is the spec.
>
> ## What 0.24.0 already covers
>
> `knowledge_process_batch` (#1006, ADR-1006, feature `ordered_ingest`) already gives most of #925:
>
> - **One call for many items:** up to 1,000 document or chunk items.
> - **An outcome for each item:** `ok`, `error`, `blocked` or `not_run`, with the item's result or error. An unchanged document is reported through its `ok` result (#858).
> - **Progress:** one `item` frame per completed item.
> - **Parallel extraction:** about 2.6× serial at N = 4 in the 0.24.0 live check (408 notes in 43 minutes). #836's 27-hour serial estimate for about 6,300 pages becomes a few hours.
> - **Safe resubmission:** committed document units are adopted on retry (ADR-0998), and unchanged documents are no-ops (#858). Resubmitting a whole batch after a failure costs only the work that wasn't done.
>
> ## What is missing
>
> The batch lives on its connection. A disconnect cancels it before commit (ADR-0861, `cancel_on_disconnect`), and the client must hold one socket open for hours. A host that sleeps, restarts its UI process or loses its connection mid-sync has to resubmit. Resubmitting is cheap but has to be driven by the client.
>
> #925 asks for a job that a disconnect doesn't lose. This issue adds exactly that, and no more.
>
> ## Change
>
> 1. **Detached mode on `knowledge_process_batch`.** With `detach: true`, the call:
>    - validates the whole request (items, groups against `--writable-groups`, limits) exactly as today;
>    - returns `{job_id, total}` at once;
>    - runs the batch in the background.
>
>    A disconnect does not cancel a detached job. Without `detach`, behaviour is unchanged.
> 2. **`knowledge_job_status` (read scope).** Given `job_id`, it returns:
>    - `state`: `running`, `completed`, `cancelled` or `failed`;
>    - the same `counts` and `extraction_concurrency` as the batch result;
>    - the per-item entries completed so far, in the batch result's shape, paged with `cursor` (ADR-0667);
>    - when finished, the batch's final result fields (`success`, `deadline_exceeded`, `duration_seconds`).
>
>    An unknown or expired `job_id` is an invalid-params error. Decide in Plan whether to generalise `knowledge_rebuild_status` instead, and say why.
> 3. **`knowledge_job_cancel` (write scope).** It cancels a running detached job with the same semantics as a disconnect today: a commit in flight finishes, unstarted items are `not_run`, and nothing half-committed is left.
> 4. **`health_check` and `knowledge_status`** report a running ingest job the way they report a rebuild job today: `activity`, `job_id` and progress.
> 5. **Capabilities, schemas and docs:**
>    - a feature string (for example `detached_batch`);
>    - params, result and progress schemas (ADR-0852, ADR-0937);
>    - `ipc-mcp-reference` and `integrator-guide` ("syncing a large corpus": detached batch, poll, resubmit after a restart);
>    - MCP tools;
>    - a changelog fragment and an ADR.
>
> ## Decisions (#925's open questions)
>
> - **Restart:** a job does not survive a service restart and is not written to the WAL. Its committed items are durable as usual. After a restart the host resubmits the same batch, which adopts committed units and skips unchanged documents, so the job record stays in memory and no recovery protocol is needed. `knowledge_job_status` for a job lost to a restart returns a distinct error (`job_not_found`, with the service start time) so the host knows to resubmit.
> - **Write lock and groups:** the same as a connected batch. Group checks happen before `job_id` is returned.
> - **Cancellable:** yes, through `knowledge_job_cancel`.
> - **Limits:**
>   - at most one running detached ingest job per service (a second one is refused with a busy error naming the running `job_id`), and Plan says whether per-group is better;
>   - 1,000 items, as today;
>   - finished job records are kept for a bounded time and count (for example 1 hour and the last 16), both documented.
>
> ## Constraints
>
> - No change to how items are ingested, ordered or committed. A detached batch builds exactly the graph a connected batch of the same list builds (same fingerprint under a replayed cassette).
> - No storage, WAL or migration change.
> - `--connect` attached clients forward `detach` to the daemon, or reject it with a clear error; Plan picks one.
>
> ## Acceptance criteria
>
> 1. A detached batch whose client disconnects straight after `job_id` runs to completion. Its final `knowledge_job_status` result equals a connected run's result for the same list (cassette replay; the graph fingerprint matches).
> 2. Polling `knowledge_job_status` while the job runs shows per-item outcomes growing in list order, paged correctly.
> 3. `knowledge_job_cancel` mid-run leaves committed items durable and the rest `not_run`. Resubmitting the same batch afterwards completes it without re-extracting committed units.
> 4. After a restart, the old `job_id` gives `job_not_found`, and resubmission completes the corpus.
> 5. A second detached job while one runs is refused. Group and limit errors come back before a `job_id` is issued.
> 6. Capabilities, schemas, docs and MCP are updated, and the contract tests pass. Full suite and e2e jobs pass.
>
> ## Out of scope
>
> - Jobs that persist across restarts. Revisit only if resubmission proves too costly in practice.
> - Detached `knowledge_process_document` or `knowledge_process_chunk`: a one-item batch covers them.
> - Scheduling, priorities, or several concurrent ingest jobs.
>
> ## References
>
> #925, #836, #1006 / ADR-1006 (`crates/core/src/ordered.rs`), ADR-0861 (cancel on disconnect), ADR-0914 (deadline), ADR-0998 (resume), #858 (unchanged no-op), `knowledge_rebuild_from_wal` / `knowledge_rebuild_status` (the existing background-job pattern), ADR-0667 (paging).

## Background

Community request #925 asked for a way to ingest a large corpus (for example ~6,300 pages, see #836) without a client holding one socket open for hours. Release 0.24.0's `knowledge_process_batch` (#1006, ADR-1006, feature `ordered_ingest`) already covers most of it: one call for up to 1,000 document or chunk items, a per-item outcome (`ok`, `error`, `blocked`, `not_run`), one `item` progress frame per completed item, parallel extraction (about 2.6× serial at N = 4), and safe resubmission (committed units are adopted on retry, ADR-0998; unchanged documents are no-ops, #858).

What is missing: the batch lives on its connection. A disconnect cancels it before commit (ADR-0861, `cancel_on_disconnect`), so a host that sleeps, restarts its UI process or loses its connection mid-sync must notice and resubmit, which is cheap but client-driven. This issue adds a job that a disconnect does not lose — and no more. #925 remains the reporter-facing record; this is the spec.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Start a batch that survives a disconnect (Priority: P1)

A host submits a large batch with `detach: true`, gets a `job_id` and `total` back immediately, and may disconnect. The batch keeps running in the service and finishes as if the client had stayed connected.

**Why this priority**: This is the core of #925; without it nothing else has a subject.

**Independent Test**: Submit a detached batch, disconnect right after the `job_id` arrives, wait for completion, and compare the resulting graph and result against a connected run of the same list under a replayed cassette.

**Acceptance Scenarios**:

1. **Given** a valid batch, **When** it is submitted with `detach: true`, **Then** the call returns `{job_id, total}` at once and the batch runs in the background.
2. **Given** a running detached job, **When** the submitting client disconnects, **Then** the job is not cancelled and runs to completion.
3. **Given** a detached and a connected batch of the same list under a replayed cassette, **When** both complete, **Then** the graph fingerprints match and the final job result equals the connected result.
4. **Given** a request that fails validation (bad items, a group outside `--writable-groups`, over the item limit), **When** it is submitted with `detach: true`, **Then** the same error as today comes back and no `job_id` is issued.
5. **Given** a request without `detach`, **When** it is submitted, **Then** behaviour is unchanged from today.

---

### User Story 2 - Poll a job's progress and result (Priority: P1)

A host (possibly a reconnected or restarted client) calls `knowledge_job_status` with a `job_id` to see the job's state, counts and the per-item outcomes completed so far, and, once finished, the final result.

**Why this priority**: A detached job is useless if its progress and result can't be read back.

**Independent Test**: Start a detached job over a list of several items, poll while it runs, and check that outcomes appear in list order, paged by `cursor`, and that the final poll carries the final result fields.

**Acceptance Scenarios**:

1. **Given** a running job, **When** `knowledge_job_status` is called, **Then** it returns `state: running`, the same `counts` and `extraction_concurrency` as the batch result, and the per-item entries completed so far in the batch result's shape.
2. **Given** a job with more completed entries than one page, **When** the host pages with `cursor`, **Then** every entry is returned exactly once, in list order (ADR-0667).
3. **Given** a finished job, **When** `knowledge_job_status` is called, **Then** `state` is `completed`, `cancelled` or `failed`, and the batch's final result fields (`success`, `deadline_exceeded`, `duration_seconds`) are present.
4. **Given** a `job_id` the service has never issued or whose record has expired, **When** `knowledge_job_status` is called, **Then** it returns an invalid-params error.
5. **Given** a `job_id` issued before a service restart, **When** `knowledge_job_status` is called, **Then** it returns a distinct `job_not_found` error that carries the service start time, so the host knows to resubmit.

---

### User Story 3 - Cancel a detached job (Priority: P2)

A host calls `knowledge_job_cancel` to stop a running detached job. It behaves as a disconnect does today for a connected batch.

**Why this priority**: Detached jobs have no connection to drop, so cancellation needs an explicit route; it is less critical than starting and reading a job.

**Independent Test**: Cancel mid-run; verify committed items remain durable, unstarted items are `not_run`, nothing half-committed remains, and resubmitting the same batch completes it without re-extracting committed units.

**Acceptance Scenarios**:

1. **Given** a running detached job, **When** `knowledge_job_cancel` is called, **Then** a commit in flight finishes, unstarted items are reported `not_run`, and the job ends in state `cancelled`.
2. **Given** a cancelled job, **When** the same batch is resubmitted, **Then** it completes without re-extracting units already committed (ADR-0998, #858).
3. **Given** a finished or unknown job, **When** `knowledge_job_cancel` is called, **Then** it fails with a clear error rather than silently succeeding. *(Exact behaviour for an already finished job is decided in Plan.)*

---

### User Story 4 - Recover after a service restart (Priority: P2)

After the service restarts, a detached job is gone, but everything it committed is durable. The host sees `job_not_found` for the old id and resubmits the same batch, which completes the corpus by adopting committed units and skipping unchanged documents.

**Why this priority**: It defines the restart contract and keeps the design free of a recovery protocol.

**Independent Test**: Start a detached job, let some items commit, restart the service, check `job_not_found`, resubmit, and verify the corpus completes with committed units not re-extracted.

**Acceptance Scenarios**:

1. **Given** a restart during a running detached job, **When** the host polls the old `job_id`, **Then** it receives `job_not_found` with the service start time.
2. **Given** that same state, **When** the host resubmits the same batch, **Then** the corpus completes and no committed unit is re-extracted.

---

### User Story 5 - One ingest job at a time, visible in health (Priority: P2)

Only one detached ingest job runs per service. A second submission is refused, naming the running job. `health_check` and `knowledge_status` show a running ingest job as they show a rebuild today.

**Why this priority**: Protects the single write path and lets hosts see what the service is doing.

**Independent Test**: Start one detached job, attempt a second, then read `health_check` and `knowledge_status`.

**Acceptance Scenarios**:

1. **Given** a running detached job, **When** a second detached batch is submitted, **Then** it is refused with a busy error naming the running `job_id`.
2. **Given** a running detached job, **When** `health_check` or `knowledge_status` is called, **Then** each reports `activity`, `job_id` and progress, in the manner used for a rebuild job.
3. **Given** a `--connect` attached client, **When** it submits `detach: true`, **Then** the request is either forwarded to the daemon and behaves as above, or rejected with a clear error (Plan picks one, and documents it).

---

### User Story 6 - Discoverable and documented (Priority: P3)

Integrators find the capability by feature string, in published schemas, MCP tools and the docs, including a "syncing a large corpus" recipe.

**Why this priority**: Required for the contract and for adoption, but depends on the behaviour above.

**Independent Test**: Contract tests (method table, schema completeness, MCP tool registry) pass, and the docs describe detached batch, polling and resubmission after a restart.

**Acceptance Scenarios**:

1. **Given** the service capabilities, **When** read, **Then** a feature string (for example `detached_batch`) is advertised.
2. **Given** the published contract, **When** inspected, **Then** params, result and progress schemas exist for the new and changed methods.
3. **Given** the MCP tool list, **When** inspected, **Then** `knowledge_job_status` (read scope) and `knowledge_job_cancel` (write scope) appear.

---

### Edge Cases

- A client disconnects between the request and the `job_id` response: validation has already passed, so the job is either started or not started consistently, never half-registered (Plan to define; the job must not be lost silently).
- A detached job fails as a whole (as opposed to per-item errors): `state` is `failed` and the entries completed so far stay readable.
- The deadline (ADR-0914) expires during a detached job: `deadline_exceeded` is reported in the final result, as for a connected batch.
- Polling with a `cursor` after the job finished, or after a page boundary moved: entries are never duplicated or skipped.
- A finished job's record ages out (bounded by time and count): the `job_id` then gives an invalid-params error, not `job_not_found`.
- A rebuild job (`knowledge_rebuild_from_wal`) is running when a detached batch is submitted, or the reverse: the same write-exclusion rules as a connected batch apply.
- A second `detach` while a connected batch is running: the same busy behaviour as a second connected batch today.
- `knowledge_job_cancel` is called twice, or races with natural completion: the outcome is well-defined and the second call does not corrupt state.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: `knowledge_process_batch` accepts `detach: true`; the request is validated exactly as a connected batch is (items, groups against `--writable-groups`, limits) before anything is started.
- **FR-002**: On successful validation a detached call returns `{job_id, total}` immediately and runs the batch in the background; a validation failure returns today's error and issues no `job_id`.
- **FR-003**: A client disconnect does not cancel a detached job. Without `detach`, `knowledge_process_batch` behaves exactly as before (including cancel on disconnect, ADR-0861).
- **FR-004**: A new read-scope method `knowledge_job_status` accepts `job_id` and returns `state` (`running`, `completed`, `cancelled` or `failed`), the batch result's `counts` and `extraction_concurrency`, and the completed per-item entries in the batch result's shape.
- **FR-005**: `knowledge_job_status` pages the per-item entries with `cursor` (ADR-0667), in list order, with each entry returned exactly once across pages.
- **FR-006**: Once a job has finished, `knowledge_job_status` also returns the batch's final result fields (`success`, `deadline_exceeded`, `duration_seconds`).
- **FR-007**: An unknown or expired `job_id` yields an invalid-params error; a `job_id` from before a service restart yields a distinct `job_not_found` error carrying the service start time.
- **FR-008**: A new write-scope method `knowledge_job_cancel` cancels a running detached job with the semantics of a disconnect today: a commit in flight finishes, unstarted items are reported `not_run`, and nothing half-committed remains.
- **FR-009**: At most one detached ingest job runs per service; a second is refused with a busy error that names the running `job_id`.
- **FR-010**: A detached batch is limited to 1,000 items, as today.
- **FR-011**: Finished job records are kept in memory for a bounded time and a bounded count (initially about 1 hour and the last 16), and both bounds are documented.
- **FR-012**: Detached jobs are not persisted: they do not survive a service restart and are not written to the WAL. Items a job had committed are durable as usual.
- **FR-013**: A detached batch uses the same write lock and group enforcement as a connected batch, and builds exactly the graph a connected batch of the same list builds (same fingerprint under a replayed cassette). Ingest, ordering and commit behaviour are unchanged.
- **FR-014**: `health_check` and `knowledge_status` report a running ingest job the way they report a rebuild job today: `activity`, `job_id` and progress.
- **FR-015**: A `--connect` attached client either forwards `detach` to the daemon or rejects it with a clear error; one of the two is chosen in Plan and documented.
- **FR-016**: The change advertises a feature string (for example `detached_batch`) in capabilities, and ships params, result and progress schemas (ADR-0852, ADR-0937), MCP tool entries for both new methods, and the associated method-table and contract-test updates.
- **FR-017**: Documentation is updated: `ipc-mcp-reference`, and `integrator-guide` ("syncing a large corpus": detached batch, poll, resubmit after a restart). A changelog fragment (`changelog.d/`) and an ADR (`docs/adr/1039-<slug>.md`) are added.
- **FR-018**: No storage, WAL or migration change.

### Key Entities *(if applicable)*

- **Detached ingest job**: An in-memory record of one background batch — `job_id`, `total`, `state`, per-item entries, counts, `extraction_concurrency`, final result fields once finished, and timestamps. Not persisted.
- **Job state**: One of `running`, `completed`, `cancelled`, `failed`.
- **Service start time**: Returned with `job_not_found` so a host can tell a restart-lost job from a bad id.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: A detached batch whose client disconnects immediately after receiving `job_id` completes, and its final `knowledge_job_status` result equals a connected run's result for the same list, with an identical graph fingerprint under a replayed cassette.
- **SC-002**: Polling `knowledge_job_status` during a run shows per-item outcomes growing in list order with correct paging (no duplicates, no gaps).
- **SC-003**: Cancelling mid-run leaves committed items durable and all remaining items `not_run`; resubmitting the same batch completes it with no committed unit re-extracted.
- **SC-004**: After a service restart the old `job_id` returns `job_not_found`, and resubmitting the same batch completes the corpus.
- **SC-005**: A second detached job while one runs is refused with the running `job_id` named; group and limit errors are returned before any `job_id` exists.
- **SC-006**: Capabilities, schemas, docs and MCP are updated, the contract tests pass, and the full suite and e2e jobs pass.

## Assumptions

- Resubmission after a restart is cheap enough (committed units adopted per ADR-0998, unchanged documents no-ops per #858) that in-memory job records suffice.
- One running detached ingest job per service is enough for the target use; Plan decides whether a per-group limit is a better rule and documents why.
- Retention defaults of about 1 hour and the last 16 finished jobs are adequate; the exact numbers may be adjusted in Plan if documented.
- Plan decides whether to generalise `knowledge_rebuild_status` rather than add `knowledge_job_status`, and records why; the contract in this spec (state, counts, paged entries, final fields, errors) holds either way.
- Plan decides whether `--connect` clients forward `detach` or reject it, and the precise behaviour of cancelling an already finished job.
- A disconnect while a detached job runs is expected and normal; no client-side keep-alive is required.

## Out of Scope *(optional)*

- Jobs that persist across service restarts. Revisit only if resubmission proves too costly in practice.
- Detached `knowledge_process_document` or `knowledge_process_chunk`; a one-item batch covers them.
- Scheduling, priorities, or several concurrent ingest jobs.
- Any change to how items are ingested, ordered or committed.
- Any storage, WAL or migration change.

## Source References *(optional)*

- #925 (community request), #836 (serial-ingest estimate), #1006 / ADR-1006 (`knowledge_process_batch`, `crates/core/src/ordered.rs`), ADR-0861 (cancel on disconnect), ADR-0914 (deadline), ADR-0998 (resume), #858 (unchanged no-op), ADR-0667 (paging), ADR-0852 / ADR-0937 (published schemas and method table)
- `knowledge_rebuild_from_wal` / `knowledge_rebuild_status` — the existing background-job pattern; `docs/ipc-mcp-reference.md` documents its `activity` / `job_id` reporting on `busy`
