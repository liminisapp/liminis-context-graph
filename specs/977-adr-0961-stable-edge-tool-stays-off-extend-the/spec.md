# Feature Specification: Keep the stable edge tool off by default and extend its flip gate (ADR-0961 amendment)

**Feature Branch**: `fabrik/issue-977`
**Created**: 2026-12-01
**Status**: Specified
**Input**: User description: "Docs-only follow-up to #961 (community report #955), from the v0.22.0-rc.1 live A/B test (results on #955).

## Problem

ADR-0961 lets the `LCG_EXTRACTION_STABLE_EDGE_TOOL` default flip to `on` once a live run passes a gate on endpoint resolution: `edges_dropped_unresolvable` up by no more than 10% relative, and the resolution rate down by no more than 1 point.

The rc.1 run passed that gate as written, but extraction got worse with the switch on:
- about 23% fewer edges inserted (276 against 357 on average);
- `edges_signature_mismatch` about 2.5× higher (19 against 7.5);
- much more variation between runs (302 and 249, against 356 and 357).

The gate only sees endpoints that fail to resolve. It doesn't see edges the model never emits, or edges that resolve to the wrong type.

## Change

Amend `docs/adr/0961-prompt-caching-all-models-stable-edge-tool.md` (the paragraph "The default flips to `on` only after a live run passes the gate…"):

