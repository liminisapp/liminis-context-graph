#!/usr/bin/env bash
# Tests for scripts/stage-contract-assets.sh (#852, #937). Synthetic inputs plus the real contract/.
# Needs jq.
#
# Run: scripts/test-stage-contract-assets.sh
set -uo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
script="$here/stage-contract-assets.sh"
repo="$(cd "$here/.." && pwd)"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
failures=0

ok()   { printf '  ok    %s\n' "$1"; }
fail() { printf '  FAIL  %s\n' "$1"; failures=$((failures + 1)); }

schema='{"$schema":"http://json-schema.org/draft-07/schema#","type":"object"}'

# mkgood <dir>: a minimal valid contract tree with one method of each kind.
mkgood() {
  mkdir -p "$1/params" "$1/progress"
  echo "$schema" > "$1/b_method.schema.json"
  echo "$schema" > "$1/a_method.schema.json"
  echo "$schema" > "$1/params/a_method.params.schema.json"
  echo "$schema" > "$1/progress/a_method.progress.schema.json"
}

echo "a release without its contract must fail:"
mkdir -p "$tmp/empty"
if "$script" v1.2.3 "$tmp/out1" "$tmp/empty" >/dev/null 2>&1; then fail "empty contract dir passed"; else ok "empty contract dir fails"; fi
if "$script" v1.2.3 "$tmp/out2" "$tmp/does-not-exist" >/dev/null 2>&1; then fail "missing contract dir passed"; else ok "missing contract dir fails"; fi
if "$script" "" "$tmp/out3" "$repo/contract" >/dev/null 2>&1; then fail "empty tag passed"; else ok "empty tag fails"; fi

echo "malformed schemas must fail:"
mkgood "$tmp/bad-json"; mkgood "$tmp/bad-draft"
echo 'not json' > "$tmp/bad-json/x.schema.json"
echo '{"type":"object"}' > "$tmp/bad-draft/x.schema.json"
if "$script" v1.2.3 "$tmp/out4" "$tmp/bad-json" >/dev/null 2>&1; then fail "invalid JSON passed"; else ok "invalid JSON fails"; fi
if "$script" v1.2.3 "$tmp/out5" "$tmp/bad-draft" >/dev/null 2>&1; then fail "missing \$schema passed"; else ok "missing draft-07 declaration fails"; fi

echo "a missing kind must fail (a release must ship all three):"
mkgood "$tmp/no-params"; rm -r "$tmp/no-params/params"
mkgood "$tmp/no-progress"; rm -r "$tmp/no-progress/progress"
mkgood "$tmp/empty-params"; rm "$tmp/empty-params/params/"*
if "$script" v1.2.3 "$tmp/out7" "$tmp/no-params" >/dev/null 2>&1; then fail "missing params/ passed"; else ok "missing params/ fails"; fi
if "$script" v1.2.3 "$tmp/out8" "$tmp/no-progress" >/dev/null 2>&1; then fail "missing progress/ passed"; else ok "missing progress/ fails"; fi
if "$script" v1.2.3 "$tmp/out9" "$tmp/empty-params" >/dev/null 2>&1; then fail "empty params/ passed"; else ok "empty params/ fails"; fi

echo "healthy input must stage the files and a manifest:"
mkgood "$tmp/good"
echo "ignored" > "$tmp/good/README.md"
if "$script" v1.2.3 "$tmp/out6" "$tmp/good" >/dev/null 2>&1; then ok "synthetic contract stages"; else fail "synthetic contract failed"; fi
[ -f "$tmp/out6/a_method.schema.json" ] && [ -f "$tmp/out6/b_method.schema.json" ] && ok "result schemas copied" || fail "result schemas not copied"
[ -f "$tmp/out6/a_method.params.schema.json" ] && ok "params schema flattened into the release" || fail "params schema not copied"
[ -f "$tmp/out6/a_method.progress.schema.json" ] && ok "progress schema flattened into the release" || fail "progress schema not copied"
[ ! -f "$tmp/out6/README.md" ] && ok "non-schema files are not published" || fail "README was published"
m="$tmp/out6/contract-manifest.json"
[ "$(jq -r .lcg_version "$m")" = "1.2.3" ] && ok "manifest carries the version without the v" || fail "wrong lcg_version"
[ "$(jq -r .tag "$m")" = "v1.2.3" ] && ok "manifest carries the tag" || fail "wrong tag"
[ "$(jq -r '.schemas | map(.method) | join(",")' "$m")" = "a_method,b_method" ] \
  && ok "legacy manifest lists result schemas only, one entry per method" || fail "legacy manifest schema list wrong"
