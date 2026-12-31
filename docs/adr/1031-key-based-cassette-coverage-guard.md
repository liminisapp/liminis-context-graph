# ADR-1031: Key-Based Cassette Coverage Guard and an Unjudged Reference

**Status**: Accepted
**Date**: 2026-12-07
**Issue**: #1031
**Extends**: [ADR-0052](0052-lcg-eval-dry-run-shares-the-real-run-resolution-path.md) (one resolution
path for `--dry-run` and a real run),
[ADR-0050](0050-blind-pairwise-judging.md) (pairwise judging, left unchanged)

## Context

`04-full-run.sh` checked only that its two input cassettes were non-empty. `03-capture-qwen.sh 25`
writes the same `qwen3.6-27b.jsonl` as a full capture, so a 25-chunk smoke capture was replayed over
the whole corpus after the live (paid) Haiku leg had been spent, and the misses surfaced as
cassette-miss errors that distorted the comparison. Separately, in reference judge mode the reference
backend was judged against itself (three judge calls per chunk, always 1.0), so recording a baseline
alone still paid for judging, and no script recorded the baseline at all.

## Decision

1. **Coverage is measured by cassette key, inside `lcg-eval`.** `plan::resolve` takes the selected
   chunks and the ontology, rebuilds each chunk's `ExtractOptions` through
   `runner::extract_options_for` (the same constructor `run_backend` uses), and counts the chunks whose
   `lcg_core::cassette::extract_request_key` is present in the cassette. That key function is the one
   `ReplayingExtractor` uses, so the guard cannot drift from replay. A same-size cassette recorded under
   a different ontology or chunking is therefore *uncovered*, which a line count cannot see.
2. **It is opt-in: `--min-coverage <PERCENT>`.** Without it a shortfall remains a NOTE (ADR-0052's and
   #279's behaviour is unchanged). With it, a cassette backend below the threshold is a guard
   violation: it aborts before any outbound call and `--dry-run` previews it. Live backends are exempt.
   Corrupt and duplicate-keyed refusals are raised in `load_records` first and are never masked.
3. **`04` passes `--min-coverage 90`.** 90% rather than 100% because real captures lose a handful of
   chunks (226 and 223 of 228) and `04` already tolerates that; it matches `cassette_complete` and
   `03`'s own check, and refuses a 25-chunk capture by a wide margin. `LCG_EVAL_ALLOW_PARTIAL=1` omits
   the flag, so the shortfall is printed rather than silenced.
4. **The reference is never judged against itself.** `scoring::score_candidates` scores the reference
   with no judge, so its `judged_*` fields are `null` (rendered `n/a`, labelled as the reference in the
   text report) and its strict F1 is still computed. The report schema is unchanged and the reference
   stays in `candidates[]`, because consumers look it up by name. A run of the reference alone makes
   zero judge calls. Pairwise calibration (`score_all_pairs`) is a separate path and is untouched.
   Existing judge-cache entries from reference self-comparisons stay readable and are simply unused.
5. **`03b-record-baseline.sh`** records `anthropic-$HAIKU.jsonl` from one live backend with no judge
   cache or report. With a `LIMIT` it writes `anthropic-$HAIKU.limitN.jsonl`, a name `04` never reads.

## Alternatives rejected

- **A shell-only count (`cassette_complete`).** Cheap, but blind to same-size cassettes with different
  keys, would not be previewed by `--dry-run`, and would add a third hardcoded corpus size (228).
- **100% coverage.** Refuses the real captures the documented workflow uses.
- **A flag to skip the reference's self-judge.** Every reference-mode path (`04`, `05`, `06`) wants it
  and nothing wants the old behaviour, so it is unconditional; fixing it in the scripts would have left
  `05` and `06` paying.
- **Unsetting the Anthropic endpoint variables in `03b`.** The live extractor resolves its endpoint from
  the same variables, so that would break gateway setups. With the self-judge gone a one-backend run
  makes no judge calls regardless.

## Consequences

- `baseline.judged_*` is `null` in reference-mode reports; anything that read the old 1.0 must change.
  No repository script does.
- `main.rs` loads the ontology before resolving the plan, so a bad `--ontology` now fails before
  `--dry-run` output as well.
- `05` and `06` get the coverage NOTE and the free self-judge saving without a change of their own.
