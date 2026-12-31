#!/usr/bin/env bash
# The full test suite, as the single source of truth for CI and the local pre-commit gate
# (#1021, ADR-1021; split across two CI jobs by #1058).
#
# Three cargo invocations, in two groups, because of one feature that must not unify into the
# main build:
#
#   suite   1. `cargo test --workspace`: everything, with the release feature set. This is the
#              invocation that must reuse `cargo build --release` (no dependency and no
#              workspace lib/bin recompiled; see scripts/assert-test-build-reused.sh). Tests
#              that need tokio's paused clock compile out of it, and `tests/extractor_retry.rs`
#              is skipped via `required-features`.
#   paused  2. `cargo test -p lcg-core --features paused-time-tests --lib -- ::paused_time::`:
#              the 25 `start_paused` unit tests (tokio `test-util`). They live in a
#              `#[cfg(feature = "paused-time-tests")] mod paused_time` inside each `mod tests`
#              that has them, so the `::paused_time::` filter selects exactly them and not the
#              other ~1,4xx lib tests.
#           3. `cargo test -p lcg-core --features paused-time-tests --test extractor_retry`:
#              the paused-time integration target. It is its own invocation because cargo
#              forwards the test filter to every selected binary, which would filter
#              `extractor_retry` out entirely.
#
# The paused group recompiles tokio's reverse-dependency closure and lcg-core's lib test target
# with `test-util`. It selects neither lcg-service nor lcg-eval, so the shipped service binary is
# untouched. CI runs it in its own `paused-time` job, in parallel with `build-release`, so that
# recompile is off the critical path; `scripts/assert-paused-time-coverage.sh` checks its log so a
# paused test added outside `paused_time` fails CI instead of being skipped.
#
# --only=suite|paused selects a group. With no `--only` (the local pre-commit gate) all three
# invocations run, so the local gate still covers the whole suite.
#
# Every other argument is forwarded to each selected invocation, so `--release`, `-v`,
# `--no-run`, `--message-format=json` and `-- <test args>` behave as they do for plain
# `cargo test`.
#
# CARGO_TEST_ALL_JSON_DIR=<dir>: write each invocation's stdout to <dir>/invocation-N.json
# (for `--message-format=json` runs; the guard needs the streams apart).
#
# Usage: scripts/cargo-test-all.sh [--only=suite|paused] [cargo test args...] [-- test-binary args...]

set -uo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

run() {
  local n="$1"
  shift
  echo "==> cargo test invocation $n: $*" >&2
  if [ -n "${CARGO_TEST_ALL_JSON_DIR:-}" ]; then
    mkdir -p "$CARGO_TEST_ALL_JSON_DIR"
    "$@" >"$CARGO_TEST_ALL_JSON_DIR/invocation-$n.json"
  else
    "$@"
  fi
}

# Split "$@" at `--`: the part before goes to cargo, the part after to the test binary. The
# feature flags of the paused invocations must land before the `--`. `--only=` is ours and is
# consumed here, before the split.
only=all
cargo_args=()
test_args=()
seen_sep=0
for a in "$@"; do
  if [ "$seen_sep" -eq 0 ] && [ "$a" = "--" ]; then
    seen_sep=1
  elif [ "$seen_sep" -eq 0 ]; then
    case "$a" in
      --only=suite) only=suite ;;
      --only=paused) only=paused ;;
      --only=*)
        echo "cargo-test-all.sh: unknown $a (expected --only=suite or --only=paused)" >&2
        exit 2
        ;;
      *) cargo_args+=("$a") ;;
    esac
  else
    test_args+=("$a")
  fi
done

rc=0
# Keep going after a failure so one run reports every group; the exit code is the first failure.
keep() {
  local r=$1
  [ "$rc" -eq 0 ] && rc=$r
  return 0
}

if [ "$only" != paused ]; then
  sep=()
  [ "$seen_sep" -eq 1 ] && sep=(--)
  run 1 cargo test --workspace ${cargo_args[@]+"${cargo_args[@]}"} ${sep[@]+"${sep[@]}"} ${test_args[@]+"${test_args[@]}"} || keep $?
fi

if [ "$only" != suite ]; then
  run 2 cargo test -p lcg-core --features paused-time-tests --lib \
    ${cargo_args[@]+"${cargo_args[@]}"} -- ::paused_time:: ${test_args[@]+"${test_args[@]}"} || keep $?
  sep=()
  [ "$seen_sep" -eq 1 ] && sep=(--)
  run 3 cargo test -p lcg-core --features paused-time-tests --test extractor_retry \
    ${cargo_args[@]+"${cargo_args[@]}"} ${sep[@]+"${sep[@]}"} ${test_args[@]+"${test_args[@]}"} || keep $?
fi
exit "$rc"
