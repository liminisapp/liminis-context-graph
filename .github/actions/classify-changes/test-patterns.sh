#!/usr/bin/env bash
# Tests for the classify-changes patterns.
#
# This logic has been wrong before in a way nothing caught: a `set -e`
# interaction meant every genuinely docs-only PR failed closed and ran the full
# suite anyway (see the note in action.yml). It is also the thing standing
# between a code change and its test suite, so a mistake in the other direction
# is worse. Both directions are asserted here.
#
# Run: .github/actions/classify-changes/test-patterns.sh

set -uo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")"
# shellcheck source=patterns.sh
source ./patterns.sh

failures=0

# Mirrors the classification in action.yml: drop the docs-only exceptions, then
# apply the deny-list to what remains.
classify() {
  local files="$1" candidates
  candidates=$(echo "$files" | grep -Ev "$DOCS_ONLY_PATTERN") || true
  if echo "$candidates" | grep -Eq "$CODE_PATTERN"; then echo code; else echo docs; fi
}

expect() {
  local want="$1" files="$2" why="$3" got
  got=$(classify "$files")
  if [ "$got" = "$want" ]; then
    printf '  ok    %-6s %s\n' "$want" "$why"
  else
    printf '  FAIL  wanted %s, got %s: %s\n' "$want" "$got" "$why"
    failures=$((failures + 1))
  fi
}

echo "docs-only changes must skip the suite:"
expect docs 'docs/configuration.md' 'a documentation page'
expect docs 'site/astro.config.mjs' 'the documentation site'
expect docs 'site/src/content/docs/index.mdx
docs/index.md' 'site and docs together'
expect docs 'scripts/generate-docs-llms-full.sh' 'the llms bundle generator'
expect docs 'scripts/docs-publish-build.sh' 'the docs publish build'
expect docs 'scripts/docs-publish-latest-stable-version.sh' 'the docs publish helper'
expect docs '.github/workflows/docs-drift.yml' 'the docs drift workflow'
expect docs '.github/workflows/docs-publish.yml' 'the docs publish workflow'
expect docs 'README.md
CHANGELOG.md
docs/adr/0322-ci-docs-only-fast-path.md' 'prose across the repo'
expect docs 'changelog.d/904-changelog-fragments.md' 'a changelog fragment alone (#904)'
expect docs 'changelog.d/README.md' 'the fragment format note'
expect docs 'changelog.d/12-a.md
changelog.d/13-b.md' 'several fragments'
expect docs 'changelog.d/12-a.md
CHANGELOG.md' 'a fragment and a direct CHANGELOG.md edit'

echo
echo "code changes must run the suite:"
expect code 'crates/core/src/db.rs' 'Rust source'
expect code 'Cargo.toml' 'the workspace manifest'
expect code 'crates/service/Cargo.toml' 'a crate manifest'
expect code '.cargo/config.toml' 'the cargo config'
expect code '.github/workflows/ci.yml' 'the CI workflow itself'
expect code '.github/actions/classify-changes/patterns.sh' 'these patterns'
expect code '.github/actions/classify-changes/action.yml' 'the classifier itself'
expect code 'scripts/stage-openssl-rpath.sh' 'a script the build runs'
expect code 'scripts/assert-openssl-linkage.sh' 'the OpenSSL linkage guard'
expect code 'crates/eval/scripts/test-scripts.sh' 'a script the test job runs'
expect code 'contract/knowledge_lint.schema.json' 'a published response schema (#852)'
expect code 'contract/README.md' 'anything under contract/'
expect code 'scripts/assemble-changelog.sh' 'the changelog assembler (its self-test runs in lint)'
expect code 'scripts/test-assemble-changelog.sh' 'the changelog assembler self-test'
expect code 'contract/knowledge_lint.schema.json
changelog.d/852-x.md' 'a schema change with its fragment'
expect code 'changelog.d/12-a.md
crates/core/src/db.rs' 'a fragment alongside code'
expect code 'docs/configuration.md
crates/core/src/db.rs' 'docs alongside code'
expect code 'scripts/generate-docs-llms-full.sh
crates/core/src/db.rs' 'a docs script alongside code'

echo
echo "docs and data that Rust reads at compile time must run the suite (#1026):"
expect code 'docs/ipc-mcp-reference.md' 'read by capabilities.rs and default_group_warning.rs'
expect code 'docs/integrator-guide.md' 'read by the profile_list_matches_the_guide test'
expect code 'docs/test-providers.md' 'read by test_providers_contract.rs'
expect code 'docs/ipc-mcp-reference.md
changelog.d/1026-x.md' 'a test-read doc with its fragment'
expect code 'docs/ipc-mcp-reference.md
docs/configuration.md' 'a test-read doc beside an unrelated doc'
# --no-renames: a rename or delete reaches the classifier as the old path plus the new one.
expect code 'docs/test-providers.md
docs/test-providers-renamed.md' 'a rename of a test-read doc'
expect code 'docs/integrator-guide.md' 'a deletion of a test-read doc'
expect code 'assets/llm_pricing.json' 'the pricing table compiled into telemetry.rs'
expect code 'LBUG_EXTENSION_VERSION' 'the extension version pin compiled into lbug_extension_home.rs'
expect code 'crates/core/src/prompts/extract_edges.txt' 'a prompt compiled into the binary'
expect code 'crates/core/src/prompts/testdata/extract_edges_no_ontology.golden.txt' 'a prompt golden file'
expect code 'crates/eval/fixtures/retrieval-v2/query-variants.prompt.md' 'an eval fixture that looks like prose'
expect code 'crates/eval/fixtures/retrieval-v2/skeleton.json' 'an eval fixture'

echo
echo "unrelated docs keep the fast path, so the new entries are anchored (#1026):"
expect docs 'docs/ipc-mcp-reference-notes.md' 'a near-miss name'
expect docs 'docs/architecture.md' 'a page no test reads'
expect docs 'docs/adr/ipc-mcp-reference.md' 'same file name in a subdirectory'
expect docs 'docs/ipc-mcp-reference.md.bak' 'a suffix on a test-read name'
expect docs 'crates/core/src/prompts/README.md' 'prose next to the prompts'

echo
echo "new paths default to code, never to docs:"
expect code 'scripts/some-new-build-step.sh' 'an unrecognised script'
expect code '.github/workflows/some-new-workflow.yml' 'an unrecognised workflow'

echo
if [ "$failures" -ne 0 ]; then
  echo "$failures failure(s)"
  exit 1
fi
echo "all pattern classifications correct"
