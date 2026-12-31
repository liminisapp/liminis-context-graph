# ADR-0945: Consolidated Integration-Test Binaries

**Status**: Accepted
**Date**: 2026-11-30
**Amended by**: [ADR-1021](1021-one-feature-set-for-release-and-test-builds.md) — rule 2 gains a reason (a test needing a cargo feature that must not unify into the main build, e.g. `extractor_retry` and `paused-time-tests`), and the suite is run through `scripts/cargo-test-all.sh`.
**Issue**: #945 (builds on [ADR-0341](0341-build-release-artifacts-once.md); cf. the opposite
direction for benches in ADR-0316)

## Context

`build (release profile)` averaged 24 minutes (max 36), and every test and e2e job waits for it.
In run 46467317563, `cargo test --release --no-run` took 1,240 s of it. Each `tests/*.rs` file is its
own crate: 158 binaries (lcg-core 121, lcg-service 31, lcg-eval 6), each recompiling `tests/common`
and linking separately against the ~87 MB lbug rlib. The full `target/release` tree was also uploaded
as the `release-build` artifact (263 s) and downloaded by every downstream job.

## Decision

1. **One integration-test binary per crate for lcg-core and lcg-service**: `tests/it/main.rs` (target
   `it`, auto-discovered by Cargo, no `[[test]]` entry) with one `mod` per former file. `common` is
   declared exactly once in `main.rs`; moved files use `use crate::common;`. lcg-core moved
   `tests/common/` to `tests/it/common/`; lcg-service keeps `tests/common/` because five standalone
   targets share it, and `it/main.rs` declares it with `#[path = "../common/mod.rs"]`.
2. **A test stays a standalone `tests/<name>.rs` binary when**
   - it calls `set_var`/`remove_var` (the process environment is shared by every module in `it`);
   - it relies on once-per-process state (`lcg_core::search_config::install` makes
     `search_min_score_configured` and `search_min_score_unset` order-dependent in one process);
   - it is named by tooling (`ci.yml` stages six binaries by name; the release runbook runs
     `--test real_corpus_replay_perf`; `windows.yml` runs `--test socket_service_e2e`).

   That is 12 standalone files in lcg-core (109 modules in `it`) and 5 in lcg-service (26 modules).
3. **lcg-eval is unchanged** (six binaries; the saving is small).
4. **No crate-level `allow(dead_code, unused_imports)`** in `main.rs`; `common/mod.rs` keeps its
   existing module-scoped `allow(dead_code)`.
5. Tests stay in the release profile and only `build-release` builds (ADR-0341).

The layout rules are documented in CLAUDE.md and CONTRIBUTING.md ("Integration test layout").

## Consequences

- Far fewer binaries to link, and a much smaller `release-build` artifact. Measurements are in the PR.
- Test paths gain a module prefix: select one former file with
  `cargo test --release -p lcg-core --test it -- <module>::`.
- All modules of a crate now share one process. An `abort` or hang in one test takes down the whole
  `it` run rather than one file; a flaky or order-dependent module should be moved back to a
  standalone file and listed here. If lbug's per-`Db::open()` address-space mapping or one long-lived
  process ever causes trouble in CI, split `it` by area (`it_wal`, `it_search`, ...) rather than going
  back to a binary per file.
- New test files go in `tests/it/` plus a `mod` line. A top-level `tests/<name>.rs` recreates the
  per-file link cost; there is no automated guard (a possible follow-up).

## Follow-up (not in this change)

Caching compiled dependencies with `Swatinem/rust-cache` (registry plus dependency builds only, keyed
on `Cargo.lock`, toolchain and profile) needs real CI runs to measure and is adopted only if it saves
more than a few minutes. It must keep `build-release` the only builder and the only writer of the lbug
cache (ADR-0341) and fit the 10 GB per-repo Actions cache limit.
