# ADR-1021: One Feature Set for the Release and Test Builds, and Post-Test Checks in Parallel

**Status**: Accepted
**Date**: 2026-12-07
**Issue**: #1021, amended by #1058 (amends [ADR-0341](0341-build-release-artifacts-once.md) and
[ADR-0945](0945-consolidated-integration-test-binaries.md); keeps
[ADR-0640](0640-ci-cheap-checks-first-and-fail-fast.md)'s fail-fast and
[ADR-0322](0322-ci-docs-only-fast-path.md)'s docs-only fast path)

## Context

The critical path of a CI run on `main` was ~25 minutes (run 47268926737): `build (release profile)`
15.1 min, then `test (ubuntu-latest)` 9.1 min. Two things lengthened it.

1. **Post-test checks ran serially inside `test`.** After `cargo test` (5 min), the R-003 bench
   (2m05s), the bench compile-check (50 s) and clippy ran one after another although they are
   independent of the suite and need only the restored artifact.
2. **The test compile rebuilt what the release build had built.** Dev-dependencies change feature
   sets under Cargo's resolver: `tokio/test-util` (lcg-core dev-dependency), `serde_json/float_roundtrip`
   (via `jsonschema`), and features on `hashbrown`, `num-traits` and `regex-automata`. So
   `cargo test --release --no-run` recompiled tokio and everything above it (hyper, reqwest, rmcp,
   lbug, lcg-core, lcg-service, lcg-eval): 83 CPU-s of workspace code and 37 CPU-s of dependencies on a
   629 CPU-s test compile, CPU-bound on the 4-vCPU runner.

   It also meant the suite and the six e2e jobs did **not** test the binary that ships:
   `cargo test --no-run` overwrote `target/release/liminis-context-graph` with the test-featured build,
   and that is the file the e2e jobs download. The artifact carried two copies of most rlibs.

## Decision

1. **`post-test-checks` job** (`bench + clippy (ubuntu-latest)`): R-003, `cargo check --release
   --benches --workspace` and `cargo clippy --release -- -D warnings` moved out of `test` into a
   sibling job that `needs: [changes, build-release]`, restores the same `release-build` artifact,
   and has the same `if:` (ADR-0322) and fail-fast cancel step (ADR-0640). `test` ends with the
   leak check, the no-recompile guard and fail-fast. The new job is **not** a required check: branch
   protection names `test (ubuntu-latest)` and `changelog fragments`, which keep their names. A failure
   still cancels the run through fail-fast.
