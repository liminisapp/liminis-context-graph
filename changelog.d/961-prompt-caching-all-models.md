### Changed

- **Prompt caching now applies to every Anthropic model, not just Sonnet (#961, [ADR-0961](docs/adr/0961-prompt-caching-all-models-stable-edge-tool.md)).** The stable system prompt of entity-extraction, edge-extraction, dedup-judge, summary and classify calls carries `cache_control` for any model, so Haiku runs now report cache reads on repeated entity-extraction prefixes. Edge-extraction calls are the exception while the edge tool carries its per-batch `enum` (the changing tool would invalidate the prefix every call, so a marker would only add the cache-write premium), so they carry no `cache_control` by default. `LCG_ANTHROPIC_PROMPT_CACHING=off` still sends no `cache_control`. The obsolete `anthropic-beta: prompt-caching-2024-07-31` header is no longer sent in either mode. No storage or protocol change.

### Added

- **Cost estimate for `claude-haiku-5-5` (#961).** `estimated_cost_usd` is now a number for Haiku 5.5 (rates for prompts up to 100K tokens; cache read and write tokens priced at their own rates).
- **Opt-in `LCG_EXTRACTION_STABLE_EDGE_TOOL=on` (default `off`) (#961).** Makes the Anthropic edge-extraction tool byte-identical across calls (plain-string `source_name`/`target_name`, entity names in the user message, endpoint salvage unchanged) and marks edge calls with `cache_control`, so consecutive edge calls can hit the prompt cache. Off by default until a live run passes the endpoint-quality gate in ADR-0961.
