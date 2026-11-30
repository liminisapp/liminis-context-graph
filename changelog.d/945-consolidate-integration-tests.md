### Internal

- **Integration tests of `lcg-core` and `lcg-service` are consolidated into one test binary per crate (#945).** `crates/<crate>/tests/it/` replaces ~137 per-file test binaries, cutting the CI `cargo test --release --no-run` link step and the `release-build` artifact size. Env-mutating, once-per-process and tooling-named tests stay standalone. Run one former file with `cargo test --release -p lcg-core --test it -- <module>::`. No change to the wire protocol, `contract/` or any test's assertions.
