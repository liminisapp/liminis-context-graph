### Internal

- **The paused-time tests build and run in their own parallel CI job (#1058).** #1021 left the
  paused-time pass (tokio `test-util`) inside `build-release`, where it recompiled tokio's closure and
  lcg-core's lib on the critical path and reran every lib test. `build-release` now compiles only the
  release feature set, and a new `paused-time tests (ubuntu-latest)` job, which `test (ubuntu-latest)`
  needs, runs only the 25 `start_paused` unit tests (now in a `paused_time` module in each of four
  `mod tests`) and `extractor_retry`. `scripts/cargo-test-all.sh` gains `--only=suite|paused`; with no
  flag it runs everything, as the local pre-commit gate does. `scripts/assert-paused-time-coverage.sh`
  fails the job if a `start_paused` test exists that was not run. No change to the shipped binary or to
  any required check name.
