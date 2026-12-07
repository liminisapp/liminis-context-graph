### Changed

- **`lcg-eval graph-qa` scores answers one to one on whole tokens (#915).** A returned answer is
  now credited against at most one gold answer and each gold answer at most once (maximum
  bipartite matching), and a prediction matches a gold answer only on equal or contiguous whole
  tokens, not a raw substring. A single generic answer such as `["Core"]` no longer scores F1 = 1.0
  against a five-project list (it scores 1/3). **graph-qa scores are not comparable across this
  boundary:** list and join scores recorded before this change (E13 v5 plans, E17) were produced
  by scorer v1 and may be inflated. Every report now names its scorer (`graph-qa-score-v2`) in the
  header and in `meta.scorer_version`. See ADR-0915.

### Added

- **`lcg-eval graph-qa --rescore <graph-qa.json>` (#915).** Re-scores a recorded report with the
  current scorer, offline, and prints old, new and delta per runner. No raw-socket client is
  affected: this is an `lcg-eval` change only.
