#!/usr/bin/env bash
# Tests for scripts/assert-paused-time-coverage.sh (#1058). Synthetic source trees and libtest
# logs; no cargo needed. Both directions are asserted: the good case passes, and each way a
# paused-time test can be silently skipped (or the pass can be hollow) fails.
#
# Run: scripts/test-assert-paused-time-coverage.sh

set -uo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
guard="$here/assert-paused-time-coverage.sh"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
failures=0

# mktree <lib-paused-decls> : a fake repo root with that many start_paused tests, all inside
# `mod paused_time`, plus a 3-test extractor_retry.rs.
mktree() {
  local root="$1" n="$2" i
  mkdir -p "$root/crates/core/src" "$root/crates/core/tests"
  {
    echo '#[cfg(test)]'
    echo 'mod tests {'
    echo '    #[test]'
    echo '    fn ordinary() {}'
    echo '    #[cfg(feature = "paused-time-tests")]'
    echo '    mod paused_time {'
    for ((i = 0; i < n; i++)); do
      echo '        #[tokio::test(start_paused = true)]'
      echo "        async fn t$i() {}"
    done
    echo '    }'
    echo '}'
  } >"$root/crates/core/src/a.rs"
  printf '#[tokio::test(start_paused = true)]\nasync fn a() {}\n#[tokio::test(start_paused = true)]\nasync fn b() {}\n#[tokio::test]\nasync fn c() {}\n' >"$root/crates/core/tests/extractor_retry.rs"
}

# mklog <lib-ran> <lib-failed> <er-ran> <er-failed>
mklog() {
  cat >"$tmp/log" <<LOG
     Running unittests src/lib.rs (target/debug/deps/lcg_core-abc)
running $1 tests
test result: ok. $(($1 - $2)) passed; $2 failed; 0 ignored; 0 measured; 1400 filtered out; finished in 0.01s
     Running tests/extractor_retry.rs (target/debug/deps/extractor_retry-abc)
running $3 tests
test result: ok. $(($3 - $4)) passed; $4 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.00s
LOG
}

# expect <pass|fail> <description> <root>
expect() {
  local want="$1" why="$2" root="$3" got
  if "$guard" "$tmp/log" "$root" >"$tmp/out" 2>&1; then got=pass; else got=fail; fi
  if [ "$got" = "$want" ]; then
    printf '  ok    %-5s %s\n' "$want" "$why"
  else
    printf '  FAIL  wanted %s, got %s: %s\n' "$want" "$got" "$why"
    sed 's/^/        /' "$tmp/out"
    failures=$((failures + 1))
  fi
}

good="$tmp/good"
mktree "$good" 4

echo "a complete paused-time run passes:"
mklog 4 0 3 0
expect pass '4 lib + 3 extractor_retry, all declared tests ran' "$good"
grep -q 'ran 4, passed 4; source declares 4' "$tmp/out" && echo '  ok    counts are printed' || { echo '  FAIL  counts not printed'; failures=$((failures + 1)); }

echo "a silently skipped or hollow run must fail:"
mklog 3 0 3 0
expect fail 'lib ran fewer tests than the source declares' "$good"
mklog 4 0 2 0
expect fail 'extractor_retry ran fewer tests than declared' "$good"
mklog 0 0 3 0
expect fail 'lib ran 0 tests' "$good"
mklog 4 1 3 0
expect fail 'a lib test failed' "$good"
mklog 4 0 3 1
expect fail 'an extractor_retry test failed' "$good"
printf 'nothing ran\n' >"$tmp/log"
expect fail 'no test binaries in the log' "$good"
: >"$tmp/log"
expect fail 'empty log' "$good"

echo "a paused test outside the paused_time module must fail:"
stray="$tmp/stray"
mktree "$stray" 4
printf '#[cfg(test)]\nmod more {\n    #[tokio::test(start_paused = true)]\n    async fn late() {}\n}\n' >"$stray/crates/core/src/b.rs"
mklog 4 0 3 0
expect fail 'start_paused test declared outside the filter (declared 5, ran 4)' "$stray"

cfgstray="$tmp/cfgstray"
mktree "$cfgstray" 4
printf '#[cfg(feature = "paused-time-tests")]\nfn helper() {}\n' >"$cfgstray/crates/core/src/c.rs"
expect fail 'feature-gated item that is not mod paused_time' "$cfgstray"

notflagged="$tmp/notflagged"
mktree "$notflagged" 4
printf '#[cfg(not(feature = "paused-time-tests"))]\nfn stub() {}\n#![cfg_attr(not(feature = "paused-time-tests"), allow(dead_code))]\n// #[tokio::test(start_paused = true)] in a comment\n' >"$notflagged/crates/core/src/d.rs"
expect pass 'cfg(not(..)), cfg_attr and comments are not counted' "$notflagged"

echo
if [ "$failures" -eq 0 ]; then echo "all assert-paused-time-coverage cases passed"; else echo "$failures case(s) failed"; fi
exit "$failures"
