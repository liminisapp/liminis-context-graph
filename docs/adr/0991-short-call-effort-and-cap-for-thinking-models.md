# ADR-0991: Short-answer calls — low effort and a thinking-sized cap on Claude 5-family models

**Status**: Accepted
**Date**: 2026-12-01
**Issue**: #991 (builds on #975 / #974 and #936)

## Context

Summary consolidation, the LLM dedup judge and entity/relation classification are short-answer
Anthropic calls whose first-attempt `max_tokens` was 512 (1024 for relations, scaled for large
classification batches). Every Claude 5-family model thinks by default when the request does not set
`thinking`, and thinking counts toward `max_tokens`, so the cap was often spent before any text was
written. #975 added a retry at 4x (consolidation, judge) and #936 a doubling retry (classification);
each resends the whole prompt, and when the retry is also spent consolidation falls back to the
bounded merge.

## Decision

1. **`thinks_by_default(model)`** (`token_budget.rs`) is true for Claude 5-family ids only. It finds the
   `claude-` piece (so Bedrock `us.anthropic.…` and gateway paths work), drops Vertex `@…` / Bedrock `:n`
   suffixes, requires an alphabetic family segment, and requires the next segment to be exactly `5`.
   A substring match on `-5` is wrong: it would match `claude-haiku-4-5`, `claude-3-5-sonnet-…` and
   dates. Claude major 6 and later are **not** covered; extending the predicate is a follow-up when
   they ship. The id matched is the configured model name. On Bedrock/Vertex the real model sits in
   the endpoint URL, so an operator whose configured name is not a Claude id gets the old behaviour.
2. **On those models the first request** sets `output_config: {"effort": <LCG_SHORT_CALL_EFFORT>}`
   (default `low`) and a cap of `min(max(2048, call_cap), ceiling)`; `thinking` is never sent.
   Lowering effort is Anthropic's guidance for short tasks; `thinking: {type: "disabled"}` is rejected
   (HTTP 400) on Opus 5.5, where thinking is always on, so it is not used. `default` sends no
   `output_config` and keeps only the larger cap.
3. **Other models are untouched**: the body is byte-identical to before (tested), so cassettes (keyed on
   the logical request, not the HTTP body) replay unchanged.
4. **Providers.** Anthropic's effort documentation lists the Claude API, Amazon Bedrock and Google
   Cloud (Vertex) as supported platforms for the Claude 5-family models, with no beta header. Effort
   is therefore sent on every endpoint shape, stock or gateway. If a gateway ever rejects it,
   `LCG_SHORT_CALL_EFFORT=default` keeps the larger cap and drops `output_config`.
5. **Retries stay as a backstop** and read the current `body["max_tokens"]`, so they run at 4x/2x the
   *new* first-attempt cap.
6. **Reporting.** Consolidation usage gets its own `consolidate` role (the judge already has `dedup`,
   classification `classify`). A `short_call_cap_hit` telemetry event counts first-attempt cap hits per
   call, on every model, so a before/after comparison is possible.

## Consequences

- Worst-case output spend per call rises (512 → 2048 first attempt; 8192 on the consolidation/judge retry),
  though low effort keeps real usage small. The Validate-stage live run reports cost and cap hits.
- `LCG_SHORT_CALL_EFFORT` is read per call; an invalid value warns once per process.
- Entity/edge extraction and query expansion are out of scope.