1. **The default stays `off`.** Record the rc.1 measurement (the tables posted on #955) as the first run against the gate, and why it doesn't justify flipping.
2. **Extend the gate.** A flip now also needs, averaged over at least two runs per setting on the same corpus:
   - inserted edges down by no more than 5% relative;
   - `edges_signature_mismatch` up by no more than 10% relative;
   - inserted-edge counts between runs of one setting within 10% of each other.

   The existing endpoint-resolution conditions stay.
3. Add a changelog fragment line (Documentation), or edit the existing #961 fragment, since 0.22.0 is unreleased. It says the stable edge tool stays off by default and states the gate. Keep the option itself and its docs.

## Acceptance criteria

- The ADR states the extended gate and records the rc.1 numbers with their source (#955).
- `docs/ipc-mcp-reference.md` or `docs/operations.md`, wherever `LCG_EXTRACTION_STABLE_EDGE_TOOL` is documented, says it's off by default and why, and links the ADR section.
- No code change."

## Background

ADR-0961 (#961) added the opt-in `LCG_EXTRACTION_STABLE_EDGE_TOOL` option. With it `on`, the Anthropic edge-extraction tool is identical across calls, so edge calls can use the prompt cache. The ADR keeps the default `off` and says it flips to `on` only after a live run passes a gate. That gate looks only at endpoint resolution: `edges_dropped_unresolvable` up by no more than 10% relative, and the resolution rate (`inserted / (inserted + dropped_unresolvable)`) down by no more than 1 percentage point.

The v0.22.0-rc.1 live A/B test (community report #955) passed that gate as written, but extraction quality got worse with the option on:

- About 23% fewer edges inserted (276 against 357 on average).
- `edges_signature_mismatch` about 2.5× higher (19 against 7.5).
- Much more variation between runs (302 and 249 with the option on, against 356 and 357 with it off).

The gate only sees endpoints that fail to resolve. It cannot see edges the model never emits, or edges that resolve to the wrong type. This issue closes that gap in the written decision. It changes documentation only.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - The ADR records the rc.1 result and the extended gate (Priority: P1)

A maintainer deciding whether to flip the default reads ADR-0961. It tells them the default stays `off`, what the first live run measured and why that did not justify a flip, and exactly what a future run must show.

**Why this priority**: The ADR is the source of truth for the flip decision. If it keeps the old gate, the next measurement could flip the default on the same blind spot.

**Independent Test**: Read the amended ADR section on its own. It should state the rc.1 numbers with their source, the conclusion, and the full extended gate, without needing #955 open.

**Acceptance Scenarios**:

1. **Given** the amended ADR, **When** a maintainer reads the flip-gate section, **Then** it says the default stays `off`.
2. **Given** the amended ADR, **When** a maintainer looks for the rc.1 evidence, **Then** it finds the inserted-edge counts, `edges_signature_mismatch` values and run-to-run spread, with #955 named as the source.
3. **Given** the amended ADR, **When** a maintainer plans a new A/B run, **Then** the gate lists the existing endpoint-resolution conditions plus the three new conditions, and says the runs are averaged over at least two runs per setting on the same corpus.
4. **Given** the rc.1 numbers, **When** compared against the extended gate, **Then** the ADR shows the run fails it (inserted edges down about 23% against a 5% limit, signature mismatches about 2.5× against a 10% limit, and spread of about 20% between runs of the `on` setting against a 10% limit).

---

### User Story 2 - Operators see that the option is off by default and why (Priority: P2)

An operator reading the configuration reference sees `LCG_EXTRACTION_STABLE_EDGE_TOOL` described as off by default, with the reason and a link to the ADR section. They do not assume it is a cost saving with no downside.

**Why this priority**: The option is user-visible. Operators who enable it for the cache savings should know the measured extraction-quality cost.

**Independent Test**: Open the configuration reference entry for the option. It states the default, the reason, and a working link to the ADR flip-gate section.

**Acceptance Scenarios**:

1. **Given** the option's entry in the configuration reference, **When** an operator reads it, **Then** it says the default is `off`, summarizes the rc.1 finding (fewer edges, more signature mismatches, more variation), and links the ADR section.
2. **Given** the entry, **When** an operator reads the sentence about when the default flips, **Then** it matches the extended gate in the ADR and does not describe only the endpoint-resolution gate.

---

### User Story 3 - The release notes carry the decision (Priority: P3)

A reader of the 0.22.0 release notes learns that the stable edge tool stays off by default and what a flip would require.

**Why this priority**: 0.22.0 is unreleased, so the notes can state this before anyone relies on the option.

**Independent Test**: Read the changelog fragment(s) for #961 and #977. The fragment text says the option stays off by default and states the gate.

**Acceptance Scenarios**:

1. **Given** the changelog fragments, **When** they are assembled, **Then** the 0.22.0 notes say the stable edge tool stays off by default and state the extended gate (in the Documentation category, or by editing the existing #961 fragment).
2. **Given** the existing #961 fragment, **When** it still says "Off by default until a live run passes the endpoint-quality gate", **Then** it is reworded or supplemented so it no longer implies the endpoint gate alone decides a flip.

---

### Edge Cases

- The #955 tables may show more detail than the headline numbers in this issue. The ADR records the headline figures (the means and the per-run edge counts) and links #955 for the rest.
- The ADR's "Measurement status: not measured" paragraph is now out of date. It must be updated to say the rc.1 run produced the first measurement.
- The gate has two kinds of condition. The existing and new relative-change conditions compare the `on` average with the `off` average. The spread condition applies within each setting. The ADR wording must make that distinction clear.
- Other documents may repeat the old "flips after the endpoint gate" wording (the configuration reference and the #961 changelog fragment). All of them must agree with the amended ADR.
- The #977 changelog fragment, if added, follows the repo's changelog fragment rules and does not edit `CHANGELOG.md`.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: The ADR-0961 flip-gate paragraph states that the `LCG_EXTRACTION_STABLE_EDGE_TOOL` default stays `off`.
- **FR-002**: The ADR records the v0.22.0-rc.1 live A/B measurement as the first run against the gate, with #955 as its source. It records these figures:
  - inserted edges: 276 with the option on, against 357 off (average);
  - `edges_signature_mismatch`: 19 on, against 7.5 off (average);
  - per-run inserted-edge counts: 302 and 249 on, against 356 and 357 off.
- **FR-003**: The ADR states that the rc.1 run passed the original endpoint-resolution gate as written, and explains why that did not justify flipping the default. The gate sees only unresolved endpoints, not edges the model never emits or edges that resolve to the wrong type.
- **FR-004**: The ADR keeps the existing endpoint-resolution conditions (`edges_dropped_unresolvable` up by no more than 10% relative, resolution rate down by no more than 1 percentage point) and adds three conditions. All of them are evaluated on averages over at least two runs per setting on the same corpus:
  - average inserted edges with the option on are down by no more than 5% relative to off;
  - average `edges_signature_mismatch` with the option on is up by no more than 10% relative to off;
  - inserted-edge counts across the runs of one setting are within 10% of each other.
- **FR-005**: The ADR states that a flip requires every condition, existing and new, to pass. If the gate fails, `off` stays the default and the measurement is recorded in the ADR.
- **FR-006**: The ADR's measurement-status text is updated to say the rc.1 run is the first measurement and that it fails the extended gate.
- **FR-007**: The documentation that describes `LCG_EXTRACTION_STABLE_EDGE_TOOL` (the configuration reference entry) states that the default is `off` and why, replaces the sentence about flipping after the endpoint gate with the extended gate or a pointer to it, and links the ADR flip-gate section.
- **FR-008**: A changelog fragment says the stable edge tool stays off by default and states the extended gate. Either a new fragment for #977 (Documentation category) or an edit to the existing #961 fragment satisfies this. After the change, no fragment implies that the endpoint gate alone decides a flip.
- **FR-009**: The option itself, its behavior and its existing documentation are kept. No code, schema, contract or test files change.
- **FR-010**: The ADR keeps its existing file name and number. The amendment is made in place.

### Key Entities *(if applicable)*

- **Flip gate**: The set of measured conditions that must all hold before the `LCG_EXTRACTION_STABLE_EDGE_TOOL` default may change to `on`.
- **rc.1 measurement**: The first live A/B run of `off` against `on` (v0.22.0-rc.1, reported on #955), recorded as evidence in the ADR.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: A reader of ADR-0961 alone can state the default (`off`), all six gate conditions (two existing, three new, and the "at least two runs per setting on the same corpus" averaging rule), and the three rc.1 headline figures with their source.
- **SC-002**: Every place that describes when the default flips (ADR, configuration reference, changelog fragments) gives the same gate. A search for the old endpoint-only wording finds none that is still current.
- **SC-003**: The option's entry in the configuration reference contains the words "off" and "default" and a link that resolves to the ADR flip-gate section.
- **SC-004**: The change set contains only documentation and changelog fragment files, with no code files.

## Assumptions

- The configuration reference, `docs/configuration.md`, is where `LCG_EXTRACTION_STABLE_EDGE_TOOL` is documented today. The issue names `docs/ipc-mcp-reference.md` or `docs/operations.md`, but neither is the actual home, so the reference that exists is updated. If the option appears in another user-facing doc, that doc is updated too.
- The headline figures in this issue match the tables on #955 and are recorded as given. The implementer may check the #955 tables for the per-setting means and add detail, but must not alter the numbers.
- "Inserted-edge counts between runs of one setting within 10% of each other" is read as: for each setting, (maximum − minimum) divided by the larger value is at most 10%, or an equivalent spread measure stated in the ADR. The ADR picks one definition and says which. The rc.1 `on` runs (302 and 249) fail it under any reasonable definition, and the `off` runs (356 and 357) pass it.
- Because 0.22.0 is unreleased, editing the existing #961 fragment is acceptable as an alternative to a new fragment.
- The ADR is amended in place and keeps its number, in line with the repo's ADR numbering rule. No new ADR is created.

## Out of Scope *(optional)*

- Any code change, including changing the option's default or behavior.
- Running a new live A/B measurement, or investigating why the option causes fewer edges and more signature mismatches.
- Trying to improve the stable edge tool's prompt or schema so it passes the gate.
- Adding automated tooling that computes the gate.

## Source References *(optional)*

- #961 (ADR-0961, the stable edge tool and its original gate)
- #955 (community report and the v0.22.0-rc.1 live A/B tables)
- `docs/adr/0961-prompt-caching-all-models-stable-edge-tool.md`
- `docs/configuration.md` (entry for `LCG_EXTRACTION_STABLE_EDGE_TOOL`)
- `changelog.d/961-prompt-caching-all-models.md`
