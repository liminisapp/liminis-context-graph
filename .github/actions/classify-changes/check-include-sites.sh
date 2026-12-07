#!/usr/bin/env bash
# Guard: every file Rust reads at compile time must be classified code-relevant.
#
# `include_str!` / `include_bytes!` make a non-Rust file (a docs page, a prompt, a
# JSON table) an input to the build or the tests. If such a file matches none of
# CODE_PATTERN, a PR touching only it takes the docs-only fast path (ADR-0322),
# skips the Rust job and merges green, and the breakage surfaces on the next
# unrelated code PR (#1026, ADR-1026). This fails, naming the including file and
# the target, so the pattern gets registered in patterns.sh instead.
#
# Only literal paths can be resolved. A non-literal argument (`concat!`,
# `env!`, a macro) is reported as a failure too, with the same remedy: use a
# literal path, or register the file in patterns.sh and annotate the call site
# with `// classify: <repo-relative path>`.
#
# Run: .github/actions/classify-changes/check-include-sites.sh [repo-root]

set -uo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=patterns.sh
source "$here/patterns.sh"

root="$(cd "${1:-$here/../../..}" && pwd)"
cd "$root" || exit 1

# Collapse "a/b/../c" and "./" segments without touching the filesystem (macOS has
# no `realpath -m`). Leading ".." that would climb above the root are kept, which
# then fails the pattern match and is reported.
normalise() {
  local IFS=/ part out=() p
  for part in $1; do
    case "$part" in
      '' | .) ;;
      ..)
        if [ "${#out[@]}" -gt 0 ] && [ "${out[${#out[@]}-1]}" != ".." ]; then
          unset 'out[${#out[@]}-1]'
        else
          out+=("..")
        fi
        ;;
      *) out+=("$part") ;;
    esac
  done
  p="${out[*]-}"
  echo "${p// //}"
}

failures=0
checked=0

# One record per call: "<file>\t<argument text>". perl -0777 slurps the file so a
# call rustfmt wrapped onto several lines is still matched. Comment lines are
# skipped so doc prose mentioning `include_str!` is not a call site.
while IFS=$'\t' read -r file arg; do
  [ -n "$file" ] || continue
  checked=$((checked + 1))
  if [[ "$arg" =~ ^\"([^\"]*)\"$ ]]; then
    rel="${BASH_REMATCH[1]}"
    target="$(normalise "$(dirname "$file")/$rel")"
    if ! echo "$target" | grep -Eq "$CODE_PATTERN"; then
      echo "  UNREGISTERED  $file includes $target"
      failures=$((failures + 1))
    fi
  else
    echo "  NON-LITERAL   $file: include_*!($arg) cannot be resolved; use a literal path so the target can be checked"
    failures=$((failures + 1))
  fi
done < <(
  find crates -name '*.rs' -not -path '*/target/*' -print0 |
    xargs -0 perl -0777 -ne '
      my $f = $ARGV;
      s{^\s*//[^\n]*$}{}mg;
      while (/\binclude_(?:str|bytes)!\s*\(\s*(.*?)\s*,?\s*\)/sg) {
        my $a = $1; $a =~ s/\s+/ /g;
        print "$f\t$a\n";
      }
    '
)

if [ "$failures" -ne 0 ]; then
  echo
  echo "$failures compile-time read(s) not covered by CODE_PATTERN."
  echo "Add the file to INCLUDE_READ_PATTERN in .github/actions/classify-changes/patterns.sh"
  echo "(and a case in test-patterns.sh), so editing it runs the Rust job (ADR-1026)."
  exit 1
fi
echo "all $checked include_str!/include_bytes! target(s) are classified code-relevant"
