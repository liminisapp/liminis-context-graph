#!/usr/bin/env bash
# Fail unless the paused-time pass ran every paused-time test (#1058, ADR-1021).
#
# `scripts/cargo-test-all.sh --only=paused` selects the lib tests by the `::paused_time::` name
# filter and `extractor_retry` by target. A filter can silently skip a test that lives somewhere it
# does not match, so this guard compares what RAN against what the source DECLARES:
#
#   1. lib: `running N tests` for the lib unit-test binary must equal the number of
#      `#[tokio::test(... start_paused ...)]` attributes under <root>/crates/core/src.
#      A paused test added outside a `paused_time` module is counted by grep but not run.
#   2. extractor_retry: `running N tests` must equal the number of `#[test]` / `#[tokio::test..]`
#      attributes in <root>/crates/core/tests/extractor_retry.rs.
#   3. Every `#[cfg(feature = "paused-time-tests")]` attribute under crates/core/src must be
#      followed by `mod paused_time`, the only place the filter looks. (`cfg(not(..))` and
#      `cfg_attr(..)` are different tokens and do not match.)
#   4. Both binaries ran, ran more than zero tests, and every test passed.
#
# It prints both numbers for each binary, so the counts are visible in the job log (FR-004).
#
# Usage: scripts/assert-paused-time-coverage.sh <paused-test-log> [repo-root]
# The log is the raw libtest output (no rtk-style output compression).
# Self-test: scripts/test-assert-paused-time-coverage.sh

set -uo pipefail

log="${1:?usage: assert-paused-time-coverage.sh <paused-test-log> [repo-root]}"
root="${2:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"
src="$root/crates/core/src"
retry="$root/crates/core/tests/extractor_retry.rs"
fail=0
bad() { echo "FAIL: $*" >&2; fail=1; }

[ -f "$log" ] || { echo "FAIL: no log at $log" >&2; exit 1; }

# Per-binary results from the log. `Running unittests src/lib.rs (...)` / `Running tests/NAME.rs
# (...)` introduces a binary; the next `running N tests` and `test result:` lines belong to it.
results=$(awk '
  /^[[:space:]]*Running / { bin = ($0 ~ /unittests/) ? "lib" : ($0 ~ /tests\/extractor_retry\.rs/ ? "extractor_retry" : "other") }
  /^running [0-9]+ tests?$/ { ran[bin] = $2 }
  /^test result: / { for (i = 1; i <= NF; i++) { if ($i == "passed;") p[bin] = $(i-1); if ($i == "failed;") f[bin] = $(i-1) } }
  END { for (b in ran) printf "%s %s %s %s\n", b, ran[b], p[b] + 0, f[b] + 0 }
' "$log")

get() { echo "$results" | awk -v b="$1" -v c="$2" '$1 == b { print $c }'; }

lib_ran=$(get lib 2); lib_pass=$(get lib 3); lib_fail=$(get lib 4)
er_ran=$(get extractor_retry 2); er_pass=$(get extractor_retry 3); er_fail=$(get extractor_retry 4)

lib_decl=$(grep -rhE '^[[:space:]]*#\[tokio::test\(.*start_paused' "$src" 2>/dev/null | wc -l | tr -d ' ')
er_decl=$(grep -hE '^[[:space:]]*#\[(tokio::)?test(\]|\()' "$retry" 2>/dev/null | wc -l | tr -d ' ')

echo "paused-time coverage:"
echo "  lib unit tests      ran ${lib_ran:-none}, passed ${lib_pass:-none}; source declares $lib_decl start_paused tests"
echo "  extractor_retry     ran ${er_ran:-none}, passed ${er_pass:-none}; source declares $er_decl tests"

if [ -z "$lib_ran" ]; then bad "the lib unit-test binary did not run"
elif [ "$lib_ran" -eq 0 ]; then bad "the lib unit-test binary ran 0 tests"
elif [ "$lib_ran" -ne "$lib_decl" ]; then
  bad "lib ran $lib_ran tests but the source declares $lib_decl start_paused tests: a paused-time test is outside a \`paused_time\` module (or a filtered test was removed)"
fi
if [ -z "$er_ran" ]; then bad "extractor_retry did not run"
elif [ "$er_ran" -eq 0 ]; then bad "extractor_retry ran 0 tests"
elif [ "$er_ran" -ne "$er_decl" ]; then
  bad "extractor_retry ran $er_ran tests but the source declares $er_decl"
fi
if [ -n "$lib_ran" ] && { [ "$lib_pass" -ne "$lib_ran" ] || [ "$lib_fail" -ne 0 ]; }; then
  bad "lib: $lib_pass of $lib_ran passed, $lib_fail failed"
fi
if [ -n "$er_ran" ] && { [ "$er_pass" -ne "$er_ran" ] || [ "$er_fail" -ne 0 ]; }; then
  bad "extractor_retry: $er_pass of $er_ran passed, $er_fail failed"
fi

# Structural backstop: the feature gate may only guard the `paused_time` module.
strays=$(find "$src" -name '*.rs' -print0 2>/dev/null | xargs -0 awk '
  FNR == 1 && pend != "" { print pend; pend = "" }
  pend != "" { if ($0 !~ /mod paused_time[[:space:]]*\{/) print pend; pend = "" }
  /^[[:space:]]*#\[cfg\(feature = "paused-time-tests"\)\]/ { pend = FILENAME ":" FNR ": " $0 }
  END { if (pend != "") print pend }
')
if [ -n "$strays" ]; then
  bad "\`#[cfg(feature = \"paused-time-tests\")]\` must guard \`mod paused_time\` (the ::paused_time:: filter selects only that), but found:"
  echo "$strays" | sed 's/^/        /' >&2
fi

[ "$fail" -eq 0 ] && echo "ok: every paused-time test ran and passed"
exit "$fail"