2. **One feature set.**
   - `serde_json/float_roundtrip` is enabled in the workspace `serde_json` entry (the shipped
     binary gains it).
   - `hashbrown`, `num-traits` and `regex-automata` are pinned, with the dev tree's features, as
     explicit dependencies of `lcg-core` (the shipped binary gains them).
   - `tokio/test-util` is **not** added to any shipped build. It becomes the opt-in lcg-core feature
     `paused-time-tests`, used by the 25 `start_paused` unit tests in `src/` (gated with `cfg(feature)`;
     an `#[ignore]`d stub in each module makes the skip visible) and by `tests/extractor_retry.rs`,
     which moved out of `it` into a standalone binary with `required-features`. `extractor_retry`'s
     stub server helpers moved to `tests/it/extractor_stub.rs`, shared with `extractor_retry_graph`.
   - `scripts/cargo-test-all.sh` is the one definition of the suite: invocation 1
     `cargo test --workspace` (release features, reuses `cargo build --release`) and a second,
     paused-time pass (invocations 2 and 3 since #1058, see "Amendment" below) that recompiles lcg-core's lib and the crates whose features differ under that narrower package
     selection (tokio's reverse-dependency closure, plus `syn`, `serde` and friends, because
     lcg-service/lcg-eval enable features such as `syn/visit-mut` and `serde/rc` that `-p lcg-core`
     does not), and selects neither lcg-service nor lcg-eval. The `--timings` report decides whether to
     resolve it as `--workspace` instead. `build-release`, `test`, the `paused-time` job and the local
     pre-commit gate all call it.
   - `build-release` normalises `target/release` mtimes between `cargo build --release` and the test
     compile (the same stamp `test` and the e2e jobs apply after restoring the artifact). Found on the
     first CI run: lbug's build script declares `rerun-if-changed` on the prebuilt-bundle directory it
     unpacks during its own run, so that directory is newer than cargo's recorded build time and the next
     cargo invocation rebuilds lbug and everything above it (`Dirty lbug: the file ... has changed`), with
     identical features. The guard compares package name *and version*, since a dev-only copy of a crate at
     another version (getrandom 0.3 next to the release set's 0.2 and 0.4) is not a recompile.
3. **Guards.**
   - `scripts/assert-test-build-reused.sh` reads the `--message-format=json` stream of the test
     compile and fails, naming the packages, on any non-fresh `compiler-artifact` that is not a test,
     bench or example target and whose package is in the release set
     (`cargo tree -e normal,build`). A log grep for `Compiling` cannot do this: cargo prints
     `Compiling lcg-core` for legitimate test units. (As first shipped, invocation 2 was checked too, with
     every release-set crate allowed except lcg-service and lcg-eval; since #1058 it does not run in
     `build-release`, so only invocation 1 is.) The R-003 bench compile in `post-test-checks` runs the same guard. Self-tested in `lint`.
   - `lint` asserts that `cargo tree -e normal,build,features` contains no `test-util`.
   - `build-release` logs `sha256sum target/release/liminis-context-graph` after `cargo build
     --release` and after the test compile and fails if they differ; the value is a job output and each
     e2e job recomputes it after download and fails on a mismatch.
4. **ADR-0945 rule 2 gains a reason** for a standalone `tests/<name>.rs`: it needs a cargo feature
   that must not unify into the main test build.

## Shipped-binary run-time effects (FR-008)

- `serde_json/float_roundtrip`: JSON floats (IPC, WAL, embeddings) parse round-trip-exact instead of
  with the fast approximate parser (which can be 1 ULP off). Slightly slower parsing. No wire
  format change, no change to what is emitted; raw-socket clients (the Electron app via
  `graphiti_service.py`) are unaffected.
- `hashbrown` (`default`: default-hasher, inline-more, allocator-api2, equivalent, raw-entry),
  `num-traits` (`std`), `regex-automata` (`dfa-search`, `nfa`, `perf`): crate-internal
  implementation paths; no behavioural change visible through the IPC. They add a little to the
  compile time and size of the shipped binary.

## Consequences

- The tests and e2e jobs run the binary that ships, and the artifact no longer holds two feature
  variants of the dependency graph.
- Plain `cargo test` skips 37 tests: 35 use paused time and 2 more sit in the same binary. The 25
  paused-time unit tests in `src/` compile out, with one `ignored` stub per module (4) marking where;
  the `extractor_retry` binary (12 tests, 10 of them paused-time) is not built at all
  (`required-features`) and shows nothing. The documented gate is `scripts/cargo-test-all.sh`.
- Adding a dev-dependency that changes a shared dependency's features fails `build-release`'s guard,
  naming the crate; the fix is to pin the same features in a normal dependency or isolate the
  dev-dependency.
- The second pass is not free: the saving is smaller than "no double compile at all". As first shipped
  it sat in `build-release` and made the critical path longer, not shorter; see the amendment.

## Not done

- No `Swatinem/rust-cache` or sccache (ADR-0341 holds: `build-release` is the only builder).
- Folding the remaining standalone lcg-core binaries into `it` is deferred; the `--timings` numbers
  are in the PR.

## Amendment (#1058): the paused-time pass moves off the critical path

PR #1048 delivered the safety half of this ADR (the shipped binary is the tested binary, no `test-util`
in the release tree) but not the speed half. Its second invocation recompiled tokio's closure and
lcg-core's lib-test target with `paused-time-tests` **inside `build-release`**, the job every
downstream job waits on, and then reran all ~1,4xx lib tests although only 25 plus `extractor_retry`
need the feature.

1. **`build-release` compiles only the release feature set.** It runs `scripts/cargo-test-all.sh
   --only=suite --release --no-run`; the recompile guard (invocation 1 only), the sha256 check and the
   `lint` `test-util` guard are unchanged. `test` runs `--only=suite` too, so its `assert-no-compiling`
   check no longer has a second pass whose outputs would have to ride in the artifact.
2. **A parallel `paused-time tests (ubuntu-latest)` job** `needs: [changes, lint]`, takes nothing from
   `build-release`, and runs `--only=paused`: a cold debug build of the paused feature set, then the
   tests. A different feature set reuses nothing from `target/release`, so a fresh job loses nothing
   by not restoring it (this is the one deliberate exception to ADR-0341's "only `build-release`
   builds"). It stages OpenSSL (ADR-0550) and prefetches the lbug prebuilt with retries (ADR-0690),
   so a second job downloading it adds no flake surface.
3. **Only the paused tests run.** `--only=paused` is two invocations, because cargo forwards a test
   filter to every selected binary and would filter `extractor_retry` out: the lib with the filter
   `::paused_time::`, then `--test extractor_retry`. The 25 unit tests moved into a
   `#[cfg(feature = "paused-time-tests")] mod paused_time` inside each of the four `mod tests`
   (`consolidation`, `deadline`, `llm_retry`, `ordered`); the per-test `cfg` lines went. A name prefix
   was rejected because it renames 25 tests without making the grouping structural; an integration-test
   target is impossible because the tests use private items through `super::*`.
4. **A paused test cannot be silently skipped.** `scripts/assert-paused-time-coverage.sh` (self-tested in
   `lint`) compares the job's log with the source: the lib's `running N tests` must equal the number of
   `#[tokio::test(... start_paused ...)]` attributes in `crates/core/src`, `extractor_retry`'s must equal
   its test attributes, every `#[cfg(feature = "paused-time-tests")]` attribute must guard
   `mod paused_time`, and zero-test or missing binaries fail. It prints both numbers, so the counts are
   in the job log. A `start_paused` test in an always-compiled target (`tests/it/`) already fails to
   compile without `test-util`.
5. **`test (ubuntu-latest)` `needs` the new job** and requires its success in its `if:`. The required
   check keeps its name, a failure in the paused job deterministically stops it from passing whichever
   job finishes first, and the paused job's fail-fast step (ADR-0640) cancels the run. No new required
   check and no branch-protection change. The job only has to finish before `build-release` (~11-13
   min), not before `test`, to add nothing to the critical path.
6. **The local gate is unchanged in scope and shorter.** No `--only` runs everything, and the paused
   lib pass no longer reruns the other lib tests.

### Measurements

Baselines are the three `main` runs before #1048 (47752717140, 47472967154, 47447700995). Step times
for the baselines are from the issue; job times are from `gh run view`. "Critical path" is the sum of
the dependent jobs' own durations (`lint` + `build-release` + `test`), so runner-queue gaps between
jobs (6m51 between `build-release` and `test` in run 47771695613) are reported separately and do not
count. "Build + test compile" is the steps-only figure the issue's "about 11 minutes" refers to;
`build-release` job wall time also includes caches, staging, the extension bundle and uploads.

| | `main`, pre-#1048 (3 runs) | PR #1048 (47771695613) | this change |
|---|---|---|---|
| `cargo build --release` | 2m38 to 2m54 | 3m17 | 2m42 |
| test compile (`--no-run`, in `build-release`) | 7m35 to 8m08 | 10m35 | 5m57 |
| build + test compile | about 10m13 to 11m02 | 13m52 | 8m39 |
| `build-release` job wall time | 12m36, 12m49, 13m05 | 16m29 | 10m44 |
| `test` job | 9m53 to 12m58 (`cargo test` step 4m50 to 6m43) | 9m07 (`cargo test` step 8m15) | 7m33 (`cargo test` step 6m13) |
| `paused-time` job (compile / run) | n/a | n/a | 1m03 / 3s (job 1m26) |
| `release-build` artifact size | expired | expired | 1.15 GiB (1,236,685,600 bytes) |
| critical path (`lint` + `build-release` + `test`) | 25m56 (47752717140), 24m57 (47472967154), 23m23 (47447700995) | 25m59 | 18m43 |
| push to last required job (queue gaps included) | 23m51, 25m21, 26m26 | 33m17 | 19m29 |

The "this change" column is from this PR's CI run 48169146810 (head `82cb9d6`). Step times are from the
job logs' step start and end timestamps, and job times from `gh run view`. `lint` took 26s in that run
(22s, 17s, 25s on the three baselines and 23s on 47771695613), which is included in the critical-path
row. "Push to last required job" is the run's creation to the end of its last job, `test`. The
`paused-time` job finished 9m18 before `build-release` did, so `test`'s `needs` edge on it added no wait.
The `release-build` artifact sizes for the four earlier runs are "expired": the artifact listing
(`gh api repos/<owner>/<repo>/actions/runs/<id>/artifacts`) is empty for each of them.
