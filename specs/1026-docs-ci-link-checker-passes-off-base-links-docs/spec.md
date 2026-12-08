# Feature Specification: Docs CI — catch off-base links and run Rust tests when docs they parse change

**Feature Branch**: `fabrik/issue-1026`
**Created**: 2026-12-07
**Status**: Specified
**Input**: User description: "Two docs-CI gaps found during #1024. It absorbs #1027, which is closed in its favour. CI and site-tooling only.

## Part 1: link checker passes off-base links (was this issue)

Found during #1024.

**Problem:** `site/scripts/check-links.mjs` (around L54-56) counts any URL that resolves **outside** `DOCS_BASE` as OK. A relative link such as `](../native/local-inference/README.md#...)` from a published page becomes `/native/local-inference/README/` on the site, which 404s, but passes `pnpm links` on both the root and the versioned build. Two such links existed (`configuration.md`, `retrieval-quality-evaluation.md`); #1024 fixed them by hand.

**Repro:** add `[x](../native/local-inference/README.md)` to any top-level `docs/*.md`, run `pnpm build && pnpm links` in `site/`: it passes.

**Expected:** the checker reports internal links that leave the docs base on the same host as broken (or `sync-docs.mjs` rewrites relative links to unpublished targets — `history/`, `releases/`, `research/`, `spikes/`, `examples/`, `../` — to GitHub URLs, as it already does for `adr/`).

**Acceptance:** the repro above fails the link check, and `docs-drift.yml` would catch it.

## Part 2: docs-only fast path skips the Rust tests that read docs (was #1027)

Found during #1024.

**Problem:** three Rust tests parse docs pages with `include_str!`:
- `crates/core/tests/it/capabilities.rs` and `crates/core/tests/it/default_group_warning.rs` read `docs/ipc-mcp-reference.md` (feature-strings table, example capabilities response, omitted-group table);
- `crates/service/src/mcp/tools.rs` (`profile_list_matches_the_guide`) reads the minimal-profile block in `docs/integrator-guide.md`;
- `crates/core/tests/it/test_providers_contract.rs` reads `docs/test-providers.md`.

`.github/actions/classify-changes/patterns.sh` classifies `docs/*.md` as docs-only, so a PR that touches only those pages skips the Rust job (ADR-0322), on push to `main` as well. A broken table merges green and fails on the next code PR.

**Expected:** a change to any doc file read by `include_str!` counts as code-relevant (or the classifier derives the list from `include_str!` sites).

**Acceptance:** a PR touching only `docs/ipc-mcp-reference.md` runs the Rust test job.

## Constraints

Required status-check names do not change. No change to docs content beyond what a newly caught broken link needs."

## Background

Two independent gaps in documentation CI, both found while landing #1024.

