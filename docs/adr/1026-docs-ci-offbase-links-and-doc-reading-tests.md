# ADR-1026: Docs CI — Off-Base Links Fail, and Files Rust Reads at Compile Time Are Code-Relevant

**Status**: Accepted
**Date**: 2026-12-07
**Issue**: #1026 (absorbs #1027)
**Extends**: [ADR-0322](0322-ci-docs-only-fast-path.md) (the docs-only fast path),
[ADR-0477](0477-tag-based-versioned-docs-publishing.md) (root and versioned builds)

## Context

Two gaps in documentation CI, both found while landing #1024.

**The link checker passed links that leave the site.** `site/scripts/check-links.mjs` returned "OK"
for any URL outside `DOCS_BASE`, on the theory that `versions.json` and the version switcher's
fixed-path fetch live there. But a relative `](../native/local-inference/README.md)` in a published
page is rewritten by `sync-docs.mjs` to `../../native/local-inference/README/`, which resolves above
the base, 404s on the site, and passed `pnpm links` on both builds. Two such links shipped.

**The fast path skipped tests that read docs.** Three docs pages are embedded in Rust tests with
`include_str!`, and a handful of non-doc files (prompts, the pricing table, the extension version,
eval fixtures) are embedded in the binary or in tests. `.md`, `.txt` and `.json` match nothing in
`CODE_PATTERN`, so a PR touching only one of them was classified docs-only, skipped the Rust job and
merged green; the failure surfaced on the next code PR.

## Decision

### 1. A same-host link outside the base is broken

`resolves()` no longer exempts URLs outside `BASE`. They are checked against an exact-path
allow-list, `ALLOWED_OFF_BASE`, never a prefix (a prefix would let `../x` escapes back in). The
list is empty: building the site on the root base and on a versioned base and dumping every
out-of-base URL showed none. The switcher's references are built inside an inline script, not as
`href`/`src`/`srcset` attributes, so the scan never sees them. The rule is identical for both
bases because it depends only on `DOCS_BASE`. Fragments and queries are stripped before judging;
`src` and `srcset` go through the same path as `href`. Failures print as `<page> -> <link>`, as
before.

### 2. Fail the check; do not rewrite to GitHub

Relative links into `history/`, `releases/`, `research/`, `spikes/`, `examples/` already resolved
in-base to a page that does not exist, and the checker already failed them. Only `../` escapes were
newly caught. `sync-docs.mjs` is **not** extended to rewrite such links to GitHub URLs, as it does
for `adr/`: that needs path resolution against the repository root, a regex that covers non-`.md`
files, and a decision per missing target, and a wrong guess ships a silent wrong URL. An author who
wants a working link to an unpublished file uses an absolute GitHub URL. Revisit if authors keep
tripping on it.

`site/scripts/test-check-links.mjs` (run by `pnpm test:links` and by `docs-drift.yml`'s existing
`check-internal-links` job) pins the behaviour on a fixture `dist`, on both bases.

### 3. Files Rust reads at compile time are named in `CODE_PATTERN`

`patterns.sh` gains `INCLUDE_READ_PATTERN`, folded into `CODE_PATTERN`: the three docs pages
(`ipc-mcp-reference`, `integrator-guide`, `test-providers`), `assets/llm_pricing.json`,
`LBUG_EXTENSION_VERSION`, `crates/core/src/prompts/**/*.txt` and `crates/eval/fixtures/`. Entries
are named, never `^docs/`, so every other docs page keeps the fast path. The deny-list only grows,
so ADR-0322's fail-safe direction is unchanged. The classifier diffs with `--no-renames`, so a
rename or deletion of such a file is the old path and is covered.

Push events needed no change: `action.yml` already returns `code_changed=true` for every
non-`pull_request` event (ADR-0322 §5). The "on push to main as well" half of #1027 was stale.

### 4. A guard, not a derivation

`check-include-sites.sh` scans `crates/**/*.rs` for `include_str!`/`include_bytes!` (including calls
rustfmt wrapped over lines), resolves each literal path against the including file, and fails,
naming both, when the target does not match `CODE_PATTERN`. A non-literal argument (`concat!`,
`env!`) also fails, since it cannot be resolved. It runs, with its self-test, as a step in the
unconditional `changes` job, next to `test-patterns.sh`: no job is added or renamed, so no required
status check changes.

The patterns stay static and unit-tested rather than computed from source at classify time, which
would put a source scan inside the fail-safe path.

## Consequences

- A PR touching only one of the listed files now runs the full Rust job (about 15–20 minutes).
  Correct for these files; they feed the build or the tests.
- Adding a doc-parsing test, or any `include_*!` of a non-Rust file, turns the `changes` job red
  until the file is added to `INCLUDE_READ_PATTERN` and given a case in `test-patterns.sh`.
- Runtime reads (`std::fs::read_to_string` on `docs/`) are invisible to the guard. None exist today.
- A genuinely broken off-base link now fails the docs-drift link check; the fix is in the source
  page, never in `docs/*.md` rewriting.
