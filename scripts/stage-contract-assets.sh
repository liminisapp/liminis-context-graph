#!/usr/bin/env bash
# Stage the published JSON Schemas as release assets (#852, ADR-0852; #937, ADR-0937).
#
# Usage: scripts/stage-contract-assets.sh <tag> <dest-dir> [contract-dir]
#
# Copies every schema into <dest-dir> (release.yml's `artifacts/`, which `gh release create`
# attaches wholesale) and writes <dest-dir>/contract-manifest.json. Three kinds of schema exist,
# each in its own place in contract/ and flattened into the release under a kind-specific name:
#
#   result    contract/<method>.schema.json                      -> <method>.schema.json
#   params    contract/params/<method>.params.schema.json        -> <method>.params.schema.json
#   progress  contract/progress/<method>.progress.schema.json    -> <method>.progress.schema.json
#
# The result names are the ones #852 published and never change. Two manifests are written:
#
#   contract-manifest.json  -- exactly the #852 shape and content: result schemas ONLY, one entry
#     per method, no `kind` field. Existing readers (including ones that key a map by `method`)
#     are unaffected by #937.
#       { "lcg_version": "0.19.1", "tag": "v0.19.1", "draft": "draft-07",
#         "schemas": [ { "method": "...", "file": "....schema.json", "sha256": "..." } ] }
#
#   contract-manifest-v2.json -- the complete index (#937): every result, params and progress
#     schema, each tagged with its `kind`. `method` repeats across kinds; entries are ordered by
#     method, then result, params, progress. Readers that want params or progress schemas use this.
#       { "lcg_version": "...", "tag": "...", "draft": "draft-07",
#         "schemas": [ { "method": "...", "kind": "result|params|progress",
#                        "file": "....schema.json", "sha256": "..." } ] }
#
# The committed schemas are version-free (so a version bump never churns them and never
# collides with the drift test); the manifest is where a release says which version they
# belong to (FR-009). It is generated here, never committed.
#
# Fails -- loudly, with the reason -- when the tag is empty, any of the three kinds has no
# schemas (a missing params/ or progress/ directory included), a schema is not valid JSON or does
# not declare draft-07, or the destination cannot be written. A release must never silently ship
# without its contract (SC-003).
set -euo pipefail

tag="${1:-}"
dest="${2:-}"
src="${3:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/contract}"

die() { echo "stage-contract-assets: $*" >&2; exit 1; }

[ -n "$tag" ] || die "missing <tag> argument"
[ -n "$dest" ] || die "missing <dest-dir> argument"
[ -d "$src" ] || die "contract directory not found: $src"
command -v jq >/dev/null || die "jq is required"

if command -v sha256sum >/dev/null 2>&1; then
  sha() { sha256sum "$1" | cut -d' ' -f1; }
else
  sha() { shasum -a 256 "$1" | cut -d' ' -f1; }
fi

shopt -s nullglob
results=("$src"/*.schema.json)
params=("$src"/params/*.params.schema.json)
progress=("$src"/progress/*.progress.schema.json)
[ "${#results[@]}" -gt 0 ] || die "no *.schema.json files in $src -- refusing to publish a release without its contract"
[ "${#params[@]}" -gt 0 ] || die "no params schemas in $src/params -- refusing to publish a release without its params contract"
[ "${#progress[@]}" -gt 0 ] || die "no progress schemas in $src/progress -- refusing to publish a release without its progress contract"

mkdir -p "$dest"
version="${tag#v}"
entries=()
result_entries=()
stage() { # <kind> <suffix> <file>...
  local kind="$1" suffix="$2"; shift 2
  local f name
  for f in "$@"; do
    name="$(basename "$f")"
    jq empty "$f" >/dev/null 2>&1 || die "$name is not valid JSON"
    [ "$(jq -r '."$schema" // ""' "$f")" = "http://json-schema.org/draft-07/schema#" ] \
      || die "$name does not declare the draft-07 meta-schema"
    cp "$f" "$dest/$name"
    entries+=("$(jq -n --arg m "${name%"$suffix"}" --arg k "$kind" --arg f "$name" --arg s "$(sha "$f")" \
      '{method: $m, kind: $k, file: $f, sha256: $s}')")
    if [ "$kind" = result ]; then
      result_entries+=("$(jq -n --arg m "${name%"$suffix"}" --arg f "$name" --arg s "$(sha "$f")" \
        '{method: $m, file: $f, sha256: $s}')")
    fi
  done
}
stage result   .schema.json          "${results[@]}"
stage params   .params.schema.json   "${params[@]}"
stage progress .progress.schema.json "${progress[@]}"

# The legacy manifest: result schemas only, the #852 shape (no `kind`).
printf '%s\n' "${result_entries[@]}" \
  | jq -s --arg v "$version" --arg t "$tag" \
      '{lcg_version: $v, tag: $t, draft: "draft-07", schemas: (. | sort_by(.method))}' \
  > "$dest/contract-manifest.json"

# The complete index: every kind, tagged.
printf '%s\n' "${entries[@]}" \
  | jq -s --arg v "$version" --arg t "$tag" \
      '{lcg_version: $v, tag: $t, draft: "draft-07",
        schemas: (. | sort_by([.method, ({"result": 0, "params": 1, "progress": 2}[.kind])]))}' \
  > "$dest/contract-manifest-v2.json"

echo "staged $((${#results[@]} + ${#params[@]} + ${#progress[@]})) schema(s) (${#results[@]} result, ${#params[@]} params, ${#progress[@]} progress) + contract-manifest.json + contract-manifest-v2.json for $tag into $dest"