**Gap 1 — the link checker is blind to links that leave the docs site.** The published site is served under a base path. A relative link in a source doc that points outside the published docs tree (for example `../native/local-inference/README.md`, or into `history/`, `releases/`, `research/`, `spikes/`, `examples/`) is turned into a site URL that does not exist and returns 404. The checker currently treats every URL outside the base path as "someone else's business" (it exists so that deliberate root-relative references such as the version index and the version switcher's fixed-path fetch are not flagged). Side effect: genuinely broken same-host links outside the base also pass. Two such links shipped and were found by hand; #1024 fixed them. The same blind spot applies to both the root and the versioned builds.

**Gap 2 — docs-only PRs skip the Rust tests that parse docs.** CI has a fast path (ADR-0322) that skips the Rust build and tests when a PR touches only documentation. But several Rust tests read documentation pages at compile time and assert that tables and example blocks in them match the code. A PR that edits only one of those pages therefore skips the very tests that would validate it, merges green, and the breakage surfaces on the next unrelated code PR. The same classification applies on push to `main`.

The user's constraints: CI and site tooling only; required status-check names must not change; docs content may change only where a newly caught broken link demands it.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - A docs link that leaves the published site fails the link check (Priority: P1)

A docs author adds a relative link in a published page to a file that is not part of the published site (e.g. `../native/local-inference/README.md`). Today the build and link check pass and the published link 404s. After this change the link check fails and names the page and the link.

**Why this priority**: This is the originating bug; readers hit dead links in published documentation.

**Independent Test**: In a scratch copy, add `[x](../native/local-inference/README.md)` to a top-level `docs/*.md`, run `pnpm build && pnpm links` in `site/`, and confirm it fails; remove the link and confirm it passes.

**Acceptance Scenarios**:

1. **Given** a published page containing a relative link to an unpublished repository path, **When** the site is built and the link check runs, **Then** the check exits non-zero and reports the source page and the offending link.
2. **Given** the same page built with a versioned base path, **When** the link check runs with that base, **Then** it also fails.
3. **Given** the unmodified docs, **When** the link check runs on the root and versioned builds, **Then** it passes (no false positives, including for the version index and version-switcher references).
4. **Given** the docs-drift workflow runs on a pull request containing such a link, **When** its link-check job runs, **Then** that job fails.

---

### User Story 2 - Unpublished-target links are handled deliberately, not left to 404 (Priority: P2)

A docs author wants to point readers at a repository file that lives outside the published site (history, releases, research, spikes, examples, or a path above `docs/`). Rather than a dead site link, the reader reaches the content (e.g. on GitHub), or the author is told by the check to fix it.

**Why this priority**: Closes the loop for authors: Story 1 flags the problem; this gives it a defined resolution consistent with how `adr/` links are already handled.

**Independent Test**: Link from a published page to a file under each unpublished directory and confirm the outcome is either a working link to the repository host or a link-check failure — never a silent pass to a 404.

**Acceptance Scenarios**:

1. **Given** a published page linking to a file under an unpublished docs directory, **When** the site is built, **Then** the rendered link either points to a working repository-host URL or the link check fails — it never becomes an unreachable site URL that passes.

---

### User Story 3 - Editing a doc that a Rust test parses runs the Rust tests (Priority: P1)

A contributor opens a PR that changes only `docs/ipc-mcp-reference.md` (or `docs/integrator-guide.md`, or `docs/test-providers.md`). Today the Rust job is skipped. After this change the Rust test job runs, so a broken table or example is caught on the PR.

**Why this priority**: Prevents a green merge that breaks the next unrelated code PR, and the same on push to `main`.

**Independent Test**: Run the change classifier with a diff containing only `docs/ipc-mcp-reference.md` and confirm it reports code-relevant; repeat for a diff of only an unrelated docs page and confirm it still reports docs-only.

**Acceptance Scenarios**:

1. **Given** a PR touching only `docs/ipc-mcp-reference.md`, **When** CI classification runs, **Then** the Rust build and test jobs run rather than being skipped.
2. **Given** a PR touching only `docs/integrator-guide.md` or only `docs/test-providers.md`, **When** classification runs, **Then** the Rust test job runs.
3. **Given** a PR touching only a docs page that no Rust test reads, **When** classification runs, **Then** the docs-only fast path still applies.
4. **Given** a push to `main` touching only a test-read doc, **When** classification runs, **Then** the Rust job runs.

---

### User Story 4 - A newly added doc-reading test cannot silently reopen the gap (Priority: P3)

A developer later adds a Rust test that reads another docs page at compile time. The classifier should not quietly leave that page on the docs-only path.

**Why this priority**: Without it, the fix decays the next time someone adds a doc-parsing test; lower priority because the three current pages are covered by Story 3.

**Independent Test**: Add a test that reads a doc page not in the classifier's code-relevant set and confirm CI (or the classifier's own test) fails or the page is automatically treated as code-relevant.

**Acceptance Scenarios**:

1. **Given** a Rust source or test file that reads a `docs/` file at compile time, **When** CI runs, **Then** that doc is classified as code-relevant, or a check fails telling the developer to register it.

---

### Edge Cases

