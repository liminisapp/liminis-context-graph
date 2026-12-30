# Feature Specification: Consolidate integration tests into one binary per crate to cut CI test link time

**Feature Branch**: `fabrik/issue-945`
**Created**: 2026-11-30
**Status**: Specified
**Input**: User description: "CI: consolidate integration tests into one binary per crate to cut the 20-min test link step. CI's `build (release profile)` job takes 24 min on average (10 runs, max 36 min), and every test and e2e job waits for it. Of that, `cargo test --release --no-run` takes 1,240 s (run 46467317563) because the workspace has 158 integration-test binaries (lcg-core 121, lcg-service 31, lcg-eval 6), each recompiling its `tests/common` module and linking separately against the ~87 MB lbug rlib. Proposal: consolidate each crate's integration tests into one test binary (`tests/it/main.rs`, one `mod` per former file), except files that must stay separate (tests that change process environment variables; targets named by `--test` or staged by name in CI, the runbook or the Windows workflow). Acceptance: (1) convert one crate first and post before/after `cargo test --release --no-run` wall times; (2) same tests run with the same passed/ignored counts; (3) CI `build (release profile)` is faster and the `release-build` artifact size before/after is in the PR; (4) CI guards including `scripts/assert-no-compiling.sh` and the six-binary e2e staging step still pass; (5) CLAUDE.md and CONTRIBUTING describe the new layout, how to run one module, and where a new test file goes. Optional afterwards: cache compiled dependencies with `Swatinem/rust-cache`. Out of scope: debug-profile tests, cargo nextest, sccache, runner changes, changing what any test checks."

## Background

CI's `build (release profile)` job averages 24 minutes over 10 runs (max 36 minutes), and every test and e2e job waits for it. GitHub's hosted runners pick jobs up in 2–3 s, so this is build time, not queueing.

In CI run 46467317563 (main) the time splits as follows:

| Step | Time |
|---|---|
| `cargo build --release` | 148 s |
| `cargo test --release --no-run` | **1,240 s** |
| Upload of the full `target/release` artifact | 263 s |

The test-compile step dominates. The workspace has 158 integration-test binaries (lcg-core 121, lcg-service 31, lcg-eval 6). Each is its own crate that recompiles its shared `tests/common` module and is linked separately against everything, including the ~87 MB lbug rlib. Most of the 1,240 s is link time. The large `target/release` artifact also slows the upload here and the download in the `test` job.

A local measurement on macOS arm64 (2026-11-30, scratch branch off `95ebfd85`, not pushed) supports the approach. lcg-core and lcg-service were converted, with each tree built from an empty target directory the way CI does:

| | main | consolidated |
|---|---|---|
| `cargo test --release --no-run` (workspace) | 189 s | **71 s** |
| Test binaries in `target/release/deps` | 166 | **31** |
| `target/release` size | 7.5 GB | **2.5 GB** |
| Rebuild after touching every lcg-core test file | 173–175 s | 60–69 s |
| Tests listed (workspace) / of those `#[ignore]`d | 3,853 / 31 | 3,853 / 31 |

The consolidated run was measured under heavier machine load (load average 47–62 vs about 12), so the comparison is conservative. CI's 1,240 s is on a 4-core Linux runner, so the saving there should be larger. The conversion was mechanical, with no change to any test. It needed a blanket `#![allow(dead_code, unused_imports)]` to build, which must be replaced with something that passes the project's clippy `-D warnings` gate.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Faster CI build job via consolidated test binaries (Priority: P1)

A maintainer or Fabrik stage opens a PR. The CI `build (release profile)` job compiles the workspace's integration tests into one test binary per crate instead of one per file. Files that must stay separate (see Requirements) remain separate. The job finishes much faster, so every downstream test and e2e job starts sooner.

**Why this priority**: This is the whole point of the issue. Every PR pays the 20-minute link step, and the change shrinks the build artifact as well.

**Independent Test**: Run `cargo test --release --no-run` for the converted workspace and compare wall time and binary count with the pre-change tree. Compare the number of tests listed and ignored (`cargo test --release -- --list`) before and after.

