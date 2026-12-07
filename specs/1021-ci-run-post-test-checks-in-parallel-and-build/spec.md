# Feature Specification: CI: run post-test checks in parallel and build tests with the release build's features

**Feature Branch**: `fabrik/issue-1021`
**Created**: 2026-12-07
**Status**: Specified
**Input**: User description (verbatim, quoted so its headings do not nest):

> ## Problem
>
> The critical path of a CI run on `main` is about 25 minutes. Run 47268926737 (0.24.2 merge):
>
> | Stage | Wall | Notes |
> |---|---|---|
> | classify + lint | ~1 min | |
> | `build (release profile)` | 15.1 min | `cargo build --release` 3m19s, `cargo test --release --no-run` 9m32s, upload of `target/release` ~2 min |
> | `test (ubuntu-latest)` | 9.1 min | `cargo test` 5 min, then **serially** R-003 bench 2m05s, bench compile-check 50 s, clippy |
>
> ADR-0945 already cut the integration-test binaries from 158 to 28 (the build was 24 min before it). This issue takes the next three steps.
>
> A cold local `--timings` build of `main` (macOS arm64, 28 cores) splits the test compile's 629 CPU-seconds as:
>
> - 28 integration-test binaries: 371 CPU-s (59%)
> - `lib(test)` / unit-test units: 97 CPU-s
> - **workspace libs and bins compiled a second time with different features: 83 CPU-s**
> - **dependencies compiled a second time: 37 CPU-s** (235 units)
> - dev-only dependencies: 42 CPU-s
>
> On the 4-vCPU runner the test compile is CPU-bound, so CPU-seconds saved come off the wall clock roughly one for one.
>
> ### Why things compile twice
>
> Dev-dependencies change feature sets, so the test build cannot reuse what `cargo build --release` just built:
>
> - lcg-core's dev-dependency `tokio = { features = ["test-util"] }` changes tokio, so everything above it (hyper, reqwest, rmcp, lbug, lcg-core, lcg-eval, lcg-service) builds again;
> - `jsonschema` (dev-dependency) enables `serde_json/float_roundtrip`, plus features on `hashbrown`, `regex-automata`, `num-traits` and `zerocopy`;
> - `criterion` adds more.
>
> A side effect: **the suite and the five e2e jobs do not test the binary we ship.** `cargo test --release --no-run` overwrites `target/release/liminis-context-graph` with the test-featured build, and that is the binary the e2e jobs download. For example, tests parse JSON floats with `float_roundtrip` and the shipped binary does not. The artifact also carries two copies of most rlibs (two 83 MB `liblbug` rlibs and three service binaries), which is part of why it is 2.8 GB.
>
> ## Change
>
> 1. **Move the post-test checks into their own job.** R-003 (`cargo bench --bench dedup_overlap_check`), `cargo check --release --benches -p lcg-core` and `cargo clippy --release -- -D warnings` move out of `test` into a sibling job that also `needs: build-release` and restores the same `release-build` artifact. That job keeps the same no-recompile discipline (FR-006) and fail-fast cancel step as `test` (ADR-0640). Expected saving: about 3 minutes.
> 2. **One feature set for the release build and the test build.** After `cargo build --release`, `cargo test --release --no-run` must compile **no** dependency and **no** workspace lib or bin again: only test targets.
>    - Add a CI guard in `build-release`, in the style of `scripts/assert-no-compiling.sh`, that fails if the test compile shows `Compiling` for a crate the release build already built.
>    - Approach is the Plan stage's choice. Options: move criterion benches and the `jsonschema` contract tests into a separate dev-only workspace crate so their features stop unifying into the test build of lcg-core/service; enable the harmless feature differences in the normal dependencies; or both.
>    - **The shipped binary must not gain `tokio/test-util`.** If the paused-time tests in `tests/it/extractor_retry.rs` need it, find another way (the `src/` unit tests use it under `cfg(test)` and are unaffected).
>    - **Any feature the shipped binary does gain** (for example `serde_json/float_roundtrip`) is listed in the PR with what it changes at run time.
>    - Expected saving: about 2 minutes, a smaller artifact, and e2e jobs that run the build we ship.
> 3. **Measure, then decide on the remaining standalone binaries.** Record in the PR a `--timings` report of the test compile after (2). The heaviest standalone lcg-core binaries (`ipc_parity` 37 s, `dedup_auto_heal_integration` 28 s, `concurrent_rw_integration` 27 s, `search_min_score_unset`/`_configured` 25+24 s, `passage_belief_default_env` 23 s, local CPU-s) are standalone under ADR-0945 rule 2 (env vars or once-per-process state). Folding them into `it` is out of scope here; report the numbers so a follow-up can decide.
>
> ## Constraints
>
> - ADR-0341 stands: `build-release` is the only job that builds.
> - No `Swatinem/rust-cache` or sccache. It would save about 1 minute (dependencies are about 1 minute of the release build), below ADR-0945's "more than a few minutes" bar, and was removed in `b517fcab` for cache races.
> - Required status check names (`test (ubuntu-latest)`, `changelog fragments`) don't change. The new job is not required unless the PR says why it should be.
> - Tests stay in the release profile.
> - No change to `release.yml` or `windows.yml` beyond what the feature change needs to build.
>
> ## Acceptance criteria
>
> 1. On a code PR, the `test` job's steps after `cargo test` are only the leak check, FR-006 and fail-fast; R-003, bench check and clippy run in the new job, in parallel.
> 2. The new CI guard passes: the test compile builds only test targets. Show in the PR that it fails on `main` before the change.
> 3. The binary the e2e jobs download is byte-identical to the one `cargo build --release` produced in the same job (`sha256sum` in the job log), or the PR explains why it cannot be.
> 4. `cargo tree -e features` for the shipped binary has no `test-util`. Any feature it gains is listed in the PR.
> 5. Report the before/after for one code PR: `build (release profile)` wall time, `test` wall time, artifact size, and the critical path from push to last job.
> 6. Full suite and all e2e jobs pass. ADR-0341 and ADR-0945 are amended or a new ADR records the change. Changelog fragment under "Internal" (or none, if CI-only changes take none: follow CONTRIBUTING).
>
> ## Out of scope
>
> - Folding standalone test binaries into `it` (follow-up after the measurement in step 3).
> - Runner changes; caching across runs; Windows and macOS release jobs.
>
> ## References
>
> ADR-0341, ADR-0640, ADR-0945, ADR-0322; `.github/workflows/ci.yml` (`build-release`, `test`); `scripts/assert-no-compiling.sh`; commit `b517fcab` (rust-cache removal).

