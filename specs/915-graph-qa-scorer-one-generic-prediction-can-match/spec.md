# Feature Specification: graph-qa scorer — one-to-one answer matching and a stricter per-pair rule

**Feature Branch**: `fabrik/issue-915`
**Created**: 2026-12-07
**Status**: Specified
**Input**: User description: "## Problem

The graph-qa scorer's `matches` (`crates/eval/src/graph_qa/scorer.rs`) accepts a prediction of 3 or more characters that is *contained in* a gold answer. Nothing limits one prediction to one gold answer, so a single generic prediction can count as a hit for every gold answer that contains it. That inflates list and join scores.

**Example:** question i013 has gold Cedar Core, Helix Core, Juniper Core, Nimbus Core and Sable Core. The single prediction `[\"Core\"]` matches all five. Recall is 5/5 and precision is 1/1, so F1 = 1.0 for an answer that names no project.

This was already in the code before #907. #907 relies on the same scorer for its optional answers, although it switched optional matching to normalised equality.

## Change
- **Match one-to-one:** each prediction counts against at most one gold answer (a greedy or maximum bipartite match on the existing per-pair match), and each gold answer is credited at most once.
- **Tighten the per-pair rule:** require a whole-token match or a normalised full match instead of a raw substring of 3+ characters. Keep the tolerance that legitimately helps (articles, punctuation, a trailing descriptor) and say in the ADR which forms count.
- **Re-score the recorded graph-qa runs** (E13 v5 plans, E17) with the new scorer and record the deltas in `docs/retrieval-experiments.md`. Bump the question-set or scorer version so old and new scores are never compared unmarked.

## Acceptance
- **Unit tests:**
  - `[\"Core\"]` against the i013 gold scores F1 ≈ 0.33 or lower, not 1.0.
  - Exact and near-exact answers still score as today.
- **Report:** the graph-qa report header names the scorer version."

## Background

`lcg-eval graph-qa` scores a reader's answers against each question's gold answers. For `set` questions (lists and joins) the score is an F1 over the answers; `single` and `ordered` questions use the same per-pair match. The per-pair match normalises both sides and accepts a pair when the gold contains the prediction (for predictions of 3+ characters) or the prediction contains the gold.

Two properties make that too generous:

1. **No one-to-one constraint.** A prediction can be credited against every gold answer it matches, and a gold answer is credited if any prediction matches it. One generic prediction therefore earns full recall and full precision. Question i013 (gold: Cedar Core, Helix Core, Juniper Core, Nimbus Core, Sable Core) scores F1 = 1.0 for the single answer `["Core"]`, which names no project.
2. **Raw substring containment.** A prediction of 3+ characters matches anything it is a substring of, including fragments that are not whole words.

The behaviour predates #907. #907 relies on the same scorer for optional answers (which it matches by normalised equality), so changes here must not disturb that.

The effect is that every recorded graph-qa score (E13 v5 plans, E17) may be inflated on list and join questions, and the figures in `docs/retrieval-experiments.md` are not comparable to scores from a corrected scorer. This change fixes the scorer, re-scores the recorded runs, and marks old versus new scores so they are never compared unmarked.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - A generic answer can no longer sweep a whole gold list (Priority: P1)

An evaluator running `lcg-eval graph-qa` gets set-question scores in which each returned answer is credited against at most one gold answer, and each gold answer is credited at most once.

**Why this priority**: This is the defect that inflates scores. Everything else in the issue supports or documents it.

**Independent Test**: Score `["Core"]` against the i013 gold set and confirm F1 ≈ 0.33 (recall 1/5, precision 1/1), not 1.0. Score the full i013 gold set as predictions and confirm F1 = 1.0.

**Acceptance Scenarios**:

1. **Given** gold Cedar Core, Helix Core, Juniper Core, Nimbus Core, Sable Core, **When** the predictions are `["Core"]`, **Then** the `set` score is ≈ 0.33 or lower.
2. **Given** the same gold, **When** the predictions are the five exact names, **Then** the score is 1.0.
3. **Given** the same gold, **When** the predictions are `["Core", "Core", "Core", "Core", "Core"]`, **Then** the score is well below 1.0: duplicate predictions cannot each claim a different gold answer through the same generic string unless each one individually satisfies the per-pair rule for that gold answer, and the generic string still names no project.
4. **Given** gold of two answers and predictions that include one correct answer and one wrong answer, **When** scored, **Then** precision, recall and F1 are those of one true positive out of two predictions and two gold answers.

---

### User Story 2 - The per-pair rule requires a whole-token or full normalised match (Priority: P1)

A raw character substring no longer counts as a match. A prediction matches a gold answer only when it equals it after normalisation, or when it lines up with whole tokens of it (or it with whole tokens of the prediction), so that legitimate tolerance for articles, punctuation, casing and a trailing descriptor still works.

**Why this priority**: Without it, one-to-one matching still leaves fragments such as "ore" or "ede" credited as hits. The two changes are only meaningful together.

