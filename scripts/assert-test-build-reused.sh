#!/usr/bin/env bash
# Fail if a `cargo ... --message-format=json` stream shows that a crate the release build
# already built was compiled AGAIN (#1021, ADR-1021).
#
# Why this is not scripts/assert-no-compiling.sh: cargo prints `Compiling lcg-core` for the
# lib's `--test` unit and for every integration-test unit, so a log grep would fire on
# legitimate test compiles. The JSON stream says exactly what was built and whether it was
# reused: every `compiler-artifact` carries `fresh` (true = reused, nothing compiled) and
# `profile.test` (true = a test harness unit). A violation is a non-fresh artifact that is
#   - not a test harness (profile.test == false) and not a test/bench/example target, and
#   - whose package is in the release set (the packages `cargo build --release` builds).
# That covers workspace libs and bins, dependencies, proc-macros and build scripts.
# Dev-only packages (tempfile, jsonschema, criterion, ...) are not in the release set, so
# they may compile; so may packages listed in --allow files.
#
# A violation means the test build resolved a different feature set than the release build
# (a dev-dependency changed a shared dependency's features), which is exactly what #1021
# removed: the shipped binary must be the binary the tests ran against.
#
# Usage: scripts/assert-test-build-reused.sh <cargo-json> <release-pkgs-file> [--allow <pkgs-file>]...
#   <release-pkgs-file>: one package name per line, or `cargo tree --prefix none` output
#   (first token of each line is the name, an optional second token `vX.Y.Z` the version).
#   When a line carries a version, only that name AND version counts: a dev-only copy of a
#   crate at another version (e.g. getrandom 0.3 next to the release set's 0.2 and 0.4) is
#   not a recompile of the release build's crate.
# Exit:  0 reused; 1 recompiled crates found (named); 2 bad usage / unreadable input.

set -uo pipefail

usage() {
  echo "usage: $0 <cargo-json> <release-pkgs-file> [--allow <pkgs-file>]..." >&2
  exit 2
}

[ $# -ge 2 ] || usage
json="$1"
release="$2"
shift 2
allow_files=()
while [ $# -gt 0 ]; do
  case "$1" in
    --allow) [ $# -ge 2 ] || usage; allow_files+=("$2"); shift 2 ;;
    *) usage ;;
  esac
done

for f in "$json" "$release" ${allow_files[@]+"${allow_files[@]}"}; do
  if [ ! -f "$f" ] || [ ! -r "$f" ]; then
    echo "ERROR: missing, unreadable or not a regular file: '$f'" >&2
    exit 2
  fi
done

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Packages: `name<TAB>version` per non-blank line (version empty if the line has none; a
# leading `v` is dropped), `cargo tree` suffixes dropped.
names() { awk 'NF { v = $2; sub(/^v/, "", v); printf "%s\t%s\n", $1, v }' "$@" | sort -u; }

names "$release" >"$tmp/release"
if [ ! -s "$tmp/release" ]; then
  echo "ERROR: release package set '$release' is empty; refusing to pass vacuously" >&2
  exit 2
fi
if [ ${#allow_files[@]} -gt 0 ]; then
  names "${allow_files[@]}" >"$tmp/allow"
else
  : >"$tmp/allow"
fi

# An empty or non-JSON stream must not read as "nothing recompiled".
if ! jq -e -s 'any(.[]; .reason == "compiler-artifact")' "$json" >/dev/null 2>&1; then
  echo "ERROR: '$json' has no compiler-artifact messages (not cargo --message-format=json output?)" >&2
  exit 2
fi

# Package name and version from either package_id format:
#   new: path+file:///x/lcg-core#0.24.2   registry+https://...#tokio@1.40.0
#   old: tokio 1.40.0 (registry+https://...)
if ! jq -r '
  select(.reason == "compiler-artifact" and .fresh == false
         and (.profile.test // false) == false
         and ((.target.kind // []) | map(select(. == "test" or . == "bench" or . == "example")) | length) == 0)
  | .package_id as $id
  | (if ($id | contains("#"))
       then ($id | split("#")) as $p
            | (if ($p[1] | contains("@")) then ($p[1] | split("@"))
               else [($p[0] | split("/") | last), $p[1]] end)
       else ($id | split(" ")) as $q | [$q[0], ($q[1] // "")] end) as $nv
  | "\($nv[0])\t\(.target.kind | join(","))\t\(.target.name)\t\($nv[1])"
' "$json" >"$tmp/rebuilt" 2>"$tmp/jq.err"; then
  echo "ERROR: could not parse '$json': $(head -n 3 "$tmp/jq.err")" >&2
  exit 2
fi

# One pass classifies every non-fresh, non-test artifact that is in the release set:
# `BAD` rows are offenders, `ALLOWED` rows were recompiled but are covered by an --allow file.
classified=$(awk -F'\t' '
  BEGIN { rel["_"]; relany["_"]; allow["_"]; allowany["_"] }
  function add(set, any) { if ($2 == "") any[$1] = 1; else set[$1 SUBSEP $2] = 1 }
  FILENAME == ARGV[1] { add(rel, relany); next }
  FILENAME == ARGV[2] { add(allow, allowany); next }
  {
    inrel = ($1 in relany) || (($1 SUBSEP $4) in rel)
    inallow = ($1 in allowany) || (($1 SUBSEP $4) in allow)
    if (inrel && !inallow) print "BAD\t" $0
    else if (inrel) print "ALLOWED\t" $0
  }
' "$tmp/release" "$tmp/allow" "$tmp/rebuilt" | sort -u)
offenders=$(printf '%s\n' "$classified" | sed -n 's/^BAD\t//p')
allowed=$(printf '%s\n' "$classified" | sed -n 's/^ALLOWED\t//p')

if [ -n "$offenders" ]; then
  echo "ERROR: the test build recompiled crate(s) the release build already built (#1021)."
  echo "A dev-dependency (or a test-only feature) changed their feature set, or their inputs looked newer. Offenders:"
  printf '%s\n' "$offenders" | awk -F'\t' '{ printf "  %s  (target %s, kind %s, version %s)\n", $1, $3, $2, $4 }'
  echo "$(printf '%s\n' "$offenders" | cut -f1 | sort -u | wc -l | tr -d ' ') package(s) in total."
  echo "Diagnose: re-run the test compile with -v and read the 'Dirty <crate>: <reason>' lines. If the reason is a"
  echo "          feature or dependency change: cargo tree -e features -i <package>   (compare with and without dev-dependencies)."
  echo "          If it is a changed file (mtime), the build tree's mtimes need normalising before the test compile."
  exit 1
fi
if [ -n "$allowed" ]; then
  # Visible on purpose: an --allow list hides growth in what a second invocation recompiles.
  echo "NOTE: recompiled, but allowed by --allow ($(printf '%s\n' "$allowed" | cut -f1 | sort -u | wc -l | tr -d ' ') package(s)):"
  printf '%s\n' "$allowed" | cut -f1,4 | sort -u | awk -F'\t' '{ printf "  %s %s\n", $1, $2 }'
fi
echo "OK: the test build recompiled no crate the release build already built ($json)"
