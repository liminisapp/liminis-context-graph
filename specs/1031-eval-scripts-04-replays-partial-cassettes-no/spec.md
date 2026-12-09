# Feature Specification: Eval scripts — cassette coverage check, baseline recorder, no self-judging, eval.yml build flag

**Feature Branch**: `fabrik/issue-1031`
**Created**: 2026-12-07
**Status**: Specified
**Input**: User description: "Eval scripts: 04 replays partial cassettes, no baseline recorder, self-judging, eval.yml LBUG_BUILD_FROM_SOURCE

Found during #1024 while rewriting `docs/eval-full-corpus-runbook.md` against the scripts.

1. **`04-full-run.sh` accepts a partial qwen cassette.** It checks only that its input cassettes are non-empty (`[ -s ]`), so after `03-capture-qwen.sh 25` it replays a 25-chunk cassette over the full corpus.
2. **No script records the baseline cassette `04` needs.** The runbook now uses `MODES=freeform 06-ontology-matrix.sh` to record it, or a hand command.
3. **The reference backend is judged against itself** in reference mode, always scoring 1.0, which costs three judge calls per chunk for nothing. There is no flag to skip it, so recording a baseline alone also pays for judging.
4. **`.github/workflows/eval.yml:25` still sets `LBUG_BUILD_FROM_SOURCE: \"1\"`.** CLAUDE.md says the source-build path is broken (duplicate-symbol link errors) and the flag was removed from `ci.yml`, `release.yml` and `bench.yml`.

**Acceptance:** `04` checks the cassette covers the requested chunks; a script (or `04`) records the baseline; the reference is not judged against itself (or a flag skips it); `eval.yml` drops the flag."

## Background

The full-corpus eval workflow (scripts `01`–`07` under `crates/eval/scripts/`) is run by hand and costs real money (hosted model calls plus judge calls) and hours of local-model time. While rewriting `docs/eval-full-corpus-runbook.md` against the scripts in #1024, four defects surfaced that either silently produce misleading results or waste spend:

1. **Partial cassettes are replayed as if complete.** `04-full-run.sh` only checks that the baseline and qwen cassettes are non-empty. A qwen cassette produced by `03-capture-qwen.sh 25` (a 25-chunk smoke capture) passes that check, and `04` then runs over the whole corpus. The uncovered chunks surface as cassette-miss errors, which distorts the error rate and the qwen-vs-baseline comparison, after the live (paid) candidate leg has already been spent.
2. **No first-class way to record the baseline cassette** that `04` replays as its reference. The runbook currently has to point at `MODES=freeform 06-ontology-matrix.sh` (a script for a different purpose) or a hand-written command.
3. **The reference backend is judged against itself.** In reference judge mode, the reference backend is compared to itself, which always scores 1.0 and costs three judge calls per chunk for no information. Because there is no way to skip it, a run whose only purpose is to record a baseline still pays for judging.
4. **`.github/workflows/eval.yml` still sets `LBUG_BUILD_FROM_SOURCE: "1"`.** The project documents the source-build path as broken (duplicate-symbol link errors against the prebuilt bundle) and has already removed the flag from `ci.yml`, `release.yml` and `bench.yml`; `eval.yml` was missed.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Refuse a cassette that doesn't cover the requested chunks (Priority: P1)

An operator runs `03-capture-qwen.sh 25` for a quick smoke capture, then later runs `04-full-run.sh` over the full corpus. Instead of silently replaying a 25-chunk cassette and burning the live Haiku leg and judge spend on a run that is mostly cassette misses, `04` stops before any paid work and tells the operator the cassette covers fewer chunks than the run needs, naming the cassette and the shortfall.

**Why this priority**: This is the only defect that wastes real money and yields a misleading result without any warning. The other items are cost or hygiene.

**Independent Test**: Capture a small qwen cassette, run `04` over a larger corpus selection, and confirm it exits non-zero before any live backend call, with a message naming the cassette and the coverage gap. Then run with a cassette that fully covers the selection and confirm it proceeds.

**Acceptance Scenarios**:

1. **Given** a qwen cassette covering 25 chunks and a run requesting the full corpus, **When** `04-full-run.sh` starts, **Then** it exits non-zero before any live or judge call, reporting how many requested chunks the cassette covers versus how many are needed.
2. **Given** a baseline cassette that is partial, **When** `04-full-run.sh` starts, **Then** it is rejected the same way.
3. **Given** both cassettes cover every requested chunk, **When** `04-full-run.sh` starts, **Then** it proceeds as it does today.
4. **Given** an operator intentionally wants to run with partial coverage, **When** they use the documented explicit override, **Then** `04` proceeds and states the coverage shortfall in its output.

---

