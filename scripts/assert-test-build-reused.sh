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
#   (first whitespace-separated token of each line is the name).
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

# Package names: first token of each non-blank line, `cargo tree` suffixes dropped.
names() { awk 'NF { print $1 }' "$@" | sort -u; }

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

# Package name from either package_id format:
#   new: path+file:///x/lcg-core#0.24.2   registry+https://...#tokio@1.40.0
#   old: tokio 1.40.0 (registry+https://...)
if ! jq -r '
  select(.reason == "compiler-artifact" and .fresh == false
         and (.profile.test // false) == false
         and ((.target.kind // []) | map(select(. == "test" or . == "bench" or . == "example")) | length) == 0)
  | .package_id as $id
  | (if ($id | contains("#"))
       then ($id | split("#")) as $p
            | (if ($p[1] | contains("@")) then ($p[1] | split("@")[0])
               else ($p[0] | split("/") | last) end)
       else ($id | split(" ")[0]) end) as $name
  | "\($name)\t\(.target.kind | join(","))\t\(.target.name)"
' "$json" >"$tmp/rebuilt" 2>"$tmp/jq.err"; then
  echo "ERROR: could not parse '$json': $(head -n 3 "$tmp/jq.err")" >&2
  exit 2
fi

offenders=$(awk -F'\t' '
  FILENAME == ARGV[1] { rel[$1] = 1; next }
  FILENAME == ARGV[2] { allow[$1] = 1; next }
  ($1 in rel) && !($1 in allow) { print }
' "$tmp/release" "$tmp/allow" "$tmp/rebuilt" | sort -u)

if [ -n "$offenders" ]; then
  echo "ERROR: the test build recompiled crate(s) the release build already built (#1021)."
  echo "A dev-dependency (or a test-only feature) changed their feature set. Offenders:"
  printf '%s\n' "$offenders" | awk -F'\t' '{ printf "  %s  (target %s, kind %s)\n", $1, $3, $2 }'
  echo "$(printf '%s\n' "$offenders" | cut -f1 | sort -u | wc -l | tr -d ' ') package(s) in total."
  echo "Diagnose: cargo tree -e features -i <package>   (compare with and without dev-dependencies)"
  exit 1
fi
echo "OK: the test build recompiled no crate the release build already built ($json)"