**Acceptance Scenarios**:

1. **Given** the converted tree, **When** `cargo test --release` runs, **Then** the total number of tests and the passed and ignored counts equal those of the pre-change tree.
2. **Given** the converted tree, **When** CI's `build (release profile)` job runs, **Then** its duration is materially below the 24-minute historical average and the `release-build` artifact is smaller than before.
3. **Given** the converted tree, **When** the `test` job restores the build artifact, **Then** `scripts/assert-no-compiling.sh` passes (nothing recompiles).

---

### User Story 2 - Measure on one crate before converting the rest (Priority: P1)

Before the whole workspace is converted, one crate is converted and the wall time of `cargo test --release --no-run` for that crate is measured before and after, on the same machine. The numbers are posted on the issue.

**Why this priority**: The issue requires the saving to be shown with measurements before the larger change lands. It is a gate on the rest of the work.

**Independent Test**: The issue carries a comment with before/after wall times for the chosen crate and the machine they were measured on.

**Acceptance Scenarios**:

1. **Given** one converted crate, **When** `cargo test --release --no-run -p <crate>` is timed before and after, **Then** both timings and the machine description are posted on issue #945.

---

### User Story 3 - Tests that need their own process, and targets named by tooling, keep working unchanged (Priority: P1)

Tests that mutate process environment variables, or that rely on process-global state, still run in isolated processes. The e2e and perf binaries that CI, the release runbook and the Windows workflow refer to by name keep their names and invocation.

**Why this priority**: Merging env-mutating tests into one process makes them threads of one process, so an `std::env::set_var` in one file can leak into another and cause flaky or wrong results. Renaming a named target breaks CI staging and the release runbook.

**Independent Test**: List the separate test targets and confirm that each of the named binaries exists and can be run with `cargo test --release -p <crate> --test <name>`. Confirm that no file left in the consolidated binary calls `set_var`/`remove_var`.

**Acceptance Scenarios**:

1. **Given** the converted tree, **When** `cargo test --release -p lcg-core --test real_corpus_e2e` (and each other named target) is run, **Then** it resolves to a standalone binary of the same name.
2. **Given** the converted tree, **When** the CI e2e staging step runs, **Then** it finds all six binaries it stages by name.
3. **Given** the converted tree, **When** `grep -lE 'set_var|remove_var'` is run over the integration-test sources, **Then** every match is a standalone target and none is in the consolidated binary.

---

### User Story 4 - Contributors can find, run and add tests in the new layout (Priority: P2)

A contributor reads CLAUDE.md and CONTRIBUTING and learns where integration tests live, how to run a single module (`cargo test --release -p lcg-core --test it -- <module>::`), where a new test file goes, and when a test must be its own binary.

**Why this priority**: Without documentation, new test files will drift back to one binary per file and undo the saving, or env-mutating tests will be merged into the shared process.

**Independent Test**: A reader following only the docs can add a new test module and run it by module filter, and can tell whether a given new test needs its own binary.

**Acceptance Scenarios**:

1. **Given** the updated docs, **When** a contributor wants to run one former test file, **Then** the documented command runs exactly that module's tests.
2. **Given** the updated docs, **When** a contributor adds a test that sets environment variables, **Then** the docs tell them it must be a standalone binary and how to declare one.

---

### User Story 5 - Optional dependency caching across CI runs (Priority: P3)

After the consolidation lands, the compiled dependency cache (registry plus dependency builds only) is evaluated using `Swatinem/rust-cache`, keyed on `Cargo.lock`, the toolchain and the profile, and measured separately. It is adopted only if it saves more than a few minutes.

**Why this priority**: It is explicitly optional and sequenced after the main change. It must not delay or block the consolidation.

**Independent Test**: A CI run with a warm cache is compared with a cold run; the saving is reported separately from the consolidation's saving.

**Acceptance Scenarios**:

1. **Given** the cache is enabled, **When** the `build (release profile)` job runs warm, **Then** the measured saving is reported separately; if it is under a few minutes the cache is not adopted.
2. **Given** the cache is enabled, **When** CI runs, **Then** build-release is still the only job that builds and the only writer of the lbug cache (ADR-0341), and total cache use fits the 10 GB per-repo Actions cache limit.

---

### Edge Cases

- **Process-global state besides environment variables.** Statics, `OnceLock`, global loggers or similar in a candidate file may assume their own process. Such files must stay standalone or be shown to be safe. The `set_var` grep alone is not sufficient.
- **The env-mutation list may have drifted.** Re-run `grep -lE 'set_var|remove_var' crates/*/tests/*.rs` at the start of the work. The seven lcg-core files named in the issue (`anthropic_gateway_router`, `concurrent_rw_integration`, `dedup_auto_heal_integration`, `embedder_transport`, `identifier_veto_hybrid`, `ipc_parity`, `passage_belief_default_env`) match as of this spec.
- **`#[ignore]`d and sidecar-gated tests** must stay ignored and keep their names so they can still be run by filter. The ignored count (31 in the local measurement) must be unchanged.
- **Relative paths shift one directory level.** Includes and path attributes that reach `src/`, `docs/` or `benches/` from a moved test file need the extra level, and the `tests/common` references must resolve to a single shared declaration.
- **Unused-code warnings.** Merging files can surface `dead_code` and `unused_imports` that were hidden per-binary. The result must pass `cargo clippy --all-targets -- -D warnings` without a blanket crate-level allow.
- **Test-name changes.** Consolidation prefixes test paths with the module name, so any CI step, script or doc that filters tests by full path needs checking.
- **lcg-eval.** It has only 6 test binaries. Whether it is converted is left to the measured benefit; the local trial left it unchanged.
- **Windows workflow.** `socket_service_e2e` is invoked by `windows.yml` and must remain a standalone target.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: Each crate's integration tests that are eligible for consolidation (lcg-core and lcg-service at minimum) are compiled into a single integration-test binary (`tests/it/main.rs` with one module per former file).
- **FR-002**: The following stay as separate, individually named test targets, with their existing target names: the six e2e binaries staged by `ci.yml` (`real_corpus_e2e`, `wal_root_migration` in lcg-core; `mcp_real_corpus_e2e`, `mcp_real_corpus_mutation_e2e`, `mcp_real_corpus_admin_data_e2e`, `mcp_real_corpus_admin_lifecycle_e2e` in lcg-service), `real_corpus_replay_perf` (release runbook step 1) and `socket_service_e2e` (`windows.yml`).
- **FR-003**: Every test file that mutates process environment variables (`set_var` / `remove_var`) stays a separate test binary. As of this spec that is the seven lcg-core files listed under Edge Cases. A file that relies on other process-global state that assumes its own process also stays separate.
- **FR-004**: The consolidated binary has exactly one shared `common` module declaration, and moved files reference it instead of declaring their own copy. Any per-file path attributes that pointed at the old `common` location are removed or adjusted.
- **FR-005**: Relative paths in moved files (`include_str!`, `#[path]` references to benches/docs/src) resolve correctly after the move.
- **FR-006**: Before the full conversion, one crate is converted and its `cargo test --release --no-run` wall time before and after, on the same machine, is posted on issue #945.
- **FR-007**: The consolidated tree runs the same tests as before: the total count of tests and the passed and ignored counts from `cargo test --release` match the pre-change counts, and both sets of counts are posted.
- **FR-008**: `#[ignore]`d and sidecar-gated tests remain ignored and retain their test function names, so they can still be selected by filter.
- **FR-009**: No test's assertions or behaviour change; the change is structural only.
- **FR-010**: The change builds and passes `cargo fmt --all --check`, `cargo test --release` and `cargo clippy --all-targets -- -D warnings`, with no blanket crate-level `allow(dead_code, unused_imports)` used to make it pass.
- **FR-011**: All existing CI guards continue to pass, including `scripts/assert-no-compiling.sh` in the `test` job and the e2e staging step's six named binaries. Workflow, runbook or script changes are limited to what the new layout requires.
- **FR-012**: The PR description reports the `build (release profile)` job duration from the PR's own CI run against the 24-minute historical average, and the `release-build` artifact size before and after.
- **FR-013**: CLAUDE.md and CONTRIBUTING document the new test layout, the command to run one module (`cargo test --release -p lcg-core --test it -- <module>::`), where a new test file goes, and when a test must be its own standalone binary (env mutation, process-global state, named by CI/runbook/Windows workflow).
- **FR-014**: Tests remain in the release profile; no job other than build-release builds (ADR-0341).
- **FR-015** *(optional, separate follow-up in the same issue)*: If dependency caching with `Swatinem/rust-cache` is evaluated, it covers registry and dependency builds only, is keyed on `Cargo.lock`, the toolchain and the profile, and its saving is measured separately from the consolidation. It is adopted only if the saving is more than a few minutes, and must fit ADR-0341 (build-release is the only builder and the only writer of the lbug cache) and the 10 GB per-repo cache limit.