### User Story 2 - Record the baseline cassette with a dedicated, judge-free command (Priority: P1)

An operator needs the baseline (reference) cassette that `04` replays. They run a purpose-built command, either a new script or a mode of an existing one, that records the baseline from the hosted reference model over the requested chunks, without pulling in the ontology matrix and without spending any judge calls.

**Why this priority**: `04` cannot run without a baseline cassette, and today producing one requires repurposing an unrelated script or hand-writing a command. It is a prerequisite step of the documented workflow.

**Independent Test**: Run the baseline recorder on a small chunk count and confirm it produces a cassette at the file name `04` expects, makes no judge calls, and that `04`'s coverage check accepts that cassette for the same chunk selection.

**Acceptance Scenarios**:

1. **Given** no baseline cassette exists, **When** the operator runs the baseline recorder, **Then** a baseline cassette appears at the name and location `04` expects.
2. **Given** a baseline cassette already exists, **When** the recorder runs, **Then** the existing cassette is preserved under the project's existing backup convention rather than truncated or overwritten.
3. **Given** the recorder runs, **When** it completes, **Then** no judge model was invoked and no judge cache or report was produced as a side effect.
4. **Given** a missing API key, **When** the recorder starts, **Then** it fails immediately with a clear message, as `04` does.

---

### User Story 3 - Don't judge the reference against itself (Priority: P2)

An operator runs an eval in reference judge mode. The reference backend is not scored against itself; only the non-reference backends are judged. A run whose goal is only to record a baseline can also skip judging entirely.

**Why this priority**: It saves three judge calls per chunk for a score that is 1.0 by construction, but nothing is wrong with the results; only spend is wasted.

**Independent Test**: Run a reference-mode eval with the reference plus one candidate over a small chunk set and count judge calls; the reference's self-comparison contributes none, and the report shows the reference as the baseline without a judged score of its own (or marks it as not applicable).

**Acceptance Scenarios**:

1. **Given** reference judge mode with a reference and two other backends, **When** the run completes, **Then** judge calls were made only for the two non-reference backends.
2. **Given** a run with only a reference backend (baseline recording), **When** it runs, **Then** zero judge calls are made.
3. **Given** the report is produced, **When** an operator reads it, **Then** the reference is not presented as having an earned judged score of 1.0, and existing consumers of the report (e.g. `05-score-only.sh`) still work.

---

### User Story 4 - eval.yml stops using the broken source-build flag (Priority: P2)

The eval GitHub workflow builds the way the other workflows do, using the prebuilt bundle, with no `LBUG_BUILD_FROM_SOURCE` setting.

**Why this priority**: Straight one-line cleanup, but leaving a documented-broken flag means the workflow can fail with duplicate-symbol link errors.

**Independent Test**: Inspect the workflow file for the flag; confirm none of `ci.yml`, `release.yml`, `bench.yml` or `eval.yml` sets it.

**Acceptance Scenarios**:

1. **Given** the repository, **When** workflows are searched for `LBUG_BUILD_FROM_SOURCE`, **Then** no workflow sets it.

---

### Edge Cases

