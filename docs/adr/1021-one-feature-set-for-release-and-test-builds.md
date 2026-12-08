# ADR-1021: One Feature Set for the Release and Test Builds, and Post-Test Checks in Parallel

**Status**: Accepted
**Date**: 2026-12-07
**Issue**: #1021 (amends [ADR-0341](0341-build-release-artifacts-once.md) and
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
     `cargo test --workspace` (release features, reuses `cargo build --release`) and invocation 2
     `cargo test -p lcg-core --features paused-time-tests --lib --test extractor_retry`, a bounded second
     pass that recompiles lcg-core's lib and the crates whose features differ under that narrower package
     selection (tokio's reverse-dependency closure, plus `syn`, `serde` and friends, because
     lcg-service/lcg-eval enable features such as `syn/visit-mut` and `serde/rc` that `-p lcg-core`
     does not), and selects neither lcg-service nor lcg-eval. The `--timings` report decides whether to
     resolve it as `--workspace` instead. `build-release`, `test` and the local pre-commit gate all call it.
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
     `Compiling lcg-core` for legitimate test units. Invocation 2 allows every release-set crate except
     lcg-service and lcg-eval, which it does not select. The R-003 bench compile in `post-test-checks` runs the same guard. Self-tested in `lint`.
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
- The second invocation is not free: the saving is smaller than "no double compile at all".

## Not done

- No `Swatinem/rust-cache` or sccache (ADR-0341 holds: `build-release` is the only builder).
- Folding the remaining standalone lcg-core binaries into `it` is deferred; the `--timings` numbers
  are in the PR.