- Deliberate root-relative references outside the docs base (the version index, the version switcher's fixed-path fetch) must keep passing on both root and versioned builds.
- Anchor fragments on off-base links: the link is judged on its path, whether or not it carries `#...`.
- External links (different host, `mailto:`, etc.) remain out of scope of the internal check and unaffected.
- Images and other asset references (`src`, `srcset`) that resolve outside the base are treated the same as `href` links.
- A docs page both read by a Rust test and also changed alongside code: classification is unchanged (already code-relevant).
- Renamed or deleted test-read docs: the deletion/rename of such a page must also count as code-relevant.
- Existing exemptions in the classifier (docs-site-only scripts and workflows) must remain intact.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: The site link check MUST report as broken any internal (same-host) link or asset reference whose target resolves outside the docs base path and is not on an explicit allow-list of known deliberate out-of-base paths.
- **FR-002**: The allow-list in FR-001 MUST cover exactly the out-of-base references the site intentionally emits today (e.g. the version index and the version switcher's fixed-path fetch) so that unmodified docs pass on both root and versioned builds.
- **FR-003**: The link check's failure output MUST identify the source page and the offending link for off-base failures, in the same form as other broken links.
- **FR-004**: The link check MUST behave identically for root and versioned base paths with respect to FR-001.
- **FR-005**: Relative links from published docs to unpublished repository paths (`history/`, `releases/`, `research/`, `spikes/`, `examples/`, paths above `docs/`) MUST NOT result in a rendered site URL that 404s while passing checks: they are either rewritten to working repository-host URLs (as `adr/` links already are) or fail the link check.
- **FR-006**: The `docs-drift.yml` link-check job MUST fail on a pull request that introduces such a link, without renaming that job or any required status check.
- **FR-007**: The change classifier MUST treat each doc file currently read by a Rust `include_str!` (`docs/ipc-mcp-reference.md`, `docs/integrator-guide.md`, `docs/test-providers.md`) as code-relevant, so a PR or push touching only that file runs the Rust test job.
- **FR-008**: Docs pages not read by any Rust test MUST continue to take the docs-only fast path.
- **FR-009**: The classifier's own test suite MUST include cases for FR-007 (each test-read doc → code-relevant) and FR-008 (an unrelated doc → docs-only), including a deleted/renamed test-read doc.
- **FR-010**: There MUST be a guard so that a doc file read via `include_str!` that is not classified code-relevant is detected (either by deriving the set from the source or by a check that fails and names the file).
- **FR-011**: Required status-check names and job IDs MUST NOT change.
- **FR-012**: Docs content MUST NOT change except where a newly caught broken link requires a fix.

### Key Entities *(if applicable)*

- **Docs base path**: The URL prefix the published site is served under (root or versioned).
- **Out-of-base allow-list**: The small set of deliberate site-emitted references outside the docs base.
- **Test-read doc**: A file under `docs/` that a Rust test or source file reads at compile time.
- **Code-relevant classification**: The CI verdict that causes the Rust build/test jobs to run instead of being skipped.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: Adding `[x](../native/local-inference/README.md)` to any top-level `docs/*.md` makes the link check fail on both root and versioned builds; removing it makes the check pass.
- **SC-002**: Unmodified `docs/` passes the link check on root and versioned builds with zero new failures.
- **SC-003**: A diff touching only `docs/ipc-mcp-reference.md`, only `docs/integrator-guide.md`, or only `docs/test-providers.md` is classified code-relevant; a diff touching only an unrelated docs page is classified docs-only.
- **SC-004**: Adding a new compile-time doc read without registering it is caught by CI (or auto-classified) in 100% of cases.
- **SC-005**: Zero required status-check names or job IDs change.

## Assumptions

- The four `include_str!` doc sites listed in the issue are the complete current set; the work re-verifies this when implementing and covers any additional ones it finds.
- "Same host" off-base means a root-relative or relative internal URL; absolute URLs to other hosts are out of scope.
- Which resolution is chosen for FR-005 (rewrite to repository URLs vs. fail the check) is a low-impact, reversible choice left to Research/Plan; either satisfies the acceptance criteria. Failing the check is the minimum (FR-001), and rewriting is additive.
- ADR-0322's fail-safe direction (anything unknown defaults to code-relevant) is preserved.
- Any existing off-base links in current docs beyond the two #1024 already fixed are fixed minimally as FR-012 allows.

## Out of Scope *(optional)*

- Checking external (other-host) links.
- Changing which docs pages are published, or restructuring docs.
- Changing the Rust tests themselves or the content they assert on.
- Altering CI job names, required checks, or the broader ADR-0322 fast-path design beyond adding the test-read docs.

## Source References *(optional)*

- Issue #1024 (origin of both findings); #1027 (closed in favour of this issue)
- ADR-0322 (docs-only CI fast path)
- `site/scripts/check-links.mjs`, `site/scripts/sync-docs.mjs`, `.github/workflows/docs-drift.yml`, `.github/actions/classify-changes/patterns.sh`