- A cassette covers *more* chunks than requested (e.g. a full capture used for a smaller selection): this must pass the coverage check.
- A cassette covers the right number of chunks but a *different* set (e.g. captured with different chunking or ontology, so keys differ): the check must be based on whether the requested chunks are covered, not on raw line count.
- A cassette is non-empty but corrupt or has duplicate keys: existing refusal behavior from lcg-eval (#279) must be preserved; the new check must not mask it.
- The corpus selection is itself a subset (e.g. a chunk-count argument or `--all` versus a limit): coverage is judged against the *requested* selection, not the full corpus.
- Ontology runs: cassettes are not valid across ontology changes (keys differ); the coverage check should treat those chunks as uncovered rather than passing them.
- The baseline recorder run interrupted midway leaves a partial baseline cassette; `04`'s coverage check must then catch it.
- Judge cache entries from prior runs that include reference self-scores should not break the report or `05` re-scoring.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: Before any live backend call or judge call, `04-full-run.sh` MUST verify that both the baseline and qwen cassettes cover every chunk in the requested run, and MUST exit non-zero if either does not.
- **FR-002**: The coverage failure message MUST name the offending cassette and state how many requested chunks it covers versus how many are required, and MUST point at the step that produces it.
- **FR-003**: Coverage MUST be determined by whether the requested chunks are actually present in the cassette, not by non-emptiness or raw line count alone.
- **FR-004**: There MUST be a documented, explicit way to proceed despite a coverage shortfall, which prints the shortfall rather than silencing it. The default MUST be to refuse.
- **FR-005**: The existing non-empty check, and lcg-eval's existing refusals for identical, corrupt or duplicate-keyed cassettes (#279), MUST continue to work unchanged.
- **FR-006**: A script (new, or a mode of an existing one) MUST record the baseline cassette from the hosted reference model for the requested chunks, writing it at the file name `04-full-run.sh` reads.
- **FR-007**: The baseline recorder MUST NOT invoke the judge, MUST NOT require judge configuration, and MUST NOT depend on the ontology matrix script.
- **FR-008**: The baseline recorder MUST follow the repository's append-never-truncate convention for cassettes (back up any existing file before writing).
- **FR-009**: The baseline recorder MUST fail fast with a clear message when `ANTHROPIC_API_KEY` is unset or the release binary is missing, consistent with `04`.
- **FR-010**: In reference judge mode, the eval MUST NOT judge the reference backend against itself; judge calls are made only for non-reference backends.
- **FR-011**: A run with no non-reference backends (baseline recording only) MUST make zero judge calls.
- **FR-012**: The report MUST NOT present the reference as having a genuine judged score; reports and re-scoring paths that consume it (including `05-score-only.sh`) MUST continue to work.
- **FR-013**: `.github/workflows/eval.yml` MUST NOT set `LBUG_BUILD_FROM_SOURCE`, and no workflow in the repository may set it.
- **FR-014**: The script README(s) and `docs/eval-full-corpus-runbook.md` MUST be updated to describe the baseline recorder, the coverage check and its override, and to drop the `MODES=freeform 06-ontology-matrix.sh` workaround.
- **FR-015**: The scripts' existing self-test (`test-scripts.sh`) MUST cover the new coverage check and the baseline recorder's no-judge behavior without incurring paid calls.
- **FR-016**: Changes that alter lcg-eval's CLI, report shape or judge behavior MUST carry a changelog fragment in `changelog.d/` per project convention.

### Key Entities

- **Baseline cassette**: recorded replay of the hosted reference run, the reference leg in `04`.
- **Qwen cassette**: recorded replay of the local-model candidate under test, produced by `03`.
- **Candidate cassette**: output of `04`'s live hosted leg; an output, not an input to coverage checks.
- **Reference backend**: the backend the others are compared against; in reference judge mode it is the comparison anchor, not a judged subject.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: Running `04` against a 25-chunk qwen cassette over the full corpus makes zero paid calls and exits non-zero with a coverage message.
- **SC-002**: Running `04` with fully covering cassettes behaves as it did before this change (same legs, same outputs).
- **SC-003**: An operator can produce the baseline cassette from a clean checkout using one documented command, with zero judge calls, and `04` accepts the result for the same chunk selection.
- **SC-004**: In reference mode, judge calls per chunk drop from three (one per leg incl. the reference's self-comparison) to the count for non-reference legs only; a baseline-only run makes none.
- **SC-005**: No workflow file in the repository contains `LBUG_BUILD_FROM_SOURCE`.
- **SC-006**: The runbook no longer needs a workaround or a hand-written command to explain how the baseline is recorded.

## Assumptions

- "Requested chunks" means the selection `04` runs over (currently `--all`); coverage is checked against that selection.
- Whether the coverage check lives in the shell script or in lcg-eval itself is a design choice for Research/Plan; the spec only requires the behavior and that it fires before any paid call.
- The baseline recorder may be a new script (e.g. in the `01`–`07` numbering) or a mode of an existing one; either satisfies the acceptance criterion. A dedicated script is preferred for discoverability.
- Skipping the self-judge is done by default in reference mode (no flag needed); a separate explicit "no judge" control is only needed if baseline-only recording cannot already be expressed without judging.
- The coverage-override mechanism is an explicit opt-in (flag or env var), consistent with the scripts' existing configuration style.
- Existing judge-cache files that contain reference self-scores remain readable.
- `.github/workflows/eval.yml` otherwise builds correctly with the prebuilt bundle, as the sibling workflows do.

## Out of Scope *(optional)*

- Changing how cassette keys are computed or supporting ontology runs with the existing cassettes.
- Making the live candidate leg replayable (that independence is deliberate; see `04`'s header).
- Changing the judge model, prompts, or scoring methodology.
- Rewriting the runbook beyond the sections that describe these four items.
- Automating the 25-chunk-then-full capture flow in `03`.

## Source References *(optional)*

- `crates/eval/scripts/04-full-run.sh`, `03-capture-qwen.sh`, `05-score-only.sh`, `06-ontology-matrix.sh`, `test-scripts.sh`, `README.md`
- `.github/workflows/eval.yml` (line 25); `CLAUDE.md` (lbug prebuilt-bundle note)
- `docs/eval-full-corpus-runbook.md` (rewritten in #1024); #279 (cassette refusals), #263 (cassette capture), #248 (benchmark)
