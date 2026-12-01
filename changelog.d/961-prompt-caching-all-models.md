### Changed

- **Prompt caching now applies to every Anthropic model, not just Sonnet (#961, [ADR-0961](docs/adr/0961-prompt-caching-all-models-stable-edge-tool.md)).** The stable system prompt of entity-extraction, edge-extraction, dedup-judge, summary and classify calls carries `cache_control` for any model, so Haiku runs now report cache reads on repeated entity-extraction prefixes. `LCG_ANTHROPIC_PROMPT_CACHING=off` still sends no `cache_control`. The obsolete `anthropic-beta: prompt-caching-2024-07-31` header is no longer sent in either mode. No storage or protocol change.

### Added

- **Cost estimate for `claude-haiku-5-5` (#961).** `estimated_cost_usd` is now a number for Haiku 5.5 (rates for prompts up to 100K tokens; cache read and write tokens priced at their own rates).
