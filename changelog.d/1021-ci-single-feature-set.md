### Internal

- **CI runs the binary it ships, and the post-test checks run in parallel (#1021).**
  `cargo test --release` used to recompile the release graph with a different feature set (a dev-dependency
  enabled `tokio/test-util`, `serde_json/float_roundtrip`, and features on `hashbrown`, `num-traits`,
  `regex-automata`) and overwrite `target/release/liminis-context-graph`, so the suite and the e2e jobs
  did not exercise the shipped binary. The two feature sets now agree, and a CI guard
  (`scripts/assert-test-build-reused.sh`) fails the build, naming the crate, if the test compile
  rebuilds anything the release build built. R-003, the bench compile-check and clippy moved to a new
  `post-test-checks` job that runs alongside `test`. The paused-time tests moved behind the lcg-core
  feature `paused-time-tests`; run the suite with `scripts/cargo-test-all.sh`.
  - **Shipped binary:** gains `serde_json/float_roundtrip` (JSON floats parse round-trip-exact, slightly
    slower; the IPC wire format is unchanged) and crate-internal features on `hashbrown`, `num-traits`
    and `regex-automata`. It gains no `tokio/test-util`. Raw-socket clients (the Electron app via
    `graphiti_service.py`): no change.