### Key Entities *(if applicable)*

- **Consolidated test binary**: One integration-test target per crate (e.g. `it`) containing one module per former test file.
- **Standalone test target**: A test file kept as its own binary because it mutates process state or is named by tooling.
- **`release-build` artifact**: The `target/release` tree built once by `build-release` and downloaded by the `test` and e2e jobs.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: The number of integration-test binaries in the workspace falls from 158 to roughly 20–35 (the local trial produced 31 test binaries in `target/release/deps`, including non-integration ones).
- **SC-002**: The `cargo test --release --no-run` step in CI falls well below its 1,240 s baseline, and CI's `build (release profile)` job duration is reported in the PR against the 24-minute average. The expected improvement is large given the 189 s → 71 s local result under heavier load.
- **SC-003**: The `release-build` artifact is smaller than before. The local trial went from 7.5 GB to 2.5 GB, and the before/after sizes from CI are in the PR.
- **SC-004**: `cargo test --release` reports identical total, passed and ignored counts before and after the conversion (workspace listing locally: 3,853 tests, 31 ignored; re-measure on the current base), and both sets of counts are posted.
- **SC-005**: All required CI checks on the PR pass, including `scripts/assert-no-compiling.sh` and the six-binary e2e staging step, with no flaky failures attributable to cross-test interference over repeated runs.
- **SC-006**: A before/after timing for one converted crate is posted on issue #945 before the remaining crates are converted.
- **SC-007**: A contributor can run a single former test file's tests using only the documented module-filter command.

## Assumptions

- The test counts in the issue (121/31/6) are as measured by the issue author against `main` at the time; the current numbers of top-level `tests/*.rs` files may differ slightly and are re-counted at the start of the work.
- Consolidation targets lcg-core and lcg-service. lcg-eval (6 binaries) is converted only if the measured benefit justifies it; the local trial left it unchanged.
- The unconverted-binary list (env-mutating files and named targets) is the starting point and is re-verified with the `set_var`/`remove_var` grep and a scan for other process-global state before conversion.
- The binary is named `it` (`tests/it/main.rs`), as written in the issue and the documented module-filter command.
- The measurement on one crate (SC-006) and the full CI numbers (SC-002, SC-003) are produced by the implementer from local runs and the PR's CI run; CI is not waited on by the stage itself.
- Tests that currently pass in isolation also pass as threads of one process once env-mutating files are excluded; any file found otherwise stays standalone rather than being modified.
- The `Swatinem/rust-cache` follow-up is decided separately after the main change and does not block it.

## Out of Scope

- Running tests in the debug profile; tests stay in the release profile (ADR-0341).
- `cargo nextest`, sccache and any runner change; the repository stays on GitHub-hosted runners because it is public.
- Changing what any test checks.

## Source References

- `.github/workflows/ci.yml`: `build-release`, `test` and the e2e jobs
- `docs/adr/0341-build-release-artifacts-once.md`
- `docs/adr/0640-ci-cheap-checks-first-and-fail-fast.md`
- CI run 46467317563 (timings above)
- Local measurement comment on issue #945 (2026-11-30, scratch branch off `95ebfd85`)
