# Feature Specification: Docs: complete refresh pass of the published documentation site

**Feature Branch**: `fabrik/issue-1024`
**Created**: 2026-12-04
**Status**: Specified
**Input**: User description: "## Problem

The documentation site at https://docs.liminis.app/liminis-context-graph/ (built from `docs/` by `docs-publish.yml`; `v3rv.com/liminis-context-graph/` redirects there) has fallen behind the engine. Pages were patched one change at a time and were never re-read as a whole, so some contradict the current code and each other.

The evaluation pages are the worst. For example, `docs/extraction-quality-evaluation.md`:

- still says \"Measured results (this engine) — Status: Pending, not yet measured\" and \"Ontology-constrained results — Status: Pending\", although extraction, retrieval and graph-integrity evals have since been run on this engine (see `docs/history/extraction-eval-2026-07.md`, `docs/retrieval-experiments.md`, `docs/graph-integrity-evaluation.md` and the release notes in `docs/releases/`);
- leads with an April evaluation of a Python pipeline on a different corpus;
- links issues in the old `verveguy/liminis-context-graph` repo, which the other pages no longer do.

`docs/graph-integrity-evaluation.md` has 19 \"pending/not yet\" markers, and `docs/eval-full-corpus-runbook.md` was last changed in August. The other pages may be stale too, but nobody has checked them.

## Change

A complete refresh pass over every page the site publishes: `docs/index.md` and every page in `site/src/pages-order.mjs`:

getting-started, integrator-guide, configuration, embedding-options, ipc-mcp-reference, telemetry, ontology, operations, testing-and-evaluation, eval-full-corpus-runbook, extraction-quality-evaluation, retrieval-quality-evaluation, graph-integrity-evaluation, retrieval-experiments, release-process.

For each page:

1. **Check every claim against `main`** (as of 0.24.2): methods, params, response fields, feature strings, env vars and defaults, CLI flags (`lcg-eval --help`), file paths, the model names the engine uses, and the behaviour described. Fix what is wrong, and delete what no longer exists.
2. **Make the evaluation pages describe the present.** Each one leads with what the eval measures today, how to run it (the current `lcg-eval` commands and corpora: `retrieval-v2`, graph integrity, graph QA), and the latest **recorded** results, citing the run (date, version, model, corpus, cost where recorded).
   - Results come only from recorded sources: `docs/retrieval-experiments.md`, `docs/history/`, release notes and ADRs. Never estimate or invent a figure.
   - \"Pending\" sections whose measurement has since been made are replaced by the result. Ones still genuinely unmeasured say so in one line.
   - Pre-engine and superseded material (the April Python-pipeline rankings, old model guidance) moves to `docs/history/`, linked from the page in one sentence, not leading it.
   - `extraction-quality-evaluation` and `eval-full-corpus-runbook` decide whether they still describe a supported procedure. If the runbook describes a procedure the current `lcg-eval` cannot run, rewrite it to the current procedure or move it to history.
3. **Make the pages agree with each other:** one place for each fact, with the others linking to it. `configuration` is the source for env vars, and `ipc-mcp-reference` for methods and fields.
4. **Fix every link:**
   - old `verveguy/liminis-context-graph` links point to `liminisapp/liminis-context-graph`;
   - links between pages work under the versioned base (`/vX.Y.Z/` and the root);
   - no links to private repositories.
5. **Fix the edges:** `docs/index.md` and `getting-started` match current install and first-run. Each page's front-matter title matches its sidebar label.

## Constraints

- **Public repo:** results are reported as counts and metrics only, with no note titles, names or text from private workspaces or corpora.
- **Docs only:** no code changes. If a page reveals a code bug, file it separately and leave the page describing actual behaviour.
- **ADRs are records:** don't rewrite them. Pages may link to them.
- Keep URLs (page slugs) stable. If a page is removed or renamed, the sidebar (`pages-order.mjs`) changes with it and the PR lists the old URL.
- `CHANGELOG.md` and `docs/releases/` are history; leave them alone apart from link fixes.
- Follow the writing conventions already in CONTRIBUTING / CLAUDE.md.

## Acceptance criteria

