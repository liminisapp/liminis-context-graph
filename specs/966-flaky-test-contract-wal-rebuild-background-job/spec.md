# Feature Specification: Make contract_wal::rebuild_background_job_and_status deterministic

**Feature Branch**: `fabrik/issue-966`
**Created**: 2026-12-07
**Status**: Specified
**Input**: User description: "## Problem

`contract_wal::rebuild_background_job_and_status` (`crates/core/tests/it/contract_wal.rs`, around L648–670) is timing-dependent. It failed in CI on PR #965 (run attempt 1, job 142437929919) and passed on rerun:

```
panicked at crates/core/tests/it/contract_wal.rs:670:9:
assertion `left == right` failed
  left: String(\"9a0412c3-…\")
 right: \"ac699143-…\"
```

The test starts a background `knowledge_rebuild_from_wal` job, then makes a second call that it expects to acknowledge the same job (`again[\"job_id\"] == job_id`). The seeded WAL is small, so the first job can finish before the second call arrives. That call then starts a new job with a new `job_id`. The `if again.get(\"job_id\").is_some()` guard doesn't help, because the new job has a `job_id` too.

The race is in the test, not in the server: a call made after a job has completed is right to start a new one.

## Fix

Make the \"second call while running\" check deterministic. Either:
- **hold the first job open:** a test hook or a larger seeded WAL keeps it running until the second call has been made; or
- **accept both outcomes:** if the first job had already completed, the second call returns a new `job_id`, and the test then waits for that job too. Assert \"same job\" only when the status of the first job was still `running` at the time of the second call.

## Acceptance

- The test passes reliably under CI load: run it 50 times in a loop locally (`cargo test --release -p lcg-core --test it -- contract_wal::rebuild_background_job_and_status`) with no failures.
- No change to server behaviour."

## Background

The integration test `contract_wal::rebuild_background_job_and_status` verifies two behaviours of the background WAL-rebuild method: (a) starting a rebuild returns a job identifier and the job's status can be polled to completion, and (b) a second rebuild request made while the first job is still running is acknowledged with the *same* job rather than starting a duplicate.

Check (b) is timing-dependent. The test's seeded WAL is small, so the first job can finish before the second request arrives. The server then correctly starts a fresh job with a new identifier, and the test's "same job" assertion fails. This happened in CI on PR #965 (job 142437929919, attempt 1) and passed on rerun. It is an intermittent false failure that blocks merges and costs CI retry cycles.

The defect is in the test, not the server: a rebuild request made after a job has completed is correctly allowed to start a new job. The existing guard (`if again.get("job_id").is_some()`) does not help, because a newly started job also carries a `job_id`.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Reliable CI signal for the rebuild-job test (Priority: P1)

A contributor opens a PR. CI runs the integration suite, including `contract_wal::rebuild_background_job_and_status`. The test passes or fails based only on whether the server behaves correctly, never on how quickly the background job happens to finish on a loaded runner.

**Why this priority**: The flake fails unrelated PRs and forces manual reruns; removing it is the whole purpose of the issue.

**Independent Test**: Run the test repeatedly (50 consecutive runs, release profile, as in the acceptance criteria) and confirm zero failures, including when the machine is under load.

**Acceptance Scenarios**:

1. **Given** the first rebuild job is still running when the second request arrives, **When** the second request is made, **Then** it is acknowledged with the same job identifier as the first, and the test asserts this.
2. **Given** the first rebuild job has already completed when the second request arrives, **When** the second request is made, **Then** the test accepts a new job identifier, waits for that job to complete, and does not fail.
3. **Given** either timing outcome, **When** the test ends, **Then** all jobs it started have reached a terminal state and the status checks the test performs hold.

---

### User Story 2 - The "same job while running" behaviour stays covered (Priority: P2)

A maintainer changes the rebuild-job logic. If they break the de-duplication of concurrent rebuild requests, the test still catches it, rather than the check being weakened so far that it can never fail.

**Why this priority**: A fix that simply deletes or loosens the assertion would remove the flake but also remove the coverage.

**Independent Test**: Confirm the test contains a path where the "same job" assertion is genuinely evaluated against a job known to be running at the time of the second request.

**Acceptance Scenarios**:

1. **Given** the first job is known to be running at the time of the second request, **When** the server returns a different job identifier, **Then** the test fails.

---

### Edge Cases

- The first job finishes between the test's status observation and the second request: the test must not assert "same job" on the basis of a stale observation.
- The first job finishes before the test can observe it as running at all: the test must still pass (completed-first outcome).
- Loaded CI runners with slow scheduling: the outcome must be the same as on an idle machine.
- If the chosen approach holds the job open artificially, it must always be released so the test cannot hang.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: The test MUST NOT fail solely because the first background rebuild job completed before the second rebuild request was made.
- **FR-002**: When the first job is determinably still running at the time of the second request, the test MUST assert that the second request returns the same job identifier.
- **FR-003**: When the first job had already completed at the time of the second request, the test MUST accept a different job identifier and MUST wait for that new job to reach a terminal state before finishing.
- **FR-004**: The test MUST retain its existing coverage of starting a background rebuild and observing job status through to completion.
- **FR-005**: The change MUST NOT alter server behaviour: no production code changes, and no changes to the rebuild method's request/response contract or job semantics.
- **FR-006**: The test MUST NOT hang or leak a running job under any timing outcome; any bounded wait MUST have a timeout that fails with a clear message.

### Key Entities

- **Rebuild job**: A background execution of `knowledge_rebuild_from_wal`, identified by a `job_id`, with a status that progresses from running to a terminal state.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: 50 consecutive local runs of `cargo test --release -p lcg-core --test it -- contract_wal::rebuild_background_job_and_status` complete with zero failures.
- **SC-002**: The test also passes reliably when run under CPU contention (for example, concurrently with the rest of the suite).
- **SC-003**: The diff touches only test code (and, if needed, test-only support); no production source file changes.
- **SC-004**: No flake of this test recurs in CI after the change merges.

## Assumptions

- Either approach named in the issue (hold the first job open deterministically, or accept both outcomes and assert "same job" only when the first job was observed running) satisfies the requirements; the choice is left to the Plan stage. Preferring one that keeps a genuine "same job while running" assertion (User Story 2) is desirable.
- A test-only hook is acceptable only if it does not change production behaviour.
- The existing server behaviour (a request after completion starts a new job) is correct and intended.
- Debug-profile verification is sufficient locally for the normal gate; the 50-run loop uses the release profile as the issue specifies.

## Out of Scope *(optional)*

- Any change to server-side rebuild-job behaviour or its published contract.
- Auditing or fixing other potentially flaky tests in the suite (follow-up issues if found).
- Changes to CI configuration or retry policy.

## Source References *(optional)*

- Failing CI run: PR #965, job 142437929919 (attempt 1); test at `crates/core/tests/it/contract_wal.rs`, assertion around L670.