**Independent Test**: Unit-test the per-pair match over a table of (gold, prediction, expected) cases covering exact, case/punctuation, article, trailing descriptor, whole-token, and mid-word fragment pairs.

**Acceptance Scenarios**:

1. **Given** gold "Noor Okafor", **When** the prediction is "noor okafor." or "Noor  Okafor", **Then** it matches (case, punctuation and spacing are tolerated).
2. **Given** gold "the Routing service", **When** the prediction is "Routing service", or the reverse, **Then** it matches (a leading article is tolerated).
3. **Given** gold "Noor Okafor", **When** the prediction is "Noor Okafor, VP of Engineering", **Then** it matches (a trailing descriptor is tolerated).
4. **Given** gold "Cedar Core", **When** the prediction is "ore" or "edar", **Then** it does not match (a mid-word fragment is not a whole token).
5. **Given** a short gold answer such as "99.9%", **When** the prediction contains it as a whole token (for example "99.9% uptime"), **Then** it matches.

---

### User Story 3 - Old and new scores are never compared unmarked (Priority: P1)

Anyone reading a graph-qa report, or the experiments doc, can tell which scorer produced a number. The report header names the scorer version, and the recorded runs are re-scored and the deltas written down.

**Why this priority**: The corrected scorer lowers some recorded scores. Without a version marker and recorded deltas, the new numbers would silently look like regressions.

**Independent Test**: Run `graph-qa` (including against the mock/cassette path) and confirm the report header and JSON carry a scorer version; confirm `docs/retrieval-experiments.md` marks which scorer each table uses and lists before/after deltas for E13 v5 plans and E17.

**Acceptance Scenarios**:

1. **Given** any graph-qa run, **When** the report is produced, **Then** its header names the scorer version.
2. **Given** a report produced under the previous scorer, **When** compared with one from the new scorer, **Then** the two carry different scorer versions.
3. **Given** the recorded E13 v5 and E17 answers, **When** re-scored with the new scorer, **Then** `docs/retrieval-experiments.md` records old score, new score and delta (overall and for the set-scored questions) and states which scorer each figure belongs to.

---

### User Story 4 - Exact and near-exact answers, and the other scoring modes, behave as before (Priority: P2)

Correct answers still score as correct. `single` and `ordered` scoring and the #907 optional-answer behaviour are unchanged apart from using the tightened per-pair rule.

**Why this priority**: Guards against over-tightening; the fix must remove only the inflation.

**Independent Test**: The existing scorer unit tests pass (or, where a case encoded the old substring behaviour, are updated with a stated reason); optional-answer tests still pass unchanged.

**Acceptance Scenarios**:

1. **Given** a `single` question whose gold is "Cedar Core", **When** the first answer is "Cedar Core", **Then** the score is 1; **When** it is "Core", **Then** the result follows the per-pair rule documented in the ADR.
2. **Given** an `ordered` question, **When** the answers match gold in order under the per-pair rule, **Then** the score is 1; otherwise 0.
3. **Given** a `set` question with an optional answer, **When** the optional answer is returned (matching no gold answer by the new rule), **Then** it is still excused from precision and recall is still over gold alone.

---

### Edge Cases

