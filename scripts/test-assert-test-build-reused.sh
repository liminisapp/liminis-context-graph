#!/usr/bin/env bash
# Tests for scripts/assert-test-build-reused.sh (#1021). Synthetic cargo JSON only; no cargo
# build needed. Both directions are asserted: a recompiled release crate must fail and be
# named; legitimate test-target and dev-only compiles must pass.
#
# Run: scripts/test-assert-test-build-reused.sh

set -uo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
guard="$here/assert-test-build-reused.sh"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
failures=0

printf 'lcg-core v0.1.0 (/w/crates/core)\ntokio v1.40.0\nserde_json v1.0.1\ngetrandom v0.2.17\n' >"$tmp/release"
printf 'hyper v1.0.0\n' >"$tmp/allow"

# art <package_id> <kind> <name> <test:true|false> <fresh:true|false>
art() {
  printf '{"reason":"compiler-artifact","package_id":"%s","target":{"kind":["%s"],"name":"%s"},"profile":{"test":%s},"fresh":%s}\n' "$1" "$2" "$3" "$4" "$5"
}

TOKIO_NEW='registry+https://github.com/rust-lang/crates.io-index#tokio@1.40.0'
TOKIO_OLD='tokio 1.40.0 (registry+https://github.com/rust-lang/crates.io-index)'
CORE_NEW='path+file:///w/crates/core#lcg-core@0.1.0'
CORE_NODIR='path+file:///w/crates/lcg-core#0.1.0'

# expect <pass|fail> <description> <json content> [extra guard args...]
expect() {
  local want="$1" why="$2" content="$3" got
  shift 3
  printf '%s\n' "$content" >"$tmp/json"
  if "$guard" "$tmp/json" "$tmp/release" "$@" >"$tmp/out" 2>&1; then got=pass; else got=fail; fi
  if [ "$got" = "$want" ]; then
    printf '  ok    %-5s %s\n' "$want" "$why"
  else
    printf '  FAIL  wanted %s, got %s: %s\n' "$want" "$got" "$why"
    sed 's/^/        /' "$tmp/out"
    failures=$((failures + 1))
  fi
}

# expect_named <package> <description> <json content>: must fail AND name the package.
expect_named() {
  local pkg="$1" why="$2" content="$3"
  printf '%s\n' "$content" >"$tmp/json"
  if ! "$guard" "$tmp/json" "$tmp/release" >"$tmp/out" 2>&1 && grep -q "  $pkg  " "$tmp/out"; then
    printf '  ok    names %-9s %s\n' "$pkg" "$why"
  else
    printf '  FAIL  did not fail naming %s: %s\n' "$pkg" "$why"
    sed 's/^/        /' "$tmp/out"
    failures=$((failures + 1))
  fi
}

echo "a recompiled release crate must be detected:"
expect fail 'dependency recompiled (new package_id format)' "$(art "$TOKIO_NEW" lib tokio false false)"
expect fail 'dependency recompiled (old package_id format)' "$(art "$TOKIO_OLD" lib tokio false false)"
expect fail 'workspace lib recompiled' "$(art "$CORE_NEW" lib lcg_core false false)"
expect fail 'workspace lib recompiled (id without @name)' "$(art "$CORE_NODIR" lib lcg_core false false)"
expect fail 'build script recompiled' "$(art "$TOKIO_NEW" custom-build build-script-build false false)"
expect fail 'one offender among fresh and test artifacts' \
  "$(art "$TOKIO_NEW" lib tokio false true; art "$CORE_NEW" test it true false; art "$TOKIO_NEW" lib tokio false false)"
expect_named tokio 'new format' "$(art "$TOKIO_NEW" lib tokio false false)"
expect_named lcg-core 'id without @name' "$(art "$CORE_NODIR" lib lcg_core false false)"

echo "legitimate test-build output must pass:"
expect pass 'everything fresh' "$(art "$TOKIO_NEW" lib tokio false true; art "$CORE_NEW" lib lcg_core false true)"
expect pass 'integration test target compiled' "$(art "$CORE_NEW" test it true false)"
expect pass 'lib unit-test harness compiled (kind lib, profile.test)' "$(art "$CORE_NEW" lib lcg_core true false)"
expect pass 'bench/example target compiled' "$(art "$CORE_NEW" bench b false false; art "$CORE_NEW" example e false false)"
expect pass 'dev-only dependency compiled' "$(art 'registry+https://github.com/rust-lang/crates.io-index#tempfile@3.0.0' lib tempfile false false)"
GR_DEV='registry+https://github.com/rust-lang/crates.io-index#getrandom@0.3.4'
GR_REL='registry+https://github.com/rust-lang/crates.io-index#getrandom@0.2.17'
expect pass 'dev-only copy of a release crate at another version compiled' "$(art "$GR_DEV" lib getrandom false false; art "$GR_DEV" custom-build build-script-build false false)"
expect fail 'release crate at the release version recompiled' "$(art "$GR_REL" lib getrandom false false)"
expect pass 'allow-listed package compiled' "$(art 'registry+https://github.com/rust-lang/crates.io-index#hyper@1.0.0' lib hyper false false)" \
  --allow "$tmp/allow"
expect fail 'same package without --allow fails' \
  "$(art "$TOKIO_NEW" lib tokio false false)" --allow "$tmp/allow"

# The allowed recompiles (release-set crates covered by --allow) are reported, not hidden.
printf 'tokio v1.40.0\n' >"$tmp/allow-tokio"
printf '%s\n' "$(art "$TOKIO_NEW" lib tokio false false)" >"$tmp/json"
"$guard" "$tmp/json" "$tmp/release" --allow "$tmp/allow-tokio" >"$tmp/out" 2>&1
if grep -q '^  tokio 1.40.0$' "$tmp/out"; then
  echo '  ok    allowed recompiles are listed in the output'
else
  echo '  FAIL  allowed recompiles are not listed'
  sed 's/^/        /' "$tmp/out"
  failures=$((failures + 1))
fi

echo "the guard must not pass silently:"
chk_fail() {
  if "$@" >/dev/null 2>&1; then
    echo "  FAIL  $DESC passed"; failures=$((failures + 1))
  else
    echo "  ok    $DESC fails"
  fi
}
DESC='missing json file'; chk_fail "$guard" "$tmp/nope" "$tmp/release"
DESC='missing release set'; printf '%s\n' "$(art "$TOKIO_NEW" lib tokio false true)" >"$tmp/json"; chk_fail "$guard" "$tmp/json" "$tmp/nope"
DESC='empty release set'; : >"$tmp/empty"; chk_fail "$guard" "$tmp/json" "$tmp/empty"
DESC='empty json stream'; : >"$tmp/emptyjson"; chk_fail "$guard" "$tmp/emptyjson" "$tmp/release"
DESC='non-JSON input'; echo 'Compiling x' >"$tmp/notjson"; chk_fail "$guard" "$tmp/notjson" "$tmp/release"
DESC='no arguments'; chk_fail "$guard"
DESC='unknown flag'; chk_fail "$guard" "$tmp/json" "$tmp/release" --bogus

if [ "$failures" -ne 0 ]; then
  echo "$failures failure(s)"
  exit 1
fi
echo "all passed"
