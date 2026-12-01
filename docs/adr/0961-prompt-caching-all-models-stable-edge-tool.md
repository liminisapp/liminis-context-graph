# ADR-0961: Prompt Caching for Every Anthropic Model; Edge Tool Enum Kept Pending Measurement

**Status**: Accepted
**Date**: 2026-11-30
**Issue**: #961 (implements community report #955; amends [ADR-0346](0346-anthropic-gateway-endpoint-and-auth.md))

## Context

On a Haiku 5.5 rebuild all 595 extraction calls reported `cache_read_tokens: 0` and
`cache_creation_tokens: 0`, although about 88% of each call's input is a prefix that repeats. Three
causes, all in `crates/core/src/extractor.rs`:

1. `caching_enabled()` was `is_sonnet() && prompt_caching`, so only Sonnet models ever sent `cache_control`.
2. `build_edge_tool_schema` puts the batch's entity names in an `enum` on `source_name` and
   `target_name`. The API renders `tools` before `system`, so a tool that differs per call
   invalidates the cached prefix behind it. Edge calls could never hit the cache, even on Sonnet.
3. The obsolete `anthropic-beta: prompt-caching-2024-07-31` header was still sent.

## Decision

### Part 1 (shipped): caching is model-independent, no beta header

- `cache_control: {"type": "ephemeral"}` goes on the system block of every Anthropic call
  (entities, edges, dedup judge, summary consolidation, and the two classify paths) whatever the
  model, through one helper, `AnthropicExtractor::system_block`.
- `LCG_ANTHROPIC_PROMPT_CACHING=off` still sends a plain-string `system` and no `cache_control`.
- The `anthropic-beta` header is never sent, in either mode.
- A prefix below the model's minimum cacheable length is accepted by the API and just not cached,
  so there is no length check. The classify, dedup-judge and consolidate system prompts are short
  and will mostly not cache on Haiku-class models; the entity and edge prompts are the long ones.
- `is_sonnet()` is removed; it had no other caller.
- `claude-haiku-5-5` gets a price entry (≤100K-token rates: $0.10 / $0.50 / $0.01 read / $0.125
  5-minute write per MTok, from Anthropic's pricing page). The flat table cannot express the
  over-100K tier (all rates 5x), so prompts over 100K are under-estimated. `cost_for_usage` already
  priced cache tokens.

This **amends ADR-0346**: its "one switch disables both halves" and its `is_sonnet()` statements no
longer hold. The switch now governs `cache_control` only, and the model name no longer gates
caching. The "request shape unchanged" pin for Haiku in `tests/it/anthropic_gateway.rs` is
intentionally changed: Haiku now sends array-form `system` with `cache_control`.

Note also that [ADR-0010](0010-tool-use-extraction.md) says tool definitions "are not cacheable
under `prompt-caching-2024-07-31`". That is stale: tools are part of the cached prefix, which is why
a per-call tool definition breaks caching. It is the reason the enum looked free when it was added
(commit `c4f9f361`).

### Part 2 (held back): stable edge tool definition

The plan is to make `build_edge_tool_schema` constant (plain-string `source_name`/`target_name`,
batch names only in the user message's `<ENTITIES>` list; endpoint salvage, ADR-0051, stays the
authority for out-of-batch names). It ships only if a live before/after on the eval fixtures shows
`edges_dropped_unresolvable` rising by ≤10% relative and the endpoint resolution rate
(`inserted / (inserted + dropped_unresolvable)`) dropping by ≤1 percentage point.

**Outcome: not measured, so not shipped.** The Implement stage had no Anthropic API access, so
neither the before nor the after live run could be made. Replay cassettes return recorded model
output (recorded under the enum-constrained tool) and cannot measure the change. Per the spec,
Part 2 is held back and the enum from `c4f9f361` stays. Consequently edge calls still do not hit
the prompt cache, and entity calls do.

To pick this up: run the live eval twice on the same model (Haiku 5.5) on a tree that includes #950,
before and after making the tool constant, with several repeats per arm, and apply the gate above.
Record the baselines separately from #950's. If it passes, the change is `build_edge_tool_schema()`
taking no argument and `do_extract_edges` no longer passing the sanitized names, plus a test that
two edge requests for different batches have byte-identical `tools` and `system`.

## Consequences

- Haiku and every other Anthropic model get cache reads on repeated entity-extraction prefixes.
- No storage or protocol change; ships as a patch.
- Cassettes are keyed at the `Extractor` trait boundary on rendered prompt text, so none are
  invalidated by Part 1; none were re-recorded.
- The edge tool must stay per-call-invariant for edge caching to work. That constraint is the
  reason to revisit Part 2.