## Background

The critical path of a CI run on `main` is about 25 minutes (run 47268926737, the 0.24.2 merge): classify and lint take about 1 minute, `build (release profile)` 15.1 minutes, and `test (ubuntu-latest)` 9.1 minutes. ADR-0945 already cut the integration-test binaries from 158 to 28; this issue takes the next steps on the same path.

Two things lengthen that path:

1. **Post-test checks run serially inside `test`.** After `cargo test` (5 minutes), the R-003 correctness bench (about 2m05s), the bench compile-check (about 50 s) and clippy run one after another. They are independent of each other and of the test run, and they need only the already-built artifact.
2. **The test build recompiles things the release build already built.** A cold local `--timings` build splits the test compile's 629 CPU-seconds into 371 for the 28 integration-test binaries, 97 for unit-test units, 42 for dev-only dependencies, **83 for workspace libs and bins compiled a second time with different features**, and **37 for dependencies compiled a second time** (235 units). The cause is that dev-dependencies change feature sets: lcg-core's `tokio` `test-util` feature, `jsonschema` (which enables `serde_json/float_roundtrip` and features on `hashbrown`, `regex-automata`, `num-traits`, `zerocopy`), and `criterion`. On the 4-vCPU runner this compile is CPU-bound, so CPU-seconds saved come off the wall clock roughly one for one.

