# Feature Specification: Docs cleanup after #1024: stale code-tree pointers, test-providers.md, ontology example

**Feature Branch**: `fabrik/issue-1025`
**Created**: 2026-12-07
**Status**: Specified
**Input**: User description: "Docs and help-text cleanup left over from the #1024 refresh. It absorbs #1028 and #1029, which are closed in its favour; the three parts are independent and docs/text-only.

## Part 1: stale pointers in code-tree text (was this issue)

Found during the #1024 docs refresh. Code-tree text points at documentation that no longer exists or is out of date. #1024 is docs-only, so it was left alone.

**Where**
- `crates/eval/src/cli.rs:165-166` (`usage()`) and `crates/eval/scripts/README.md:43-44` cite top-level README sections that were removed. That content now lives in `docs/testing-and-evaluation.md`.
- `crates/eval/scripts/README.md` says `03` and `04` re-verify the model server; `04-full-run.sh` does not.
- `crates/eval/fixtures/retrieval-v2/README.md` says \"human review pending\" and calls `review.json` a pending template. `review.json` has `status: reviewed` (2026-11-18).
- `crates/eval/scripts/06-ontology-matrix.sh` header quotes Haiku self-agreement 0.869 / 0.422, which does not match the recorded run (0.956 judged entity F1, 0.380 strict edge F1, `docs/history/extraction-eval-2026-07.md`).
- `crates/eval/src/cassette.rs:172` (`CassetteRecord.call_type` doc comment) omits `judge_duplicates`; the pairwise skip message in `crates/eval/src/main.rs` names only `ANTHROPIC_API_KEY`, although the judge accepts any configured Anthropic provider.
- `crates/core/src/handlers/batch.rs:63` calls the feature `chunk_join`; the feature string is `chunk_join_inflight`. `scripts/stage-contract-assets.sh:19` has a stale `0.19.1` example.

**Expected:** each points at the current doc page (`docs/testing-and-evaluation.md`, `docs/eval-full-corpus-runbook.md`) and states current facts.

**Acceptance:** the strings above are corrected; `lcg-eval --help` names a page that exists.

## Part 2: `test-providers.md` (was #1028)

Found during #1024.

**Problem:** `docs/test-providers.md` is published on the site (every top-level `docs/*.md` is) and bundled into `llms-full.txt`, but it is not in `site/src/pages-order.mjs`, so it has no sidebar entry and no ordering. #1024 reviewed only the sidebar pages plus `index`, so this page has also had no content review against `main`.

**Expected:** either add it to `pages-order.mjs` (next to Testing & Evaluation) or decide it is deliberately unlisted; and review its content against `main` as #1024 did for the other pages.

**Acceptance:** the page has a sidebar entry (or a recorded reason not to), and its claims are verified against code.

## Part 3: ontology example (was #1029)

Found during #1024 (follow-up to #816).

**Problem:** `docs/examples/ontology.example.yaml` contradicts `docs/ontology.md`:
- L12-13 says strict mode drops off-vocabulary types post-extraction;
- L59-61 calls relation signatures informational.

`docs/ontology.md` (Modes and Edge direction sections) describes the current behaviour. The example also skips the newer optional fields. `docs/ontology.md` now says the example is short and that the page wins where they disagree; the example itself was out of #1024's scope (`docs/examples/` is unpublished).

**Acceptance:** the example's comments match `docs/ontology.md`, and it shows the current optional fields or says which it omits.

## Constraints

No behaviour change. Changelog fragment under Documentation if CONTRIBUTING requires one."

## Background

The #1024 docs refresh brought the published pages in line with `main` but was deliberately docs-only and sidebar-scoped. It left three groups of drift that this issue closes (it absorbs #1028 and #1029):

1. Help text, comments and READMEs in the code tree still cite top-level README sections that were removed (the content now lives in `docs/testing-and-evaluation.md`), and repeat a few facts that are no longer true (which scripts re-verify the model server, review status of the retrieval-v2 fixtures, recorded self-agreement numbers, the set of cassette call types, which API-key variable the pairwise judge honours, a feature-name string, and a stale version example).
2. `docs/test-providers.md` ships on the site and in `llms-full.txt` but has no sidebar entry or ordering, and has never been reviewed against `main`.
3. `docs/examples/ontology.example.yaml` contradicts `docs/ontology.md` on strict-mode behaviour and relation signatures, and omits the newer optional fields.

