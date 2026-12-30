# Feature Specification: Replace the real-world example person name and the internal codename with fictional placeholders

**Feature Branch**: `fabrik/issue-986`
**Created**: 2026-12-01
**Status**: Specified
**Input**: User description: "Replace the example person name in the short-name and alias docs, specs and tests with fictional names. The short-name and alias work (#958, #959, #972, #973) uses a two-token person name as its main example: the full name, its abbreviated form `<first> A.`, and the bare first name. That name came from a community workspace and shouldn't be in the repository. Please replace it with fictional names before 0.22.0 is cut. For consistency, use the names ADR-0973 already uses: `Dana Whitfield`, `Dana W.` (for the abbreviated form), `Dana`, and `Dana Brandt` for the ambiguous second candidate. Keep a matching non-prefix example for `So`, such as `Da`. Where it appears in `v0.22.0-rc.2` (the example name, its abbreviated form, its surname alone, or the bare first name): `CHANGELOG.md` (0.22.0-rc.2 section); `docs/adr/0958-short-name-resolution.md`; `docs/ontology.md`, `docs/integrator-guide.md`, `docs/ipc-mcp-reference.md`; `specs/958-*/spec.md`, `specs/959-*/spec.md`, `specs/972-*/spec.md`; `crates/core/src/short_name.rs`, `crates/core/src/aliases.rs`; `crates/core/tests/it/short_name_resolution.rs`, `entity_aliases.rs`, `document_counters.rs`, `schema_migrate.rs`. The primary example in `crates/core/tests/it/short_name_resolution.rs` is the one to replace. A case-insensitive whole-word search for its first and last tokens finds every occurrence. Test behaviour is unchanged: this is a rename only. The issue and PR text for #952, #958, #959, #965, #969, #972 and #979 has already been edited to use the fictional names. Also: an internal product codename. `specs/162-knowledge-merge-entities-collapse/spec.md` (line 10) and `specs/164-cross-episode-entity-resolution/spec.md` (lines 6 and 10) list a duplicate-name count that includes an internal product codename, the second item in the list (`15 \"…\"`). Please replace it with `Project X`, as already done in the text of #162, #164 and #166. Additions (checked against `main` at `0bcb1247`): two more files on `main` carry the name: `changelog.d/958-short-name-resolution.md` (one line) and `docs/adr/0959-entity-aliases.md` (one line). `CHANGELOG.md` on `main` doesn't contain it; the 0.22.0 section is assembled from `changelog.d/` fragments when the release is cut, so fix the fragment, not `CHANGELOG.md`. Leave these alone: the matches under `native/local-inference/Tests/LocalInferenceTests/Fixtures/tokenizer-cache/` (`tokenizer.json`, `vocab.txt`) are tokenizer vocabulary, not the example. Words that merely contain the token, such as `resolve`, `solar` and `consolidate`, aren't matches either; use a whole-word search. Acceptance: after the change, a case-insensitive whole-word search for the example's first and last tokens matches nothing outside that tokenizer fixture directory, and a whole-word search for the codename matches nothing. `cargo test` passes with no assertion changes beyond the renamed strings."

## Background