1. Every page listed above has been reviewed. The PR has a table: page, what changed, and what was verified against code (or \"verified, no change\").
2. No page says an evaluation is \"pending\" or \"not yet run\" when a recorded run exists. Every quoted result cites its source run.
3. `grep -rn 'verveguy/liminis-context-graph' docs/*.md` returns nothing outside `docs/history/`, `docs/adr/` and `docs/releases/`.
4. The site builds (`site/`, as `docs-publish.yml` does). A link check over the built site finds no broken internal links.
5. Every env var, method, field and flag a page names exists on `main`. The PR says how this was checked (for example a script that greps each name against `crates/`).
6. A changelog fragment under Documentation (per CONTRIBUTING).

## Out of scope

- New evaluation runs: this pass documents what has been measured.
- ADR content, the CHANGELOG, release notes.
- Site design and theme, and the `docs-publish` workflow.

## References

`site/astro.config.mjs`, `site/src/pages-order.mjs`, `docs-publish.yml`, ADR-0295 and ADR-0477 (site and versioned publishing), `docs/retrieval-experiments.md`, `docs/history/`."

## Background

The documentation site at https://docs.liminis.app/liminis-context-graph/ is built from `docs/` by `docs-publish.yml`; `v3rv.com/liminis-context-graph/` redirects there. It has fallen behind the engine. Pages were patched one change at a time and never re-read as a whole, so some now contradict the current code and each other. Readers (integrators building clients, operators running the service, and anyone judging the engine's quality) cannot tell which statements are still true.

The evaluation pages are the worst:

- `extraction-quality-evaluation` still reports "Measured results (this engine) — Status: Pending, not yet measured" and "Ontology-constrained results — Status: Pending". Extraction, retrieval and graph-integrity evaluations have since been run on this engine and recorded in `docs/history/extraction-eval-2026-07.md`, `docs/retrieval-experiments.md`, `docs/graph-integrity-evaluation.md` and the release notes in `docs/releases/`. The page also leads with an April evaluation of a Python pipeline on a different corpus, and links issues in the old `verveguy/liminis-context-graph` repository.
- `graph-integrity-evaluation` has 19 "pending/not yet" markers.
- `eval-full-corpus-runbook` was last changed in August and may describe a procedure the current `lcg-eval` cannot run.

The other pages have not been checked. A survey at spec time found "pending"/"not yet" wording on 11 published pages. Most hits are on `ipc-mcp-reference` (37), `operations` (6), `retrieval-quality-evaluation` (6) and `ontology` (5). Some may be legitimate, for example a response field named `pending`. `verveguy/liminis-context-graph` links remain on `embedding-options`, `extraction-quality-evaluation` and `release-process`.

**How the site is put together (relevant to the link requirements):**
- Every top-level `docs/*.md` file is published as a page. The 15 pages in the sidebar list plus `index` are the reviewed set. `test-providers.md` is also published at the top level but is not in the sidebar.
- `docs/history/`, `docs/releases/`, `docs/research/`, `docs/spikes/` and `docs/examples/` are **not** published. Only links into `docs/adr/` are sent to GitHub automatically. A relative link from a published page to `history/…` or `releases/…` works on GitHub but 404s on the site.
- The site is built twice, at the root and under a versioned base (`/vX.Y.Z/`), and an internal-link checker runs over both builds (`docs-drift.yml`, ADR-0295, ADR-0477).
- `docs/llms.txt` (committed) carries a one-line description of each published page. `docs/llms-full.txt` is generated at publish time and must never be committed (ADR-0904).

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Evaluation pages report what has actually been measured (Priority: P1)

Someone deciding whether to trust the engine's extraction, retrieval or graph integrity opens an evaluation page. Each page tells them what is measured today, how to reproduce it with the current `lcg-eval`, and the latest recorded result with its source run. They are not told that something is "pending" when it has in fact been measured.

**Why this priority**: The evaluation pages are the most visibly wrong. They currently tell readers that measurements are missing when they exist, and lead with a different system's results. This undermines confidence in the whole site.

**Independent Test**: Read each evaluation page (`testing-and-evaluation`, `eval-full-corpus-runbook`, `extraction-quality-evaluation`, `retrieval-quality-evaluation`, `graph-integrity-evaluation`, `retrieval-experiments`). Check that each quoted figure traces to a recorded source, that the run instructions match `lcg-eval --help` on `main`, and that no "pending" statement contradicts a recorded run.

**Acceptance Scenarios**:

1. **Given** a recorded extraction run exists in `docs/history/` or the release notes, **When** a reader opens `extraction-quality-evaluation`, **Then** the page leads with what the eval measures and how to run it, then the latest recorded result, citing the run's date, engine version, model, corpus and cost (where recorded). It no longer says "Pending, not yet measured".
2. **Given** the April Python-pipeline evaluation is superseded, **When** a reader opens `extraction-quality-evaluation`, **Then** that material is not on the page. It lives under `docs/history/` and the page links to it in one sentence.
3. **Given** a graph-integrity measurement that has never been made, **When** a reader reaches its section, **Then** a single line says it is not yet measured, with no placeholder tables or speculative figures.
4. **Given** the runbook describes a procedure, **When** an operator follows it against the current `lcg-eval`, **Then** every command and flag works. If the procedure is no longer supported, the page has been rewritten to the current procedure or moved to history.

---

### User Story 2 - Reference pages match the code on `main` (Priority: P1)

An integrator or operator relies on `configuration`, `ipc-mcp-reference`, `integrator-guide`, `telemetry`, `ontology`, `operations` and `embedding-options` to build and run against the engine. Every method, param, response field, feature string, env var and default, CLI flag, file path and model name they read there exists on `main` and behaves as described.

**Why this priority**: Wrong reference material makes integrations fail. It is as important as the evaluation pages, but less visibly broken.

**Independent Test**: Extract every env var, method, field, feature string and flag the pages name, and confirm each one exists in the engine source on `main`. Spot-check the documented defaults and behaviour against the code.

**Acceptance Scenarios**:

1. **Given** a page names an env var, method, field or flag, **When** it is checked against `main`, **Then** it exists, and any stated default matches the code.
2. **Given** something a page documents has been removed from the engine, **When** the refresh is done, **Then** the page no longer mentions it.
3. **Given** a fact (for example an env var's meaning and default) appears on several pages, **When** the refresh is done, **Then** it is stated fully in one place (`configuration` for env vars, `ipc-mcp-reference` for methods and fields) and the other pages link to it.

---

### User Story 3 - Every link works, on every published base (Priority: P2)

A reader follows links between pages, to ADRs, to history material and to GitHub issues. The links work on the root site, on a versioned build (`/vX.Y.Z/`) and when the files are read on GitHub.

**Why this priority**: Broken links are a direct nuisance and CI enforces some of them. It ranks below correctness of content.

**Independent Test**: Build the site at the root and under a versioned base, as `docs-publish.yml`/`docs-drift.yml` do, and run the internal-link checker over both. Grep `docs/*.md` for `verveguy/liminis-context-graph` and for private-repository URLs.

**Acceptance Scenarios**:

1. **Given** a published page links to the old `verveguy/liminis-context-graph` repository, **When** the refresh is done, **Then** the link points to `liminisapp/liminis-context-graph`.
2. **Given** a published page links to an unpublished document (`docs/history/`, `docs/releases/`, research or spikes), **When** a reader follows it on the site, **Then** it resolves (for example to the file on GitHub) instead of 404ing.
3. **Given** both builds, **When** the link checker runs, **Then** it reports no broken internal links.

---

### User Story 4 - Landing and first-run pages match today's install (Priority: P2)

A newcomer lands on the site's index and follows `getting-started`. The install and first-run steps match the current release, and each page's title matches its sidebar label.

**Why this priority**: This is the first impression of the project, but the pages are smaller and probably closer to correct.

**Independent Test**: Compare `docs/index.md` and `getting-started` with the current release artifacts, install methods and first-run behaviour on `main`. Compare each published page's title with its label in the sidebar list.

**Acceptance Scenarios**:

1. **Given** the current release, **When** a newcomer follows `getting-started`, **Then** every install and first-run step is accurate.
2. **Given** any page in the sidebar, **When** it renders, **Then** its page title equals its sidebar label.

---

### Edge Cases

- **Legitimate uses of "pending" or "not yet".** These include a response field or status value named `pending`, or a feature that genuinely does not exist yet. They stay, so a marker count of zero is not the goal. The goal is that no statement contradicts a recorded run.
- **Recorded results that disagree with each other** (for example a release note and `retrieval-experiments` report different figures for what looks like the same metric). The page cites the most recent run with its source and does not average or reconcile the figures. If the disagreement cannot be explained from the records, it says so in one line.
- **A recorded result in a source that includes private-corpus detail** (note titles, entity names, quoted text). Only the counts and metrics are carried onto the public page.
- **A page that turns out to describe something wholly unsupported** (for example the runbook). It is rewritten or moved to history. If moved, it leaves the sidebar, and the PR lists the removed URL.
- **A code bug found during verification** (behaviour differs from what is clearly intended). It is filed as a separate issue, and the page describes the actual behaviour.
- **Links in `CHANGELOG.md` and `docs/releases/`.** Only links are fixed there; the content is history. A `verveguy` link in history, ADR or release files may stay (the acceptance grep excludes those directories).
- **The version at review time.** The issue says "as of 0.24.2". If `main` moves on during the work, claims are verified against `main` as it stands when the work is done.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: The reviewed set is `docs/index.md` plus every page in the site's sidebar list: getting-started, integrator-guide, configuration, embedding-options, ipc-mcp-reference, telemetry, ontology, operations, testing-and-evaluation, eval-full-corpus-runbook, extraction-quality-evaluation, retrieval-quality-evaluation, graph-integrity-evaluation, retrieval-experiments and release-process. Every page in this set MUST be reviewed in full.
- **FR-002**: Every method, param, response field, feature string, env var (with default), CLI flag (including `lcg-eval` subcommands and flags), file path and model name named on a reviewed page MUST exist on `main` and be described accurately. Anything that no longer exists MUST be removed from the page.
- **FR-003**: Each evaluation page MUST lead with three things, in order: what the evaluation measures today, how to run it with the current `lcg-eval` (including the current corpora such as `retrieval-v2`, graph integrity and graph QA, where applicable), and the latest recorded results.
- **FR-004**: Every quoted evaluation result MUST cite its source run: date, engine version, model, corpus and cost, where each is recorded. Results MUST come only from recorded sources (`docs/retrieval-experiments.md`, `docs/history/`, release notes, ADRs). No figure may be estimated, extrapolated or invented.
- **FR-005**: A section marked "pending", "not yet measured" or similar MUST be replaced by the recorded result when a recorded run exists. When no recorded run exists, it MUST be reduced to a single line saying the measurement has not been made.
- **FR-006**: Pre-engine and superseded material MUST move out of the published pages into `docs/history/`, and the page MUST link to it in one sentence that does not lead the page. This includes at least the April Python-pipeline rankings and the old model guidance.
- **FR-007**: `extraction-quality-evaluation` and `eval-full-corpus-runbook` MUST each either describe a procedure the current `lcg-eval` can run, or be moved to history. A page that is moved MUST be removed from the sidebar, and its old URL MUST be listed in the PR.
- **FR-008**: Each fact MUST have one authoritative location: `configuration` for env vars and CLI flags, and `ipc-mcp-reference` for methods, params and response fields. Other pages MUST link to that location instead of restating it in full. A brief mention with a link is acceptable.
- **FR-009**: All `verveguy/liminis-context-graph` links on published pages MUST point to `liminisapp/liminis-context-graph`. Published pages MUST NOT link to private repositories.
- **FR-010**: Every internal link on a published page MUST resolve on both the root build and the versioned (`/vX.Y.Z/`) build. This includes links to documents that are not published on the site (`docs/history/`, `docs/releases/`, research, spikes).
- **FR-011**: `docs/index.md` and `getting-started` MUST match the current install methods and first-run behaviour.
- **FR-012**: Each sidebar page's title MUST equal its sidebar label.
- **FR-013**: Published results MUST be reported as counts and metrics only. They MUST include no note titles, entity names or text from private workspaces or corpora.
- **FR-014**: The change MUST be documentation only: no change to engine code, the site's design or theme, or the `docs-publish` workflow. ADR content MUST NOT be rewritten. `CHANGELOG.md` and `docs/releases/` MAY change only to fix links.
- **FR-015**: Page slugs (URLs) MUST stay stable. Any page removed or renamed MUST be reflected in the sidebar, and the PR MUST list its old URL.
- **FR-016**: A code bug discovered during verification MUST be filed as a separate issue. The page MUST describe the engine's actual behaviour.
- **FR-017**: The PR MUST include a table with one row per reviewed page, giving what changed and what was verified against code ("verified, no change" where nothing changed). It MUST also describe how the names in FR-002 were checked against `main`.
- **FR-018**: The PR MUST add a changelog fragment under the `Documentation` section, following the repository's changelog-fragment convention, and MUST NOT edit `CHANGELOG.md` directly.
- **FR-019**: `docs/llms.txt`'s one-line description of each published page MUST stay accurate for any page whose scope changes, is moved or is removed.

### Key Entities *(if applicable)*

- **Published page**: a top-level `docs/*.md` file rendered on the site. The reviewed set is the sidebar list plus `index`.
- **Recorded run**: an evaluation result written down in `docs/retrieval-experiments.md`, `docs/history/`, a release note or an ADR, with whatever metadata (date, version, model, corpus, cost) was recorded with it.
- **Authoritative location**: the one page where a fact is stated in full (`configuration` for env vars and flags, `ipc-mcp-reference` for methods and fields).
- **History document**: superseded or pre-engine material kept under `docs/history/`. It is not published on the site and is reachable by link.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: All 16 pages in the reviewed set (index plus 15 sidebar pages) appear in the PR's review table, each with a change summary or "verified, no change".
- **SC-002**: No published page says an evaluation is "pending", "not yet measured" or "not yet run" when a recorded run of it exists. Every quoted result names its source run.
- **SC-003**: `grep -rn 'verveguy/liminis-context-graph' docs/*.md` returns no matches. Matches remain only under `docs/history/`, `docs/adr/` and `docs/releases/`.
- **SC-004**: The site builds at the root and under a versioned base, as CI does, and the internal-link checker reports zero broken links on both builds.
- **SC-005**: Every env var, method, field, feature string and flag named on a reviewed page is found in the engine source on `main`, by a reproducible check described in the PR. Zero names are left unresolved.
- **SC-006**: Every sidebar page's rendered title equals its sidebar label.
- **SC-007**: A `Documentation` changelog fragment for #1024 exists, and `CHANGELOG.md` is unchanged except for link fixes.
- **SC-008**: Published pages contain no note titles, entity names or quoted text from private corpora.

## Assumptions

- **Reference version.** Claims are verified against `main` as it stands when the work is done, which is at least 0.24.2. The worktree's starting point (0.24.1) is not the reference.
- **`test-providers.md`.** It is published at the top level but is outside the sidebar and is not in the reviewed set. It is still subject to the link fixes (SC-003, SC-004) because it is under `docs/*.md`. A full content review of it is follow-up work.
- **Unpublished link targets.** A link from a published page to `docs/history/`, `docs/releases/`, research or spikes may be resolved in whatever way keeps it working on both the site and GitHub (for example an absolute GitHub URL), as long as no site tooling or workflow changes. If the only workable fix needs a site-tooling change, that change is filed separately.
- **The "pending" wording on `ipc-mcp-reference` and other reference pages** is assumed to be mostly field or status names. Each instance is judged against FR-005 rather than removed mechanically.
- **Recorded sources include the eval-run records** already in the repository (`docs/retrieval-experiments.md`, `docs/history/`, `docs/releases/`, ADRs). Figures from anywhere else (chat, memory, unrecorded runs) are not used.
- **Superseded guidance moved to history** is moved as-is, with at most a short header noting that it is superseded and why. It is not rewritten.
- **`docs/llms-full.txt`** is generated and is not committed. It needs no change beyond what follows automatically from the page edits.
- **The issue's "as of 0.24.2" and the acceptance criteria are treated as binding.** The issue author's stated constraints (public repo, docs only, ADRs immutable, stable slugs) are not re-litigated.

## Out of Scope *(optional)*

- New evaluation runs: this pass documents only what has already been measured.
- Rewriting ADR content, `CHANGELOG.md` entries or release notes (link fixes excepted).
- Site design, theme, site build tooling, and the `docs-publish` / `docs-drift` workflows.
- Engine code changes, including fixes for bugs found during verification (filed separately).
- A full content review of published but unsidebarred pages (`test-providers.md`) and of unpublished directories (`docs/research/`, `docs/spikes/`, `docs/examples/`).

## Source References *(optional)*

- Issue #1024 (original request, preserved verbatim in **Input**).
- Site build and publishing: `site/astro.config.mjs`, `site/src/pages-order.mjs`, `site/scripts/sync-docs.mjs` (publishes top-level `docs/*.md` and sends only `adr/` links to GitHub), `site/scripts/check-links.mjs`, `.github/workflows/docs-publish.yml`, `.github/workflows/docs-drift.yml` (root and versioned-base builds, plus the link check).
- ADR-0295 (site), ADR-0477 (tag-based versioned docs publishing), ADR-0904 (changelog fragments; `llms-full.txt` not committed).
- Recorded evaluation sources: `docs/retrieval-experiments.md`, `docs/history/extraction-eval-2026-04.md`, `docs/history/extraction-eval-2026-07.md`, `docs/graph-integrity-evaluation.md`, `docs/releases/*.md`.
- Conventions: `CONTRIBUTING.md` (changelog fragments, `Documentation` section), `changelog.d/README.md`, project `CLAUDE.md`.
