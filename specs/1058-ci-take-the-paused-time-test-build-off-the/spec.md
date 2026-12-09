# Feature Specification: CI: take the paused-time test build off the critical path and run only those tests

**Feature Branch**: `fabrik/issue-1058`
**Created**: 2026-12-08
**Status**: Specified
**Input**: User description:

> Follow-up to #1021 (PR #1048). #1048 made the test build reuse the release build and kept `tokio/test-util` out of the shipped binary, but the critical path did not get shorter. This issue gets the speed half of #1021.
>
> ## Problem
>
> Measured on PR #1048's CI run (47771695613) against the last three green `main` runs (47752717140, 47472967154, 47447700995):
>
> | Step | main (3 runs) | PR #1048 |
> |---|---|---|
> | `cargo build --release` | 2m38–2m54 | 3m17 |
> | test compile (`--no-run`, in `build-release`) | 7m35–8m08 | 10m35 |
> | `test` job's `cargo test` | 4m50–6m43 | 8m15 |
>
> The test compile is about 2.5 minutes slower. `scripts/cargo-test-all.sh` invocation 2 (`cargo test -p lcg-core --features paused-time-tests --lib --test extractor_retry`) recompiles tokio and the whole `lcg-core` lib-test target with the feature, inside `build-release`, which is on the critical path. It then reruns all ~1,461 lib tests, though only 25 lib tests plus `extractor_retry` need paused time.
>
> ## Change
>
> 1. **Move invocation 2 off the critical path.** `build-release` compiles only the release feature set (invocation 1). The paused-time build and run happen in the parallel `post-test-checks` job (or a new parallel job), which needs no release artifact for this. Keep the guard that invocation 1 recompiles no release-set crate.
> 2. **Run only what needs the feature.** Invocation 2 runs the 25 `start_paused` tests and `extractor_retry`, not the whole lib suite. Plan picks the mechanism (a test-name filter, a module path, or moving them into one test target) and says how a new paused-time test is kept from being silently skipped.
> 3. **Keep `scripts/cargo-test-all.sh` the single definition** of the suite for CI and the local pre-commit gate.
> 4. **Record the before/after table** #1021's acceptance asked for (build time, test time, artifact size, critical path from push to the last required job), from this branch's CI against a recent `main` run, in the PR and in ADR-1021.
>
> ## Constraints
>
> - No change to the shipped binary (the sha256 check stays) and no `tokio/test-util` in the release tree (the `lint` guard stays).
> - Every test that runs today still runs somewhere in CI.
> - Required check names unchanged.
>
> ## Acceptance criteria
>
> 1. `build-release` wall time is at or below `main`'s before #1048 (about 11 minutes for build plus test compile), and the critical path is shorter than before #1048.
> 2. The paused-time tests (25 lib + `extractor_retry`) run and pass in a parallel job; the run count is visible in the log.
> 3. The recompile guard, the sha256 check and the `test-util` guard pass.
> 4. The timing table is in the PR and ADR-1021.
>
> ## References
>
> #1021, PR #1048, ADR-1021, ADR-0341, ADR-0945; `.github/workflows/ci.yml`, `scripts/cargo-test-all.sh`, `scripts/assert-test-build-reused.sh`, `crates/core/Cargo.toml` (`paused-time-tests`).

## Background

#1021 (PR #1048) set out to make CI faster and to keep tokio's `test-util` feature out of the shipped binary. It achieved the second goal: the test build now reuses the release build, and the release tree stays free of `test-util`. It did not achieve the first. The measurements on PR #1048's CI run, compared with three green `main` runs, show the release build about 30 seconds slower (3m17 against 2m38–2m54). The test compile is about 2.5 minutes slower (10m35 against 7m35–8m08). The `test` job's `cargo test` is also slower (8m15 against 4m50–6m43).

The cause is the second of the two cargo invocations that the shared suite script runs. It builds `lcg-core` with the `paused-time-tests` feature, which forces tokio and the whole `lcg-core` lib-test target to be recompiled. That happens inside `build-release`, the job every downstream job waits on. It then reruns all ~1,461 lib tests, although only 25 lib tests plus the `extractor_retry` test target need the paused clock.

This issue recovers the speed half of #1021 without giving up the safety half. The paused-time build moves into a job that runs in parallel and is not on the critical path. That job runs only the tests that need the feature. The measured result is recorded so the claim is verifiable.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Faster critical path for every PR (Priority: P1)

A contributor pushes a PR. The release build and the test compile of the release feature set are the only compile work that gates the downstream required jobs. The paused-time build happens alongside, not in front of them.