The change is text-only: no behaviour change anywhere.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Code-tree text points at current docs and states current facts (Priority: P1)

A developer or operator running `lcg-eval --help`, or reading the eval scripts README, fixture README, script headers or the listed source comments, is sent to pages that exist and reads facts that match the code and recorded results.

**Why this priority**: These are the strings users hit directly; a help text naming a nonexistent page is an outright broken pointer.

**Independent Test**: Run `lcg-eval --help` and follow the named page; grep each listed location for the old string and compare each corrected statement against the code or recorded document it cites.

**Acceptance Scenarios**:

1. **Given** the `usage()` text and `crates/eval/scripts/README.md`, **When** a reader follows the documentation pointer, **Then** it names `docs/testing-and-evaluation.md` (or `docs/eval-full-corpus-runbook.md` where the full-corpus run is meant) and that file exists.
2. **Given** `crates/eval/scripts/README.md`, **When** it describes model-server re-verification, **Then** it matches what `03` and `04-full-run.sh` actually do.
3. **Given** `crates/eval/fixtures/retrieval-v2/README.md`, **When** it describes review state, **Then** it reflects `review.json` as reviewed (2026-11-18), not a pending template.
4. **Given** the `06-ontology-matrix.sh` header, **When** it quotes Haiku self-agreement, **Then** the numbers match `docs/history/extraction-eval-2026-07.md` (0.956 judged entity F1, 0.380 strict edge F1).
5. **Given** the `CassetteRecord.call_type` doc comment and the pairwise skip message, **When** read, **Then** the comment lists `judge_duplicates` and the message names every Anthropic provider configuration the judge accepts, not only `ANTHROPIC_API_KEY`.
6. **Given** the comment in `handlers/batch.rs` and the example in `scripts/stage-contract-assets.sh`, **When** read, **Then** the feature is named `chunk_join_inflight` and the version example is no longer the stale `0.19.1`.

---

### User Story 2 - `test-providers.md` is listed in the sidebar and verified (Priority: P2)

A reader of the published site can find `test-providers.md` next to Testing & Evaluation, and trusts its claims because they were checked against code.

**Why this priority**: The page is already published, so discoverability and correctness matter, but nothing breaks without it.

**Independent Test**: Build the site and confirm the sidebar entry and position; for each factual claim in the page, confirm it against the code.

**Acceptance Scenarios**:

1. **Given** `site/src/pages-order.mjs`, **When** the site is built, **Then** the page appears in the sidebar directly after Testing & Evaluation.
2. **Given** the page's claims (names, flags, environment variables, behaviours), **When** each is compared with `main`, **Then** every one matches, and any that do not are corrected.

---

### User Story 3 - Ontology example agrees with the ontology page (Priority: P2)

A user copying `docs/examples/ontology.example.yaml` gets comments that match `docs/ontology.md`, and can see the current optional fields or is told which are omitted.

**Why this priority**: The example presently teaches behaviour that contradicts the authoritative page.

**Independent Test**: Read the example's comments against the Modes and Edge direction sections of `docs/ontology.md`; check that the example still parses as a valid ontology.

**Acceptance Scenarios**:

1. **Given** the strict-mode comment (around L12-13), **When** read, **Then** it describes strict-mode behaviour as `docs/ontology.md` (Modes) does, not "drops off-vocabulary types post-extraction".
2. **Given** the relation-signature comment (around L59-61), **When** read, **Then** it describes signatures as `docs/ontology.md` (Edge direction) does, not as informational.
3. **Given** the current optional ontology fields, **When** the example is read, **Then** it either demonstrates each or states which it omits.

---

### Edge Cases