The short-name and alias features (#958, #959, #972, #973) were documented, specified and tested using a real person's name taken from a community workspace as the main worked example: the full two-token name, its abbreviated form (`<first> A.`), its surname alone, and the bare first name. A real individual's name should not live in a public-facing repository's docs, specs, tests and changelog. The issue and PR text for #952, #958, #959, #965, #969, #972 and #979 has already been rewritten with fictional names; the repository content has not caught up. The change must land before 0.22.0 is cut so the name does not ship in a release.

Separately, three spec files list duplicate-name counts that include an internal product codename. The issue text of #162, #164 and #166 already uses the neutral placeholder `Project X`; the committed specs must match.

**Note on this spec:** it intentionally does not repeat the real name or the codename. Doing so would put them back into the repository via `specs/986-*/spec.md`, defeating the goal. The implementer identifies them from the primary example in the short-name resolution integration test and from the duplicate-name lists in specs 162 and 164.

This is a pure rename: no behaviour, algorithm, schema or contract changes.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Fictional example person in all docs, specs, fragments and code (Priority: P1)

A maintainer cutting 0.22.0 needs every occurrence of the real example name (full name, abbreviated form, surname alone, bare first name) replaced by the agreed fictional set, consistently across prose and code.

**Why this priority**: This is the privacy-motivated core of the issue and a release blocker.

**Independent Test**: Run a case-insensitive whole-word search for the old first and last name tokens over the repository, excluding the tokenizer fixture directory; it returns zero matches.

**Acceptance Scenarios**:

1. **Given** the repository after the change, **When** a case-insensitive whole-word search is run for the old first token and the old last token excluding `native/local-inference/Tests/LocalInferenceTests/Fixtures/tokenizer-cache/`, **Then** there are no matches.
2. **Given** the docs, specs, ADRs, changelog fragment and code comments that used the example, **When** they are read, **Then** the full name reads `Dana Whitfield`, the abbreviated form `Dana W.`, the bare first name `Dana`, and the ambiguous second candidate `Dana Brandt`, consistent with ADR-0973.
3. **Given** the changelog, **When** the 0.22.0 entry is checked, **Then** the fix lives in the `changelog.d/` fragment for #958 and `CHANGELOG.md` is not edited.

---

### User Story 2 - Tests keep their behaviour under the new names (Priority: P1)

A developer running the suite needs the renamed fixtures and assertions to behave exactly as before, including the non-prefix case that exercises the `So` short-name.

**Why this priority**: Guarantees the rename did not alter or weaken what the tests verify.

**Independent Test**: `cargo test` passes; the diff in test files consists only of renamed string literals (and any identifiers/comments derived from the name).

**Acceptance Scenarios**:

1. **Given** the renamed test fixtures, **When** `cargo test` is run, **Then** all tests pass with no assertion changes beyond the renamed strings.
2. **Given** the test that needs a non-prefix counterpart for `So`, **When** it is read, **Then** it uses a fictional non-prefix example such as `Da` that preserves the original prefix/non-prefix relationship.
3. **Given** the abbreviated form `Dana W.` and the ambiguous candidates `Dana Whitfield` / `Dana Brandt`, **When** short-name resolution tests run, **Then** matching, ambiguity and tie-breaking outcomes are identical to those before the rename.

---

### User Story 3 - Internal product codename replaced with `Project X` (Priority: P2)

A maintainer needs the internal product codename removed from the two cross-episode/merge specs so it matches the issue text already published.

**Why this priority**: Same disclosure concern but narrower and independent of the person-name rename.

**Independent Test**: A whole-word search for the codename matches nothing in the repository.

**Acceptance Scenarios**:

1. **Given** the duplicate-name list in the knowledge-merge-entities-collapse spec and in the cross-episode-entity-resolution spec, **When** the list is read, **Then** the second item names `Project X` with its original count unchanged.
2. **Given** the whole repository, **When** a whole-word search for the codename is run, **Then** there are no matches.

---

### Edge Cases

- **Tokenizer fixtures**: `tokenizer.json` and `vocab.txt` under `native/local-inference/Tests/LocalInferenceTests/Fixtures/tokenizer-cache/` contain the tokens as vocabulary and must not be modified.
- **Substring false positives**: words that merely contain a name token (e.g. `resolve`, `solar`, `consolidate`) must not be touched; use whole-word matching only.
- **Case variants**: the name may appear in different casings, as upper-case or quoted strings, or inside identifiers, test names and comments; all whole-word case-insensitive matches count.
- **Derived forms**: the abbreviated form and surname-alone usages need mapping to `Dana W.` and `Whitfield` (or the appropriate fictional equivalent) and must remain consistent within each file's examples.
- **Length or ordering dependencies**: if a test depends on the string length, character prefix, sort order, normalisation or tokenisation of the old name (e.g. prefix vs non-prefix relationship with `So`), the replacement must preserve that relationship, or any minimal necessary adjustment is explained in the PR.
- **Files on `main` but not in `v0.22.0-rc.2`**: the changelog fragment and the aliases ADR were found on `main`; the full set must be taken from a fresh search on the branch, not only from the list in the issue.
- **`CHANGELOG.md`**: it may contain the name in the rc.2 tag but not on `main`; only the fragment is edited on `main`.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: Every occurrence of the old example person's full name, abbreviated form, surname alone and bare first name in the repository outside the tokenizer fixture directory MUST be replaced with the fictional equivalents `Dana Whitfield`, `Dana W.`, the surname `Whitfield`, and `Dana` respectively.
- **FR-002**: Where an example needs an ambiguous second candidate, `Dana Brandt` MUST be used.
- **FR-003**: Where a test or doc needs a non-prefix counterpart for the `So` example, a fictional non-prefix example such as `Da` MUST be used, preserving the original prefix/non-prefix relationship.
- **FR-004**: The replacement MUST cover at least the files listed in the issue: the 0.22.0 changelog entry, `docs/adr/0958-short-name-resolution.md`, `docs/adr/0959-entity-aliases.md`, `docs/ontology.md`, `docs/integrator-guide.md`, `docs/ipc-mcp-reference.md`, the specs for #958, #959 and #972, `crates/core/src/short_name.rs`, `crates/core/src/aliases.rs`, and the integration tests `short_name_resolution.rs`, `entity_aliases.rs`, `document_counters.rs`, `schema_migrate.rs`, plus any further file a whole-word search finds.
- **FR-005**: The changelog fix MUST be made in the fragment `changelog.d/958-short-name-resolution.md`; `CHANGELOG.md` MUST NOT be edited.
- **FR-006**: The internal product codename in the duplicate-name lists of the specs for #162 and #164 MUST be replaced with `Project X`, keeping the associated count and list order unchanged.
- **FR-007**: Files under `native/local-inference/Tests/LocalInferenceTests/Fixtures/tokenizer-cache/` MUST NOT be modified.
- **FR-008**: The change MUST be a rename only: no test assertion, expected value, logic, schema or public contract changes beyond the renamed strings.
- **FR-009**: Replacements MUST use whole-word matching so that unrelated words containing the tokens are untouched.
- **FR-010**: The spec, PR description and commit messages for this issue MUST NOT themselves reproduce the old name or the codename.

### Key Entities *(if applicable)*

- **Example person name**: the fictional set `Dana Whitfield` (full), `Dana W.` (abbreviated), `Whitfield` (surname alone), `Dana` (bare first name), `Dana Brandt` (ambiguous second candidate), and `Da` (non-prefix counterpart for `So`).
- **Codename placeholder**: `Project X`, replacing an internal product codename.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: A case-insensitive whole-word search for the old example's first and last tokens returns zero matches outside the tokenizer fixture directory.
- **SC-002**: A whole-word search for the internal codename returns zero matches in the repository.
- **SC-003**: `cargo test` passes, with test-file changes consisting only of renamed strings (no assertion logic changes).
- **SC-004**: `git diff` for the tokenizer fixture directory and `CHANGELOG.md` is empty.
- **SC-005**: The fictional names used across the touched docs, specs and tests are consistent with ADR-0973's examples.

## Assumptions

- The surname-alone form maps to `Whitfield`, and `Dana` is the fictional bare first name, as ADR-0973 uses.
- `Da` is an acceptable non-prefix counterpart for `So`; if the original example relied on a different relationship, an equivalent fictional value preserving it is acceptable.
- ADR-0973 and the changelog fragment exist on `main` (checked at `0bcb1247`) and this work is based on or rebased onto that state.
- No new ADR is required, since this is a rename with no design decision; if one were wanted it would follow the `docs/adr/<issue_number>-<slug>.md` convention.
- A changelog fragment for this issue is not needed because nothing user-visible changes; the existing fragment is only edited in place. If CI requires one, it can be added as `changelog.d/986-<slug>.md`.
- Git history and the already-published `v0.22.0-rc.2` tag are not rewritten.

## Out of Scope *(optional)*

- Rewriting git history or the published `v0.22.0-rc.2` tag or release notes.
- Editing issue and PR text, which is already done for #952, #958, #959, #965, #969, #972, #979, #162, #164 and #166.
- Renaming anything in the tokenizer fixture files.
- Any behaviour, algorithm or contract change to short-name resolution or aliases.
- Introducing a repository check (CI guard) against real names, which could be a follow-up.

## Source References *(optional)*

- Issues #958, #959, #972, #973 (short-name and alias work); #162, #164, #166 (codename placeholder already applied)
- ADR-0973 (source of the fictional names)
- `changelog.d/README.md` (changelog fragment format)