**Why this priority**: This is the point of the issue. The regression from #1048 costs about 2.5 minutes on every PR run.

**Independent Test**: Compare `build-release` wall time and push-to-last-required-job time on this branch's CI run with the three `main` runs from before #1048.

**Acceptance Scenarios**:

1. **Given** a PR touching Rust code, **When** CI runs, **Then** `build-release` compiles only the release feature set and its wall time (build plus test compile) is at or below `main`'s pre-#1048 figure of about 11 minutes.
2. **Given** the same run, **When** the push-to-last-required-job time is measured, **Then** it is shorter than the pre-#1048 `main` baseline.
3. **Given** the same run, **When** the release-feature-set test compile finishes, **Then** the existing recompile guard still confirms it rebuilt no crate already built by `cargo build --release`.

---

### User Story 2 - Paused-time tests still run, and only they run (Priority: P1)

The 25 lib tests and the `extractor_retry` tests that need tokio's paused clock are built with the feature and run in a parallel CI job. That job does not rerun the other lib tests.

**Why this priority**: Moving the build off the critical path must not silently drop coverage, and running them alone is what makes the parallel job short.

**Independent Test**: Read the parallel job's log: it shows the count of paused-time lib tests and `extractor_retry` tests that ran and passed, and does not list unrelated lib tests.

**Acceptance Scenarios**:

1. **Given** a CI run, **When** the parallel paused-time job completes, **Then** its log shows the 25 lib paused-time tests and the `extractor_retry` tests run and pass, with the counts visible.
2. **Given** the full CI run, **When** all jobs are compared with the pre-change set, **Then** every test that ran before this change still runs in at least one job.
3. **Given** a developer adds a new `start_paused` test, **When** CI runs, **Then** it is either picked up by the paused-time job automatically or CI fails visibly. It is never silently skipped.

---

### User Story 3 - One definition of the suite (Priority: P2)

The local pre-commit gate and CI both use `scripts/cargo-test-all.sh`. A contributor running the gate locally still gets the complete suite, including the paused-time tests, from the same script CI uses.

**Why this priority**: #1021 established the single definition so the local gate and CI cannot drift. This change must not reintroduce a second place to maintain.

**Independent Test**: Run the script locally with no arguments and confirm it covers the same tests CI covers in total. Inspect the CI workflow and confirm it does not hand-write a separate cargo test command for the paused-time set.

**Acceptance Scenarios**:

1. **Given** the local pre-commit gate, **When** it runs the script, **Then** the release-feature-set tests and the paused-time tests both run.
2. **Given** CI, **When** the build job and the parallel job each need a part of the suite, **Then** both obtain it through the script rather than from separate hand-written test commands.

---

### User Story 4 - Verified, recorded improvement (Priority: P2)

A reviewer can see in the PR and in ADR-1021 a before/after table that shows the speedup, so the claim is checked, not asserted.

**Why this priority**: #1048 claimed a speedup it did not deliver. The acceptance that #1021 asked for was never recorded.

**Independent Test**: The PR description and ADR-1021 each contain the table, with figures traceable to named CI run IDs.

**Acceptance Scenarios**:

1. **Given** this branch's CI run and a recent `main` run, **When** the table is written, **Then** it lists build time, test time, artifact size and critical path from push to the last required job, for both runs.
2. **Given** ADR-1021, **When** read after merge, **Then** it contains the same table and the run IDs it was taken from.

---

### Edge Cases