The double compile also has a correctness cost. `cargo test --release --no-run` overwrites `target/release/liminis-context-graph` with the test-featured build, and that overwritten binary is what the five e2e jobs download. So the suite and the e2e jobs do not exercise the binary that ships; for example, tests parse JSON floats with `float_roundtrip` and the shipped binary does not. The uploaded artifact also holds two copies of most rlibs (two 83 MB `liblbug` rlibs, three service binaries), which is part of why it is 2.8 GB.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Post-test checks run in parallel with the test job (Priority: P1)

A contributor pushes a code PR. R-003, the bench compile-check and clippy start as soon as the release build finishes, alongside the test job, instead of queuing behind it.

**Why this priority**: It is self-contained, low risk, and removes about 3 minutes from the critical path without touching the build.

**Independent Test**: Open a code PR and inspect the run. The `test` job's steps after `cargo test` are only the leak check, the no-recompile guard (FR-006) and the fail-fast cancel step. A sibling job runs R-003, the bench check and clippy, and both jobs start from the same upstream job.

**Acceptance Scenarios**:

1. **Given** a code PR whose build succeeds, **When** CI runs, **Then** the post-test checks job and `test` start at the same time and neither waits on the other.
2. **Given** R-003, the bench check or clippy fails, **When** the new job reports, **Then** the PR is blocked or cancelled by the same fail-fast mechanism that applies to `test`, and the failing check is identifiable by name.
3. **Given** the new job runs, **When** it restores the build artifact, **Then** it compiles no dependency or workspace crate that `build-release` already built.

---

### User Story 2 - The tests and e2e jobs run against the binary that ships (Priority: P1)

A maintainer wants CI evidence about the binary that ends up in a release. The binary the e2e jobs download is the one `cargo build --release` produced, not a test-featured rebuild.

**Why this priority**: It closes a real correctness gap (tests and e2e exercise something other than the shipped feature set) and is the precondition for the build-time saving.

**Independent Test**: In one `build-release` job log, compare the `sha256sum` of `target/release/liminis-context-graph` taken right after `cargo build --release` with one taken after the test compile and when the artifact is restored in an e2e job. They match. `cargo tree -e features` for the shipped binary shows no `test-util`.

**Acceptance Scenarios**:

1. **Given** `build-release` has run `cargo build --release` then `cargo test --release --no-run`, **When** the two hashes of the service binary are compared, **Then** they are identical.
2. **Given** an e2e job downloads the artifact, **When** its binary is hashed, **Then** the hash equals the one logged after `cargo build --release`.
3. **Given** the shipped binary's resolved feature tree, **When** it is listed, **Then** it contains no `test-util` feature of `tokio`.

---

### User Story 3 - The test compile builds only test targets, and a guard enforces it (Priority: P1)

After `cargo build --release`, the test compile reuses every dependency and every workspace lib and bin. A CI guard fails the job if a future change reintroduces a double compile.

**Why this priority**: The guard keeps the saving from silently regressing. Without it the feature-unification problem returns the next time someone adds a dev-dependency.

**Independent Test**: Run the guard against `main` as it is today: it fails and names the recompiled crates. Run it on the PR branch: it passes, and the test-compile log shows `Compiling` only for test targets.

**Acceptance Scenarios**:

1. **Given** the current `main`, **When** the guard inspects the test compile, **Then** it fails and lists crates that were compiled twice.
2. **Given** the change is applied, **When** the guard inspects the test compile, **Then** it passes.
3. **Given** a later PR adds a dev-dependency that alters a shared dependency's features, **When** `build-release` runs, **Then** the guard fails and names the affected crate.

---

### User Story 4 - The result is measured and reported (Priority: P2)

A reviewer can see what the change bought and what remains, so a follow-up on the standalone test binaries can be decided with data.

**Why this priority**: It does not change behaviour, but acceptance depends on it and it feeds the next decision.

**Independent Test**: The PR description contains the before/after table and the timings report.

**Acceptance Scenarios**:

1. **Given** the PR, **When** a reviewer reads it, **Then** it reports for one code PR before and after: `build (release profile)` wall time, `test` wall time, artifact size, and the critical path from push to last job.
2. **Given** the PR, **When** a reviewer reads it, **Then** it includes a `--timings` report of the test compile after the change, including per-binary numbers for the heaviest standalone lcg-core binaries, and states the follow-up decision is deferred.
3. **Given** the shipped binary gains any feature, **When** a reviewer reads the PR, **Then** each such feature is listed with what it changes at run time.

