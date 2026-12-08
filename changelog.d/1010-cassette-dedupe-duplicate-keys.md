### Fixed

- **Cassette recordings no longer write the same key twice, and exact-duplicate lines load (#1010).**
  `LCG_RECORD_LLM` and `lcg-eval --record-cassette` now write one record per request key for every
  call type (`consolidate_summary` could previously repeat), so a live recording replays instead
  of failing with `CassetteDuplicateKey`.
  - Cassettes already recorded with a repeated key and an identical response now load, with a
    warning naming the file, key and lines. A repeated key with a *different* response still fails.
  - The `lcg-eval` post-recording record-count check accounts for the skipped repeats.
  - The `claude-haiku-4-5` model alias is now priced like `claude-haiku-4-5-20251001`, so
    `estimated_cost_usd` is no longer 0 for it.