[ "$(jq -r '[.schemas[] | has("kind")] | any' "$m")" = "false" ] \
  && ok "legacy manifest entries carry no kind field (#852 shape unchanged)" || fail "legacy manifest entries have a kind"
[ "$(jq -r '.schemas[0] | keys | join(",")' "$m")" = "file,method,sha256" ] \
  && ok "legacy manifest entries are exactly {method,file,sha256}" || fail "legacy manifest entry keys changed"
want=$(cd "$tmp/good" && (sha256sum a_method.schema.json 2>/dev/null || shasum -a 256 a_method.schema.json) | cut -d' ' -f1)
[ "$(jq -r '.schemas[0].sha256' "$m")" = "$want" ] && ok "manifest sha256 matches the file" || fail "sha256 mismatch"
m2="$tmp/out6/contract-manifest-v2.json"
[ "$(jq -r .lcg_version "$m2")" = "1.2.3" ] && [ "$(jq -r .tag "$m2")" = "v1.2.3" ] \
  && ok "v2 manifest carries the version and tag" || fail "v2 manifest version/tag wrong"
[ "$(jq -r '.schemas | map(.method + ":" + .kind) | join(",")' "$m2")" = "a_method:result,a_method:params,a_method:progress,b_method:result" ] \
  && ok "v2 manifest lists every kind by method, result first, each with its kind" || fail "v2 manifest schema list wrong"
[ "$(jq -r '[.schemas[] | select(.kind == "params")][0].sha256' "$m2")" = "$(cd "$tmp/good/params" && (sha256sum a_method.params.schema.json 2>/dev/null || shasum -a 256 a_method.params.schema.json) | cut -d' ' -f1)" ] \
  && ok "v2 manifest sha256 matches a params file" || fail "v2 params sha256 mismatch"

echo "the real contract/ must stage, covering every published method:"
if "$script" v0.0.0-test "$tmp/real" "$repo/contract" >/dev/null 2>&1; then ok "real contract stages"; else fail "real contract failed to stage"; fi
for method in health_check knowledge_status knowledge_lint knowledge_search_passages \
  knowledge_find_entities knowledge_find_relationships knowledge_process_chunk; do
  [ -f "$tmp/real/$method.schema.json" ] && ok "$method.schema.json staged" || fail "$method.schema.json missing"
done
for method in health_check knowledge_get_episodes knowledge_rebuild_from_wal; do
  [ -f "$tmp/real/$method.params.schema.json" ] && ok "$method.params.schema.json staged" || fail "$method.params.schema.json missing"
done
[ -f "$tmp/real/knowledge_rebuild_from_wal.progress.schema.json" ] && ok "progress schema staged" || fail "progress schema missing"
n=$(jq '.schemas | length' "$tmp/real/contract-manifest-v2.json")
files=$(ls "$tmp/real"/*.schema.json | wc -l | tr -d ' ')
[ "$n" = "$files" ] && ok "v2 manifest lists every staged schema ($n)" || fail "v2 manifest has $n entries for $files files"
[ "$(jq '[.schemas[].kind] | unique | length' "$tmp/real/contract-manifest-v2.json")" = "3" ] && ok "v2 manifest carries all three kinds" || fail "v2 manifest kinds incomplete"
nr=$(jq '.schemas | length' "$tmp/real/contract-manifest.json")
nres=$(ls "$tmp/real"/*.schema.json | grep -vc '\.\(params\|progress\)\.schema\.json$')
[ "$nr" = "$nres" ] && ok "legacy manifest lists exactly the result schemas ($nr)" || fail "legacy manifest has $nr entries for $nres result files"

echo
if [ "$failures" -ne 0 ]; then echo "$failures failure(s)"; exit 1; fi
echo "all stage-contract-assets checks passed"