---

### Edge Cases

- **Paused-time tests**: the tests in `tests/it/extractor_retry.rs` may depend on `tokio/test-util`. The shipped binary must still not gain it, so those tests need another mechanism. `src/` unit tests that use it under `cfg(test)` are unaffected.
- **Harmless feature differences**: if a feature is enabled in the normal dependencies so the two builds agree (for example `serde_json/float_roundtrip`), the shipped binary changes at run time (more exact float parsing, perhaps slightly slower). That must be disclosed and judged not to alter wire behaviour for the Electron client.
- **Guard false positives**: a crate may legitimately compile again when a test target itself is built (build scripts, proc-macros for tests). The guard must distinguish test targets from libs, bins and dependencies already built, and must give a clear message naming the crate when it fails.
- **Docs-only PRs**: the existing docs-only fast path (ADR-0322) skips the Rust jobs. The new job must also skip, and `test (ubuntu-latest)` must still report as passing.
- **Fail-fast**: with checks now in two parallel jobs, a failure in either must still cancel the run as ADR-0640 describes, and the cancel step must not cancel the run because the sibling is merely still running.
- **Required checks**: the new job must not become a required check unless the PR says why, and renaming `test (ubuntu-latest)` or `changelog fragments` would break branch protection.
- **Standalone test binaries**: tests that must remain standalone under ADR-0945 (env vars, once-per-process state) must keep working after any change to how dev-dependencies are organised.
- **Other consumers of the build**: `release.yml`, `windows.yml` and the benches workflow must continue to build after any dependency or feature reorganisation.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: R-003 (`dedup_overlap_check`), the lcg-core bench compile-check and the release-profile clippy run in a job separate from `test`, which depends on `build-release` and restores the same `release-build` artifact.
- **FR-002**: The new job and `test` run concurrently; neither depends on the other.
- **FR-003**: The new job keeps the no-recompile discipline (FR-006) that `test` has, and the same fail-fast cancel behaviour (ADR-0640).
- **FR-004**: After the change, the `test` job's steps following `cargo test` are only the leak check, the FR-006 no-recompile check and the fail-fast step.
- **FR-005**: After `cargo build --release`, `cargo test --release --no-run` compiles no dependency and no workspace lib or bin again; only test targets compile.
- **FR-006**: `build-release` includes a guard, in the style of `scripts/assert-no-compiling.sh`, that fails the job if the test compile reports `Compiling` for any crate the release build already built, and names the offending crate(s).
- **FR-007**: The shipped binary's feature tree does not include `tokio/test-util`. Tests that need paused time obtain it by a means that does not add that feature to the shipped build.
- **FR-008**: Any feature the shipped binary gains as a result of the change is listed in the PR, with what it changes at run time.
- **FR-009**: The service binary the e2e jobs download is byte-identical to the one `cargo build --release` produced in the same job, with both `sha256sum` values in the job log; if identity cannot be achieved the PR explains why.
- **FR-010**: ADR-0341 holds: `build-release` remains the only job that builds. No dependency cache action (`Swatinem/rust-cache`, sccache) is introduced.
- **FR-011**: The required status check names `test (ubuntu-latest)` and `changelog fragments` are unchanged. The new job is not made required unless the PR states the reason.
- **FR-012**: Tests continue to run in the release profile.
- **FR-013**: `release.yml` and `windows.yml` are unchanged except where the feature or dependency reorganisation requires it to keep building.
- **FR-014**: The PR records a `--timings` report of the test compile after FR-005 is achieved, including the per-binary numbers for the heaviest standalone lcg-core binaries (`ipc_parity`, `dedup_auto_heal_integration`, `concurrent_rw_integration`, `search_min_score_unset`/`_configured`, `passage_belief_default_env`).
- **FR-015**: The PR records, for one code PR before and after: `build (release profile)` wall time, `test` wall time, artifact size, and the critical path from push to last job.
- **FR-016**: The PR shows that the FR-006 guard fails on `main` before the change and passes after.
- **FR-017**: ADR-0341 and ADR-0945 are amended, or a new ADR records the change; a changelog fragment under "Internal" is added unless CONTRIBUTING says CI-only changes take none.
- **FR-018**: The full test suite and all e2e jobs pass after the change, and the coverage of the existing tests (contract schema checks, benches) is not reduced by the reorganisation.