- A cited location has moved lines since the issue was filed; fix by content, not by line number.
- A pointer to a removed README section may have no single replacement section; point at the page that now holds the content.
- A comment or doc claim turns out to be correct already; leave it unchanged.
- Editing the ontology example must not break any test or tooling that loads it.
- Editing Rust comments or strings must not change behaviour; the only user-visible effects are the help text and the skip message wording.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: The `usage()` text in `crates/eval/src/cli.rs` and the pointer in `crates/eval/scripts/README.md` MUST cite pages that exist (`docs/testing-and-evaluation.md` and/or `docs/eval-full-corpus-runbook.md`), not removed README sections.
- **FR-002**: `crates/eval/scripts/README.md` MUST state accurately which scripts re-verify the model server (not claiming `04-full-run.sh` does).
- **FR-003**: `crates/eval/fixtures/retrieval-v2/README.md` MUST describe `review.json` as reviewed (2026-11-18) and remove the "human review pending" / pending-template wording.
- **FR-004**: The `06-ontology-matrix.sh` header MUST quote the recorded Haiku self-agreement figures (0.956 judged entity F1, 0.380 strict edge F1) consistent with `docs/history/extraction-eval-2026-07.md`.
- **FR-005**: The `CassetteRecord.call_type` doc comment MUST list `judge_duplicates` alongside the other call types.
- **FR-006**: The pairwise skip message in `crates/eval/src/main.rs` MUST NOT imply only `ANTHROPIC_API_KEY` works; it MUST reflect any configured Anthropic provider the judge accepts.
- **FR-007**: The comment in `crates/core/src/handlers/batch.rs` MUST use the feature name `chunk_join_inflight`.
- **FR-008**: The version example in `scripts/stage-contract-assets.sh` MUST NOT use the stale `0.19.1`; it MUST use a current or clearly illustrative version.
- **FR-009**: `lcg-eval --help` MUST name a documentation page that exists in the repository.
- **FR-010**: `docs/test-providers.md` MUST have an entry in `site/src/pages-order.mjs`, placed directly after `testing-and-evaluation`.
- **FR-011**: Every factual claim in `docs/test-providers.md` MUST be checked against `main` and corrected where wrong.
- **FR-012**: The comments in `docs/examples/ontology.example.yaml` about strict mode and relation signatures MUST match `docs/ontology.md` (Modes, Edge direction).
- **FR-013**: `docs/examples/ontology.example.yaml` MUST either show the current optional ontology fields or state in a comment which it omits.
- **FR-014**: No behaviour change: edits are limited to comments, doc text, help/skip-message wording and the sidebar ordering list. Existing tests and the site build MUST still pass.
- **FR-015**: A changelog fragment `changelog.d/1025-<slug>.md` under a `### Documentation` heading MUST be added, since the help text and skip message wording are user-visible; it must not edit `CHANGELOG.md`.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: `lcg-eval --help` names a documentation path that exists in the repo (100% of doc paths it names resolve).
- **SC-002**: Searching the code tree finds none of the corrected stale strings (removed README-section pointers, "human review pending", 0.869 / 0.422, `chunk_join` without `_inflight`, `0.19.1` example).
- **SC-003**: The built site shows Test Providers in the sidebar immediately after Testing & Evaluation.
- **SC-004**: Zero known contradictions remain between `docs/examples/ontology.example.yaml` and `docs/ontology.md`.
- **SC-005**: The Rust test suite, clippy and the changelog fragment check pass with no new failures.

## Assumptions

- `docs/test-providers.md` should be listed (sidebar entry after Testing & Evaluation) rather than deliberately unlisted; the issue names this as the expected placement.
- Sidebar label is "Test Providers" unless the page's own title suggests otherwise.
- Where a version example is needed in the staging script, any current-looking or placeholder version is acceptable.
- The wording of the pairwise skip message may be changed because it is a message, not a protocol surface; no test is assumed to assert the old text (to be confirmed by the implementer).
- The ontology example is unpublished, so no site change is needed for Part 3.

## Out of Scope *(optional)*

- Any behaviour, schema, protocol or contract change.
- Re-reviewing other published pages already covered by #1024.
- Re-running evaluations or regenerating recorded results.
- Changing `docs/ontology.md` itself (it is the authority the example is aligned to).
