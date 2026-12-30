# ADR-0915: graph-qa Scores Match Answers to Gold One to One, on Whole Tokens (Scorer v2)

**Status**: Accepted
**Date**: 2026-12-07
**Issue**: #915

## Context

ADR-0821 ported the E13 probe's scorer into `lcg-eval graph-qa`. Its per-pair match accepted a
prediction when the normalised gold contained it (for predictions of 3+ characters) or it contained
the gold, and `set` scoring computed recall and precision independently: a gold answer was found if
*any* prediction matched it, and a prediction was right if it matched *any* gold answer. Nothing
tied one prediction to one gold answer. Question i013 (gold: Cedar Core, Helix Core, Juniper Core,
Nimbus Core, Sable Core) scored F1 = 1.0 for the single answer `["Core"]`, which names no project.
The raw-substring half of the rule also credited fragments that are not words (`"edar"`, `"99.0"`
against `99.0%`).

Every recorded graph-qa score (E13 v5 plans, E17) was produced this way, so list and join figures
may be inflated. ADR-0907 relies on the same scorer for optional answers (matched by normalised
equality) and must not be disturbed.

## Decision

1. **`set` scoring matches one to one.** Each prediction is credited against at most one gold answer
   and each gold answer at most once. True positives are the size of a *maximum bipartite matching*
   on the per-pair relation (Kuhn's augmenting paths). Precision is true positives over the kept
   predictions (after the ADR-0907 optional exclusion); recall is true positives over the gold count.
2. **Maximum, not greedy.** A greedy pass can strand a gold answer depending on order: with gold
   `[Cedar Core, Helix Core]` and predictions `[Core, Cedar Core]`, giving "Core" the first gold
   leaves "Cedar Core" unmatched (1 credit instead of 2). The size of a maximum matching does not
   depend on the order of predictions or gold, so scores are deterministic (FR-003). Gold sets are
   a handful of answers, so cost is irrelevant. Greedy is rejected.
3. **Repeated predictions re-claim only exact equals.** A prediction whose tokens (normalised, leading
   article dropped) already appeared earlier in the list can be credited only against a gold answer it equals outright
   (token-for-token, article aside), not one it merely appears inside. Without this,
   `["Core"; 5]` would take all five names, since each copy individually satisfies the per-pair
   rule. Copies are identical as tokens ("Core", "the Core", "Core."), so which copy is "first" never changes the score.
   Surplus copies count against precision.
4. **The per-pair rule is whole-token.** Both sides go through the unchanged `norm`, are split on
   spaces, and one leading article (a, an, the) is dropped from each side when other tokens remain.
   A pair matches when the token sequences are equal or one is a contiguous run of whole tokens of
   the other. An empty side (also after normalisation) never matches; the old rule let an empty
   gold match everything.
5. **Scorer version.** `scorer::SCORER_VERSION = "graph-qa-score-v2"`, written to the report's
   `meta.scorer_version` and its markdown header. The pre-change scorer is "v1" (no marker was
   recorded). The question set is unchanged, so its version is not bumped.
6. **Offline re-scoring.** `lcg-eval graph-qa --rescore <graph-qa.json>` re-scores a recorded
   report from its stored answers, gold, scoring mode and optional answers and prints
   old/new/delta per runner, so figures can be re-derived without a workspace or a model call.

## Which answer forms count

Still match (unchanged): equality after normalisation (case, punctuation, spacing); a leading
article on either side ("the Routing service" / "Routing service"); a trailing or leading
descriptor on the prediction ("Noor Okafor, VP of Engineering"); a numeric or unit token kept whole
by `norm` ("99.9% uptime" for `99.9%`); a whole-token part of the gold ("Core" for "Cedar Core").

No longer match: a mid-word fragment ("ore", "edar", "Cedar Co"); a numeric fragment ("99.0" for
`99.0%`, which the old 3+-character rule accepted); a spaced unit ("99.9 %" for `99.9%`, because
`norm` keeps `%` inside a token and a space splits it); an empty gold.

## Consequences

- `["Core"]` against the i013 gold scores 1/3 (recall 1/5, precision 1/1), down from 1.0. The
  generic word still matches one gold as a whole token; it is one-to-one matching, not the
  predicate, that stops it sweeping the list.
- **`single` keeps a known leniency.** `single` scores the first answer with the per-pair rule, so
  "Core" against "Cedar Core" still scores 1, as before. The issue limits one-to-one to `set`; a
  stricter `single` is a separate decision. `ordered` also uses the per-pair rule unchanged in
  structure.
- A gold answer that is itself a leading article plus one token ("A Core") reduces to that token
  ("Core") and so matches more than intended. No question in the 144-question set has such a gold.
- ADR-0907 is untouched: optional answers match by equality, gold wins, recall is over gold alone.
  A prediction that matches a gold answer but loses the assignment is a surplus duplicate and counts
  against precision rather than being excused as an optional equal.
- graph-qa scores from different scorer versions must not be compared. Recorded figures in
  `docs/retrieval-experiments.md` are marked as scorer v1; the `--rescore` mode produces the v2
  figures from a kept `graph-qa.json`. Re-scoring the recorded `lcg-eval graph-qa` runs (E17, g110,
  graph-gold v6, PR #913 validate) changed no score (0 questions changed in each), because the
  readers returned full names; E13 predates `graph-qa` and stays scorer v1.
