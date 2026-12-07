### Internal

- **Docs CI catches off-site links and runs the Rust tests when a doc they parse changes (#1026, #1027).**
  CI and site tooling only; no change to the IPC contract or to any client.
  - The docs link check now fails a same-host link that leaves the docs base (for example a
    relative `../native/...` link from a published page), on both the root and versioned builds. It
    used to pass them although they 404 on the site. A regression test for the checker runs in the
    existing `Build site and check internal links` job.
  - A PR touching only `docs/ipc-mcp-reference.md`, `docs/integrator-guide.md`,
    `docs/test-providers.md`, or another file that Rust reads at compile time (prompts, the pricing
    table, `LBUG_EXTENSION_VERSION`, eval fixtures) now runs the Rust job instead of taking the
    docs-only fast path. A new guard in the `changes` job fails when an `include_str!`/`include_bytes!`
    target is not classified that way. No required status-check names change.