- Empty prediction list, or empty gold set: scores as today (0.0 for empty gold).
- Empty or whitespace/punctuation-only prediction (empty after normalisation): never matches.
- Duplicate predictions: each can be credited against at most one gold answer; duplicates beyond the gold count count against precision.
- Duplicate gold answers: each is a separate item that can be credited once.
- A prediction that matches several gold answers equally well (as "Core" does) and gold answers that match several predictions: assignment must be deterministic, and the score must not depend on the order of the predictions.
- A prediction that matches a gold answer and an optional answer: gold wins, as today.
- Numeric and symbol tokens (`99.9%`, `$1,200`): tokenisation must keep the normalisation behaviour that treats `%`, `$` and `.` as part of a token.
- A prediction that contains several gold answers ("Cedar Core and Helix Core"): is credited against at most one of them.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: `set` scoring MUST match predictions to gold answers one-to-one: each prediction is credited against at most one gold answer and each gold answer is credited at most once. True positives are the size of that matching.
- **FR-002**: Precision MUST be computed as matched predictions over the predictions that count (after the #907 optional-answer exclusion), and recall as matched gold answers over gold answers, so that an unmatched or surplus prediction lowers precision.
- **FR-003**: The matching MUST be deterministic and its size MUST NOT depend on the order of the predictions or of the gold answers. The size of a maximum matching on the per-pair relation satisfies this; a greedy rule is acceptable only if it is shown to give the same count.
- **FR-004**: The per-pair match MUST NOT accept a raw character-substring of the normalised gold. It MUST accept: (a) equality after normalisation; (b) the prediction's tokens appearing as a contiguous run of whole tokens in the gold's tokens, or the gold's tokens appearing as a contiguous run of whole tokens in the prediction's; with a leading article (a, an, the) on either side ignored.
- **FR-005**: The per-pair match MUST keep tolerance for case, punctuation, spacing, leading articles and a trailing descriptor on the prediction, as listed in FR-004.
- **FR-006**: An empty prediction (including one that is empty after normalisation) MUST NOT match any gold answer.
- **FR-007**: The existing tokenisation/normalisation (`norm`) behaviour MUST be preserved, including treatment of `%`, `$` and `.`, so that numeric and unit answers keep matching as before.
- **FR-008**: `single` and `ordered` scoring MUST use the revised per-pair match; their pass/fail structure is otherwise unchanged.
- **FR-009**: The #907 optional-answer behaviour MUST be unchanged: optional answers are matched by normalised equality, gold takes precedence, recall is over gold alone, and `single`/`ordered` ignore them.
- **FR-010**: The scorer MUST carry an explicit version identifier that changes with this change, and the graph-qa report (header and machine-readable output) MUST name it. A report from the previous scorer and one from the new scorer MUST be distinguishable by that identifier alone.
- **FR-011**: Unit tests MUST cover: `["Core"]` against the i013 gold scoring ≈ 0.33 or lower; the exact i013 gold scoring 1.0; fragment and duplicate predictions; each tolerance form in FR-005; the per-pair table from User Story 2; and unchanged behaviour for exact and near-exact answers.
- **FR-012**: The recorded graph-qa runs (E13 v5 plans and E17) MUST be re-scored with the new scorer, and `docs/retrieval-experiments.md` MUST record old score, new score and delta for each, state which scorer version every table or figure uses, and mark pre-change figures as scored by the old scorer.
- **FR-013**: A new ADR, named per the repository's rule `docs/adr/0915-<slug>.md` and added to `docs/adr/index.md`, MUST state which answer forms count as a match under the new per-pair rule, which no longer do, and why one-to-one matching was chosen (including greedy versus maximum matching).
- **FR-014**: A changelog fragment `changelog.d/915-<slug>.md` MUST describe the scoring change and flag that graph-qa scores are not comparable across the scorer version boundary.

### Key Entities

- **Gold answer set**: the question's expected answers; each is creditable at most once.
- **Prediction list**: the reader's answers; each can be credited against at most one gold answer.
- **Per-pair match**: the relation deciding whether one prediction may be credited against one gold answer.
- **Scorer version**: the identifier recorded in reports that marks which matching rules produced a score.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: `["Core"]` against the i013 gold set scores ≤ 0.34 (F1 = 1/3), down from 1.0.
- **SC-002**: The exact i013 gold set, and exact or near-exact answers on every other question in the unit-test table, score identically to the old scorer.
- **SC-003**: No raw mid-word fragment of a gold answer scores as a match in any test.
- **SC-004**: Every graph-qa report produced after this change names the scorer version in its header, and that version differs from the one on reports produced before it.
- **SC-005**: `docs/retrieval-experiments.md` contains old/new/delta figures for E13 v5 plans and E17, and no figure in it is left without a statement of the scorer that produced it.
- **SC-006**: Reordering the predictions or gold answers in any test never changes the score.

## Assumptions

- The i013 target of "≈ 0.33 or lower" follows from whole-token matching: "Core" still matches one project name as a whole token, but only once (recall 1/5, precision 1/1, F1 = 1/3). The per-pair rule is therefore not tightened to the point of rejecting a whole-token generic word; one-to-one matching is what neutralises it.
- Re-scoring uses the recorded answers and cassettes already in the repository; no new model calls or fresh ingest runs are needed. If a recorded run's raw answers are unavailable, its figures are marked "not re-scored" with the reason rather than estimated.
- "Trailing descriptor" means extra tokens following the gold name on the prediction side ("Noor Okafor, VP of Engineering"), covered by whole-token containment. A leading descriptor on the prediction is treated the same way, since whole-token containment is symmetric in position.
- Maximum matching is preferred over greedy because the per-pair relation is small and order-independence (FR-003) is required; the choice is recorded in the ADR and can be revisited in Plan.
- Bumping the scorer version (rather than the question-set version) is sufficient to satisfy "never compared unmarked", since the question set itself is unchanged.
- `norm` is unchanged; tokenisation for whole-token comparison splits the normalised string on spaces.

## Out of Scope

- Changing the question set, gold answers, or optional answers.
- Changing the planner, reader, or retrieval behaviour being evaluated.
- Fuzzy, edit-distance, or embedding-based matching, and synonym or alias handling.
- Changing `single`/`ordered` scoring structure or the #907 optional-answer semantics.
- Running new graph-qa evaluations against fresh ingests.

## Source References

- `crates/eval/src/graph_qa/scorer.rs` (current `matches` and `score`)
- `docs/retrieval-experiments.md` (E13, E17 results)
- #907 (optional answers in the scorer)
- `docs/adr/` and `changelog.d/README.md` (naming rules for the ADR and changelog fragment)
