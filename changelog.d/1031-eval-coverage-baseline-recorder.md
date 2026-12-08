### Added

- **`lcg-eval --min-coverage <PERCENT>` and a baseline recorder (#1031).** `--min-coverage` refuses
  to run, before any outbound call, when a `cassette:` backend holds the `extract` keys of fewer than
  PERCENT of the requested chunks (by key, so a cassette recorded under a different ontology counts as
  uncovered); `--dry-run` previews the refusal. `04-full-run.sh` now passes `--min-coverage 90`, so a
  25-chunk qwen capture is no longer replayed over the full corpus; set `LCG_EVAL_ALLOW_PARTIAL=1` to
  run anyway (the shortfall is printed). New `crates/eval/scripts/03b-record-baseline.sh [LIMIT]`
  records the hosted baseline cassette `04` replays, with no judge calls.

### Changed

- **The reference backend is no longer judged against itself (#1031).** In reference judge mode
  `lcg-eval` skips the reference's self-comparison (three judge calls per chunk, always 1.0), so the
  reference's `judged_*` fields in the JSON report are `null` (`n/a` in the text report) and a run with
  only the reference makes no judge calls. Strict F1 is unchanged. Readers of `baseline.judged_*` in a
  report must expect `null`. Existing judge caches stay valid.
- **`eval.yml` no longer sets `LBUG_BUILD_FROM_SOURCE` (#1031),** matching `ci.yml`, `release.yml` and
  `bench.yml`.