### Key Entities *(if applicable)*

- **`build-release` job**: the only job that compiles; produces the `release-build` artifact.
- **`test (ubuntu-latest)` job**: runs the suite against the restored artifact; required status check.
- **Post-test checks job (new)**: runs R-003, the bench compile-check and clippy against the restored artifact.
- **`release-build` artifact**: the uploaded `target/release` contents used by `test`, the new job and the e2e jobs.
- **No-recompile guard**: the script that checks a compile log for recompilation of already-built crates.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: On a code PR, the post-test checks run in parallel with `test`, and the `test` job's wall time falls by roughly 3 minutes (the serial R-003, bench-check and clippy time), reported in the PR.
- **SC-002**: The `build (release profile)` wall time falls by roughly 2 minutes (the double-compile CPU time on the 4-vCPU runner), reported in the PR.
- **SC-003**: The uploaded artifact is measurably smaller than the current 2.8 GB, with before and after sizes reported.
- **SC-004**: The critical path from push to last job on a code PR is shorter than the 25 minutes measured on `main`, with before and after reported for one PR.
- **SC-005**: The binary hash logged after `cargo build --release` equals the hash of the binary the e2e jobs run, in the same run.
- **SC-006**: The no-recompile guard fails on `main` before the change and passes after; the test compile log shows no `Compiling` line for a pre-built lib, bin or dependency.
- **SC-007**: `cargo tree -e features` for the shipped binary contains no `test-util`, and the PR lists any feature it newly contains.
- **SC-008**: The full suite and all five e2e jobs pass with no reduction in the set of tests run, and the required checks still report under their existing names.

## Assumptions

- The wall-clock figures in the issue (build 15.1 min, test 9.1 min, expected savings of about 3 and 2 minutes) are estimates; acceptance rests on the measured before/after in the PR, not on hitting them exactly.
- Choosing between moving criterion benches and the `jsonschema` contract tests into a dev-only workspace crate, enabling harmless features in normal dependencies, or both, is for the Plan stage. This spec fixes the outcome, not the mechanism.
- Enabling `serde_json/float_roundtrip` in the shipped binary is acceptable if it is disclosed and shown not to change the IPC wire behaviour; moving the `jsonschema` tests out is the alternative. This is a Plan-stage trade-off.
- The new job is not a required check by default; it is still visible and fails the PR through the existing fail-fast mechanism rather than through branch protection.
- A changelog fragment under "Internal" is added unless CONTRIBUTING exempts CI-only changes; the Plan stage checks which applies. A change that alters the shipped binary's features means a fragment is needed.
- The standalone test binaries stay standalone in this change (ADR-0945 rule 2).
- The "before" numbers come from the CI runs on `main` or a comparable PR, and the "after" numbers from CI on this PR's branch.

## Out of Scope *(optional)*

- Folding the standalone test binaries into the `it` binary (a follow-up that uses the FR-014 measurement).
- Runner changes, caching across runs, `Swatinem/rust-cache` or sccache.
- Windows and macOS release jobs, and changes to `release.yml` / `windows.yml` beyond what the feature change needs to keep building.
- Changing which tests run, or moving tests out of the release profile.

## Source References *(optional)*

- ADR-0341 (build-release is the only building job), ADR-0640 (fail-fast pre-gate and cancel), ADR-0945 (consolidated integration-test binaries), ADR-0322 (docs-only fast path)
- `.github/workflows/ci.yml` (`build-release`, `test`), `scripts/assert-no-compiling.sh`
- Commit `b517fcab` (rust-cache removal)
- CI run 47268926737 (0.24.2 merge), the baseline timings
