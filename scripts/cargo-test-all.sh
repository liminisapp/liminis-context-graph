#!/usr/bin/env bash
# The full test suite, as the single source of truth for CI and the local pre-commit gate
# (#1021, ADR-1021).
#
# Two cargo invocations, because of one feature that must not unify into the main build:
#
#   1. `cargo test --workspace`: everything, with the release feature set. This is the
#      invocation that must reuse `cargo build --release` (no dependency and no workspace
#      lib/bin recompiled; see scripts/assert-test-build-reused.sh). Tests that need
#      tokio's paused clock compile out of it, and `tests/extractor_retry.rs` is skipped via
#      `required-features`.
#   2. `cargo test -p lcg-core --features paused-time-tests --lib --test extractor_retry`:
#      the paused-time tests (`start_paused`, i.e. tokio `test-util`) in lcg-core's src/ unit
#      tests and in `extractor_retry`. This recompiles lcg-core's lib once, deliberately, and every crate whose features
#      differ under `-p lcg-core` (tokio's reverse-dependency closure, plus crates such as syn
#      and serde whose extra features come only from lcg-service/lcg-eval). It selects neither
#      lcg-service nor lcg-eval, so the shipped service binary is untouched.
#
# Every argument is forwarded to both invocations, so `--release`, `-v`, `--no-run`,
# `--message-format=json` and `-- <test args>` behave as they do for plain `cargo test`.
#
# CARGO_TEST_ALL_JSON_DIR=<dir>: write each invocation's stdout to <dir>/invocation-N.json
# (for `--message-format=json` runs; the guard needs the two streams apart).
#
# Usage: scripts/cargo-test-all.sh [cargo test args...] [-- test-binary args...]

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
# feature flags of invocation 2 must land before the `--`.
cargo_args=()
test_args=()
seen_sep=0
for a in "$@"; do
  if [ "$seen_sep" -eq 0 ] && [ "$a" = "--" ]; then
    seen_sep=1
  elif [ "$seen_sep" -eq 0 ]; then
    cargo_args+=("$a")
  else
    test_args+=("$a")
  fi
done
sep=()
[ "$seen_sep" -eq 1 ] && sep=(--)

rc=0
run 1 cargo test --workspace ${cargo_args[@]+"${cargo_args[@]}"} ${sep[@]+"${sep[@]}"} ${test_args[@]+"${test_args[@]}"} || rc=$?
# Keep going after a failure in 1 so one run reports both sets; the exit code is the first failure.
run 2 cargo test -p lcg-core --features paused-time-tests --lib --test extractor_retry \
  ${cargo_args[@]+"${cargo_args[@]}"} ${sep[@]+"${sep[@]}"} ${test_args[@]+"${test_args[@]}"} || { r=$?; [ "$rc" -eq 0 ] && rc=$r; }
exit "$rc"
