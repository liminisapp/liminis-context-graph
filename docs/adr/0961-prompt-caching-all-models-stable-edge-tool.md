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

#### Flip gate

**The default stays `off`.** It flips to `on` only after a live run passes every condition below.
The first run against the gate (v0.22.0-rc.1, below) passed the original endpoint-resolution
conditions as written and still made extraction worse, so those conditions alone no longer decide.
(Amended by #977.)

The gate is measured on the eval fixtures or one real corpus, with the same model (Haiku 5.5), a
tree that includes #950, **at least two runs per setting on the same corpus**, each setting
starting from a cleared graph. Record the baselines separately from #950's. Averages are taken over
the runs of a setting.

Comparing the `on` average with the `off` average:

- `edges_dropped_unresolvable` rises by no more than 10% relative (existing);
- the endpoint resolution rate (`inserted / (inserted + dropped_unresolvable)`) drops by no more
  than 1 percentage point (existing);
- inserted edges drop by no more than 5% relative (new);
- `edges_signature_mismatch` rises by no more than 10% relative (new).

Applied within each setting (not across settings):

- the inserted-edge counts across that setting's runs are within 10% of each other, with spread
  defined as `(max − min) / max` (new). It guards against a setting whose result is too noisy to
  trust a two-run average.

If any condition fails, `off` stays the default and the measurement is recorded here.

**Why the original gate was not enough.** It sees only endpoints that fail to resolve. It cannot
see edges the model never emits (fewer inserted edges), or edges that resolve to the wrong type
(`edges_signature_mismatch`). The rc.1 run below shows both effects with the endpoint gate green.

**Measurement 1: v0.22.0-rc.1 live A/B (source: community report #955; setup also at #949).** 30
chunks from four real notes through `knowledge_process_chunk`, Haiku 5.5, strict ontology, #950
included. Each setting ran twice, each on its own engine from a cleared graph.

| | `off` run 1 | `off` run 2 | `on` run 1 | `on` run 2 |
|---|---|---|---|---|
| edges inserted | 356 | 357 | 302 | 249 |
| `edges_dropped_unresolvable` | 1 | 1 | 2 | 0 |
| resolution rate | 99.72% | 99.72% | 99.34% | 100% |
| `edges_signature_mismatch` | 7 | 8 | 17 | 21 |
| `edges_suspected_misattachment` | 16 | 23 | 15 | 16 |

The benefit side: cost was $0.098 with `on` against $0.181 with `off` (−46%), and cache-read tokens
were 896K against 171K.

Against the extended gate:

| Condition | rc.1 value | Result |
|---|---|---|
| `edges_dropped_unresolvable` (average) | 1.0 with `on`, 1.0 with `off` | pass (original gate) |
| Resolution rate | 0.05 points apart | pass (original gate) |
| Inserted edges (average) | 275.5 `on` (about 276) against 356.5 `off` (about 357), down 22.7% | **fail** (limit 5%) |
| `edges_signature_mismatch` (average) | 19 `on` against 7.5 `off`, up 153% (about 2.5×) | **fail** (limit 10%) |
| Spread of inserted edges, `on` | (302 − 249) / 302 = 17.5% | **fail** (limit 10%) |
| Spread of inserted edges, `off` | (357 − 356) / 357 = 0.3% | pass |

**Measurement status: one measurement, failing the extended gate.** Replay cassettes return
recorded output (made under the enum tool), so they cannot measure this; only a live run can. The
rc.1 run is the first measurement and fails the extended gate, so the default stays `off`. The
option and its documentation are kept. Later measurements are appended here.

## Consequences

- Haiku and every other Anthropic model get cache reads on repeated entity-extraction prefixes.
- Edge calls get cache reads only with `LCG_EXTRACTION_STABLE_EDGE_TOOL=on`; by default they pay
  no cache-write premium either.
- No storage or protocol change; ships as a patch.
- Cassettes are keyed at the `Extractor` trait boundary on rendered prompt text, so none are
  invalidated by Part 1; none were re-recorded.
- The edge tool must stay per-call-invariant for edge caching to work; the `cache_control` on edge
  calls and the stable tool must move together.