- The paused-time job fails while everything else passes: the overall PR must still be blocked, and the failure must be attributable to that job by name.
- A docs-only PR: the existing docs-only fast path still skips the Rust jobs, including any new parallel job, and required checks still report as passing, not missing.
- A new job's name must not become a new required check, and no existing required check name may change.
- A paused-time test is added in a place the selection mechanism does not cover (for example a new module, or an integration test outside `extractor_retry`). The failure mode must be loud, not silent.
- A paused-time test accidentally compiled into the release feature set would pull `test-util` into the release tree. The existing `lint` guard must continue to catch this.
- `--no-run`, `--release` and `--message-format=json` arguments forwarded by the script must keep working for whichever invocation the build job uses.
- The paused-time job cold-compiles tokio and `lcg-core` with the feature, so it takes longer than before. It must finish no later than the slowest existing required job, otherwise it becomes the new critical path.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: The `build-release` job MUST compile and test-compile only the release feature set. It MUST NOT compile anything with the `paused-time-tests` feature.
- **FR-002**: The paused-time build and run MUST occur in a job that runs in parallel with the other post-build jobs. That job MUST NOT depend on the release artifact for its work.
- **FR-003**: The paused-time run MUST execute exactly the lib tests that use tokio's paused clock plus the `extractor_retry` test target, and MUST NOT execute the remaining lib tests.
- **FR-004**: The paused-time job's log MUST show how many tests ran, so the 25 lib tests plus the `extractor_retry` tests are verifiable from the log alone.
- **FR-005**: A newly added paused-time test MUST NOT be silently skipped. Either the selection includes it automatically, or CI fails when a paused-time test exists outside the selection.
- **FR-006**: `scripts/cargo-test-all.sh` MUST remain the single definition of the suite for both CI and the local pre-commit gate, and running it with no arguments MUST still cover both the release-feature-set tests and the paused-time tests.
- **FR-007**: The guard that the release-feature-set test build recompiles no crate already built by `cargo build --release` MUST remain in place and pass.
- **FR-008**: The shipped binary MUST be unchanged. The sha256 check MUST remain in place and pass.
- **FR-009**: `tokio/test-util` MUST NOT appear in the release dependency tree. The `lint` guard that enforces this MUST remain in place and pass.
- **FR-010**: Every test that runs in CI today MUST continue to run in at least one CI job.
- **FR-011**: The names of all required status checks MUST be unchanged, and any new job MUST NOT add a required check or rename an existing one.
- **FR-012**: The docs-only fast path MUST keep working. Docs-only PRs MUST still report passing required checks.
- **FR-013**: The PR description and ADR-1021 MUST each contain a before/after table. It MUST cover build time, test time, artifact size and critical path from push to the last required job. It MUST be measured from this branch's CI run against a recent `main` run, and MUST name the run IDs used.
- **FR-014**: The comments in the workflow and in the script header that describe the two-invocation structure MUST be updated to match the new structure.

### Key Entities

- **Release feature set**: the dependency and feature configuration the shipped binary is built with. It is built by `cargo build --release` and reused by the test compile.
- **Paused-time tests**: the 25 lib unit tests that use tokio's paused clock, plus the `extractor_retry` integration test target. They need the `paused-time-tests` feature, which enables tokio `test-util`.
- **Critical path**: the longest chain of dependent jobs from push to the last required job's completion.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: On this branch's CI run, `build-release` wall time (release build plus test compile) is at or below the pre-#1048 `main` figure of about 11 minutes.
- **SC-002**: On this branch's CI run, push-to-last-required-job time is shorter than the pre-#1048 `main` baseline from runs 47752717140, 47472967154 and 47447700995.
- **SC-003**: The paused-time job's log shows 25 lib tests and the `extractor_retry` tests run and passing, and no other lib tests.
- **SC-004**: The recompile guard, the sha256 check and the `test-util` guard all pass on this branch's CI run.
- **SC-005**: No required check name changes, and no test that ran before this change is absent from the CI runs after it.
- **SC-006**: The before/after table, with run IDs, is present in both the PR description and ADR-1021.

## Assumptions

- The pre-#1048 `main` baseline is the three runs named in the issue (47752717140, 47472967154, 47447700995). The "recent `main` run" for the final table is one of those or a newer green run, identified by ID.
- The `post-test-checks` job, or a new job in the same position, has enough runner time to cold-compile the paused-time build without becoming the new longest job. If it would, the plan addresses that (for example by caching).
- The count "25 lib tests" is current as of this issue. The spec requires the log to show the actual count, not a hard-coded 25.
- Wall-clock figures vary run to run by tens of seconds. "At or below" is judged against the observed range of the baseline runs, not a single run.
- The mechanism for selecting paused-time tests, and for guarding against a new one being skipped, is a Plan-stage decision.

## Out of Scope *(optional)*

- Further speeding up the release build or the rest of the test suite beyond removing the paused-time work from the critical path.
- Changing the lbug cache strategy, the bench workflow, or the integration-test consolidation from #945.
- Changing which tests need a paused clock, or rewriting them to avoid `test-util`.
- Changing required status check names or branch protection.

## Source References *(optional)*

- #1021, PR #1048, ADR-1021, ADR-0341, ADR-0945
- CI runs: 47771695613 (PR #1048); 47752717140, 47472967154, 47447700995 (`main`)
- `.github/workflows/ci.yml`, `scripts/cargo-test-all.sh`, `scripts/assert-test-build-reused.sh`, `crates/core/Cargo.toml` (`paused-time-tests`)
