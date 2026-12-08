### Documentation

- **Docs cleanup after #1024 (#1025, absorbing #1028 and #1029).** Text-only; no behaviour change.
  - `lcg-eval --help` now points at `docs/testing-and-evaluation.md` (and its published page)
    instead of a README section that no longer exists. The same stale pointer is fixed in the
    `lcg-eval` module docs and the eval scripts README, which also no longer claims `04` re-verifies
    the model server (`03`, and `06` with a live qwen leg, do).
  - The `lcg-eval` pairwise-judging skip message now names every accepted Anthropic provider
    setting (`ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_BASE_URL`) rather than only
    `ANTHROPIC_API_KEY`.
  - The MCP server's `instructions` text now points at the "MCP-over-stdio transport" section of
    the IPC & MCP Reference rather than the README's MCP section.
  - The retrieval-v2 fixture README records `review.json` as reviewed (2026-11-18); the
    `06-ontology-matrix.sh` header quotes the recorded Haiku self-agreement figures (0.956 judged
    entity F1, 0.380 strict edge F1); comment and example fixes in `cassette.rs`, `batch.rs` and
    `scripts/stage-contract-assets.sh`.
  - Test Providers now has a sidebar entry after Testing & Evaluation; its claims were checked
    against the code and needed no correction.
  - `docs/examples/ontology.example.yaml` now agrees with `docs/ontology.md` on strict mode (nothing
    is dropped for its type alone) and on relation signatures (enforced at ingest in both modes),
    and shows `aliases`, `inverse_aliases`, `symmetric`, list-valued signatures and
    `short_name_resolution`, naming the fields it omits.
