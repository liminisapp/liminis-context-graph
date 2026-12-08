# Classification patterns, sourced by action.yml and by test-patterns.sh.
#
# In their own file so the test exercises the patterns CI actually uses rather
# than a copy of them that can drift. Nothing here executes; it only assigns.

# Paths that mean "this PR touches code": the full suite must run.
# See docs/adr/0322-ci-docs-only-fast-path.md for the entry-by-entry rationale.
# `^contract/` (#852, ADR-0852): the published response schemas are verified by `cargo test`
# (drift and real-response validation), so a schema-only edit must not take the docs fast path.
#
# The last group (#1026, ADR-1026) is the non-Rust files that Rust code reads at
# compile time with `include_str!` / `include_bytes!`. They look like docs or data
# but the build or the tests consume them, so editing one must run the suite:
#   - three docs pages that tests parse (feature-strings table, example capabilities
#     response, omitted-group table, minimal-profile block, test-providers contract);
#   - the LLM pricing table, the extraction prompts (and their golden files), the
#     LBUG extension version pin and the eval fixtures, all compiled in or asserted on.
# Named, never by prefix: `^docs/` would send every docs PR through the full suite.
# `check-include-sites.sh` fails CI when an `include_*!` target is not matched here,
# so a new doc-parsing test cannot quietly reopen the gap. The classifier diffs with
# `--no-renames`, so a delete or rename shows up as the old path and is covered too.
# Push events never reach these patterns: action.yml returns code_changed=true for
# every non-pull_request event (ADR-0322 section 5).
INCLUDE_READ_PATTERN='^docs/(ipc-mcp-reference|integrator-guide|test-providers)\.md$|^assets/llm_pricing\.json$|^LBUG_EXTENSION_VERSION$|^crates/core/src/prompts/.*\.txt$|^crates/eval/fixtures/'
CODE_PATTERN='(\.rs$|Cargo\.(toml|lock)$|^\.cargo/|^\.github/workflows/|^\.github/actions/|^scripts/|^crates/eval/scripts/|^contract/|'"${INCLUDE_READ_PATTERN}"')'

# Paths that match CODE_PATTERN but feed only the documentation site, and are
# therefore removed from the candidate list before it is applied.
#
# `^scripts/` and `^\.github/workflows/` are deliberately broad and stay that
# way: a script or workflow added tomorrow must default to code-touching. These
# exceptions are named individually, never by prefix, so nothing new is exempted
# by accident. Each is a file the Rust build and test jobs demonstrably never
# invoke — ci.yml runs stage-openssl-rpath.sh, assert-openssl-linkage.sh and
# crates/eval/scripts/test-scripts.sh, and nothing else under scripts/;
# docs-drift.yml and docs-publish.yml are separate workflows that ci.yml neither
# calls nor shares a job with.
#
# The fail-safe direction of ADR-0322 is unchanged: this only ever moves a named
# path from "code" to "docs", never the reverse.
DOCS_ONLY_PATTERN='^(\.github/workflows/docs-(drift|publish)\.yml|scripts/(docs-publish-build|docs-publish-latest-stable-version|generate-docs-llms-full)\.sh)$'
