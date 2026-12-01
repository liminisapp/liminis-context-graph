# ADR-0961: Prompt Caching for Every Anthropic Model; Stable Edge Tool Behind an Opt-in Switch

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
  (entities, dedup judge, summary consolidation, and the two classify paths) whatever the
  model, through one helper, `AnthropicExtractor::system_block`. Edge extraction is the exception
  unless the stable edge tool is on (Part 2): the marker caches `tools` + `system`, and the default
  edge tool's per-batch `enum` changes that prefix on every call, so a marker would pay the
  cache-write premium (1.25x on roughly 12K input tokens per call) every time and never get a read.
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

### Part 2 (opt-in, default off): stable edge tool definition

`LCG_EXTRACTION_STABLE_EDGE_TOOL` (`on` | `off`, default `off`) selects the edge tool:

- **`off` (default):** today's tool with the per-batch `enum` on `source_name`/`target_name`
  (commit `c4f9f361`), and **no** `cache_control` on edge calls. The request is the same as on
  `main` apart from the removed beta header.
- **`on`:** `source_name`/`target_name` are plain strings, so `tools` is byte-identical across
  calls. The batch's entity names are given in the user message's `<ENTITIES>` list (already
  there), endpoint salvage (ADR-0051) and Phase C stay the authority for names outside the
  batch, and edge calls get `cache_control`, so consecutive edge calls can hit the cache. The
  system prompt text is unchanged.

The enum is removed only on the opt-in path, which records its removal as the trade: a hard schema
constraint on endpoints for cacheability. Tests: with `on`, two edge requests for different batches
have byte-identical `tools` and `system`; with `off`, the enum tool is sent and edge calls carry
no marker.

**The default flips to `on` only after a live run passes the gate**: on the eval fixtures, same
model (Haiku 5.5), a tree that includes #950, several repeats per arm, comparing `off` against
`on`, `edges_dropped_unresolvable` rises by no more than 10% relative and the endpoint resolution
rate (`inserted / (inserted + dropped_unresolvable)`) drops by no more than 1 percentage point.
Record the baselines separately from #950's. If the gate fails, `off` stays the default and the
measurement is recorded here.

**Measurement status: not measured.** No live Anthropic access was available during
implementation, and replay cassettes return recorded output (made under the enum tool), so they
cannot measure this. The plan is to compare both modes on a real workspace in the 0.22.0 release
candidate.

## Consequences

- Haiku and every other Anthropic model get cache reads on repeated entity-extraction prefixes.
- Edge calls get cache reads only with `LCG_EXTRACTION_STABLE_EDGE_TOOL=on`; by default they pay
  no cache-write premium either.
- No storage or protocol change; ships as a patch.
- Cassettes are keyed at the `Extractor` trait boundary on rendered prompt text, so none are
  invalidated by Part 1; none were re-recorded.
- The edge tool must stay per-call-invariant for edge caching to work; the `cache_control` on edge
  calls and the stable tool must move together.
