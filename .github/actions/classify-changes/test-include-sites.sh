#!/usr/bin/env bash
# Self-test for check-include-sites.sh: builds a scratch tree and asserts the guard
# passes a registered include, fails an unregistered one, sees a call rustfmt
# wrapped over several lines, ignores a commented-out call, and rejects a
# non-literal argument.
#
# Run: .github/actions/classify-changes/test-include-sites.sh

set -uo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
guard="$here/check-include-sites.sh"
failures=0

scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT

# Each case gets a fresh tree: crates/core/tests/it/x.rs with the given body.
run_case() {
  local want="$1" why="$2" body="$3" out rc
  rm -rf "$scratch/tree"
  mkdir -p "$scratch/tree/crates/core/tests/it" "$scratch/tree/docs"
  printf '%s\n' "$body" > "$scratch/tree/crates/core/tests/it/x.rs"
  out=$("$guard" "$scratch/tree" 2>&1); rc=$?
  if { [ "$want" = pass ] && [ "$rc" -eq 0 ]; } || { [ "$want" = fail ] && [ "$rc" -ne 0 ]; }; then
    printf '  ok    %-5s %s\n' "$want" "$why"
  else
    printf '  FAIL  wanted %s, rc=%s: %s\n%s\n' "$want" "$rc" "$why" "$out"
    failures=$((failures + 1))
  fi
}

run_case pass 'a registered doc' \
  'const D: &str = include_str!("../../../../docs/ipc-mcp-reference.md");'
run_case pass 'a Rust source file' \
  'const D: &str = include_str!("../../src/handlers.rs");'
run_case fail 'an unregistered doc' \
  'const D: &str = include_str!("../../../../docs/some-new-page.md");'
run_case fail 'an unregistered doc, call wrapped by rustfmt' \
  'const D: &str = include_str!(
    "../../../../docs/some-new-page.md",
);'
run_case fail 'include_bytes! of an unregistered file' \
  'const D: &[u8] = include_bytes!("../../../../docs/some-new-page.md");'
run_case fail 'a path that climbs above the repo' \
  'const D: &str = include_str!("../../../../../../elsewhere.md");'
run_case fail 'a non-literal argument' \
  'const D: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/a.md"));'
run_case pass 'a commented-out call' \
  '// const D: &str = include_str!("../../../../docs/some-new-page.md");'

echo
if [ "$failures" -ne 0 ]; then
  echo "$failures failure(s)"
  exit 1
fi
echo "include-site guard behaves as specified"
