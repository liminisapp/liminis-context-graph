# Feature Specification: Size short-answer LLM calls for thinking on Claude 5-family models

**Feature Branch**: `fabrik/issue-991`
**Created**: 2026-12-01
**Status**: Specified
**Input**: User description: the original issue body, reproduced verbatim below.

> ## Problem
>
> The Liminis Notes app hits the output-token cap on summary consolidation calls in production.
>
> Four short-answer calls start with a small fixed `max_tokens`, sized for models that answer without thinking:
>
> | Call | First-attempt cap | Where |
> |---|---|---|
> | Summary consolidation | 512, fixed | `do_consolidate_summary`, `crates/core/src/extractor.rs` (~L765, the Anthropic implementation) |
> | LLM dedup judge | 512 (`JUDGE_MAX_TOKENS`) | `crates/core/src/dedup_judge.rs:45` |
> | Entity classification | `classify_max_tokens(n, 512)` | `do_classify_entities`, `crates/core/src/token_budget.rs` |
> | Relation classification | `classify_max_tokens(n, 1024)` | `do_classify_relations` |
>
> Every current Claude 5-family model thinks by default when the request doesn't set `thinking`: Haiku 5.5, Sonnet 5 / 5.5, Opus 5 / 5.5 and Fable. Thinking counts toward `max_tokens`. A 512 cap is therefore often spent on thinking before any text is written, and the reply stops with `stop_reason: "max_tokens"` and no `text` block.
>
> #975 handled this after the fact:
> - consolidation and the judge retry once with 4× the cap (`bump_max_tokens_after_thinking`);
> - classification keeps its one-shot doubling retry.
>
> Each retry resends the whole prompt, paying for the input again and adding a round trip. When the retry is also spent on thinking, consolidation falls back to the bounded merge. #975 deliberately left first-attempt requests byte-identical, which is why the 512 is still there.
>
> The Anthropic guidance for these models is to size the cap for thinking plus the answer, and to use `output_config.effort` to control how much the model thinks. For a short, simple task it recommends a lower effort rather than `thinking: {type: "disabled"}`. Disabling also returns a 400 on Opus 5.5, where thinking is always on.
>
> ## Change
>
> ### 1. Recognise models that think by default
>
> Add one function, for example `thinks_by_default(model: &str) -> bool` in `crates/core/src/token_budget.rs` or a new small module. It returns true for Claude 5-family model ids and false for everything else, including `claude-haiku-4-5`, Sonnet 4.x, Opus 4.x, unknown models and non-Anthropic providers.
>
> - Match the id as sent, case-insensitively.
> - Include provider-prefixed ids: Bedrock `us.anthropic.claude-haiku-5-5…`, `anthropic.claude-…`, and Vertex `claude-haiku-5-5@…`.
> - Pin the behaviour with a unit test table: at least `claude-haiku-5-5`, `claude-sonnet-5-5`, `claude-opus-5-5`, `claude-opus-5`, `claude-fable-5-2`, a Bedrock id and a Vertex id → true; `claude-haiku-4-5`, `claude-sonnet-4-6`, `claude-opus-4-8`, `some-other-model` → false.
>
> ### 2. Short-answer calls on those models: low effort and a cap sized for thinking
>
> For the four calls above, when `thinks_by_default(model)` is true, the first attempt:
> - sets `output_config: {"effort": "low"}`;
> - uses a first-attempt cap of at least **2048**. For classification, use `max(2048, classify_max_tokens(n, baseline))`, still clamped to `resolve_max_tokens_ceiling()`.
> - leaves `thinking` unset. Don't send `thinking: {type: "disabled"}`.
>
> Keep the existing retries from #975 and #936 as a backstop, unchanged.
>
> **For every other model, the request bytes are unchanged.** Recorded cassettes must replay without re-recording; that is a hard requirement.
>
> ### 3. Configuration
>
> `LCG_SHORT_CALL_EFFORT` sets the effort for these four calls on thinking-by-default models.
> - Values: `low` (default), `medium`, `high`, or `default`. `default` sends no `output_config` but keeps the larger cap.
> - An invalid value logs a warning once and uses `low`.
> - Document it next to `LCG_EXTRACTION_MAX_TOKENS_CEILING`.
>
> ### 4. Providers
>
> The same request bodies go to the Anthropic API, Bedrock and Vertex (`shape_body`, `endpoint`). Confirm from the provider docs, or from the existing endpoint tests, that `output_config.effort` is accepted on each provider lcg supports for these models.
>
> If a provider doesn't accept it, don't send it there: keep only the larger cap for that provider, and say so in the PR.
>
> ### 5. Reporting
>
> - Count first-attempt cap hits per call (the `max_tokens` stop with no text block that triggers the #975 retry) in the existing telemetry or log lines.
> - The `token_usage` events for these calls must carry their own role, not `extraction`. Today consolidation usage is indistinguishable from extraction in the stderr log: fix that for consolidation and the judge, as #936 did for `classify`.
>
> ## Acceptance criteria
>
> 1. **Unit tests** for `thinks_by_default` (table above) and for the request body of each of the four calls, using canned replies:
>    - on `claude-haiku-5-5` and a Bedrock Haiku 5.5 id, the first request carries `output_config.effort = "low"` and the larger cap;
>    - on `claude-haiku-4-5` and `claude-sonnet-4-6`, the first request is byte-identical to `main`;
>    - `LCG_SHORT_CALL_EFFORT=default` sends no `output_config`, and `medium` sends `medium`.
> 2. **The #975 retry still works**: a canned thinking-only `max_tokens` reply to the new first request still triggers one retry at 4× the new cap, and then the bounded fallback.
> 3. **No cassette is re-recorded.** The existing replay tests pass unchanged.
> 4. **Telemetry**: the consolidation and judge `token_usage` events have their own roles, and first-attempt cap hits are counted per call.
> 5. **Live check: done at Validate by the overseer.** Workers have no model access, so don't attempt this yourself; say in the PR that it's pending. The overseer runs `lcg-eval retrieval` on `retrieval-v2` with Haiku 5.5 and the LLM dedup judge on, before and after the change, and posts:
>    - first-attempt cap hits and retries per call;
>    - bounded-fallback count;
>    - the cost of these calls.
>    The change passes if first-attempt cap hits on consolidation fall to near zero, bounded fallbacks don't increase, and graph-integrity value-fact and link numbers don't regress.
> 6. **Docs and changelog.**
>    - `LCG_SHORT_CALL_EFFORT` is documented wherever `LCG_EXTRACTION_MAX_TOKENS_CEILING` is (README and the configuration reference).
>    - The changelog fragment goes under Fixed: "Consolidation, the dedup judge and classification no longer run out of output tokens on Claude 5-family models".
>    - Patch release, no storage migration, no feature string.
>
> ## Out of scope
>
> - Entity and edge extraction calls. Their caps are computed from chunk size (floor 4,096) and aren't affected.
> - Query expansion (`query_expand.rs`, 256 tokens). Note in the PR whether it shows the same problem on Haiku 5.5, but don't change it here.
> - Changing the effort or caps for non-thinking models.
>
> ## References
>
> - #975 / #974: the thinking-first text-block fix and its retry. #936: classification caps.
> - `crates/core/src/extractor.rs`: `do_consolidate_summary`, `do_classify_entities`, `do_classify_relations`, the dedup judge call, `anthropic_answer_text`, `bump_max_tokens_after_thinking`, `shape_body`.
> - `crates/core/src/token_budget.rs`: `classify_max_tokens`, `thinking_retry_max_tokens`, `resolve_max_tokens_ceiling`.

## Background

The Liminis Notes app hits the output-token cap on summary consolidation calls in production. Four short-answer LLM calls (summary consolidation, the LLM dedup judge, entity classification and relation classification) start with a small first-attempt output-token cap (512 or 1024 baseline). That sizing assumes the model answers without thinking.

Every current Claude 5-family model (Haiku 5.5, Sonnet 5 / 5.5, Opus 5 / 5.5, Fable) thinks by default when the request doesn't configure thinking, and thinking tokens count against the output cap. A small cap is often used up on thinking before any answer text is written. The reply then stops on the output-token limit with no text, and the call produces nothing useful.

Issue #975 added a recovery path. Consolidation and the judge retry once at 4× the cap, and classification keeps its one-shot doubling retry (#936). Each retry resends the whole prompt, so it pays for the input twice and adds a round trip. If the retry is also consumed by thinking, consolidation drops to its bounded-merge fallback, which gives a lower-quality summary. #975 deliberately left first-attempt requests unchanged, so the root cause remains.

Anthropic's guidance for these models is to size the cap for thinking plus the answer, and to lower the *effort* for short, simple tasks rather than turn thinking off. Turning thinking off is also rejected on at least one model (Opus 5.5, where thinking is always on). This change applies that guidance to the four short-answer calls, only on models that think by default. Requests to all other models stay byte-for-byte unchanged so recorded cassettes keep replaying.

Today the consolidation and judge calls also report token usage under the same role as extraction, so their cost and cap-hit behaviour cannot be told apart in logs. #936 already fixed this for classification.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Consolidation and other short calls succeed on the first attempt on Claude 5-family models (Priority: P1)

An operator running the service with a Claude 5-family model (for example Haiku 5.5) as the extraction model has summary consolidation, the dedup judge, and entity and relation classification complete on their first request. They no longer spend a retry, a second input-token charge and an extra round trip, and they no longer fall back to the bounded merge, because the cap is large enough for thinking plus the answer and the model is asked to think less.

**Why this priority**: This is the production defect. Without it, consolidation quality and cost degrade for every user on a Claude 5-family model.

**Independent Test**: Issue each of the four calls against a canned client configured with a Claude 5-family model id and inspect the first request body. It carries low effort and a cap of at least 2048, with no `thinking` field. A canned reply with an answer text block is accepted with no retry.

**Acceptance Scenarios**:

1. **Given** the configured model is `claude-haiku-5-5`, **When** summary consolidation runs, **Then** the first request sets `output_config.effort` to `low`, uses a cap of at least 2048, and does not set `thinking`.
2. **Given** a Bedrock-style Haiku 5.5 model id, **When** the dedup judge runs, **Then** the first request carries the same low effort and the larger cap.
3. **Given** a Claude 5-family model and a batch of N entities (or relations) to classify, **When** classification runs, **Then** the first-attempt cap is `max(2048, classify_max_tokens(N, baseline))`, clamped to the configured ceiling.
4. **Given** the larger cap and low effort, **When** the model replies with an answer text block, **Then** no retry is issued and the answer is used.

---

### User Story 2 - Requests to every other model are unchanged (Priority: P1)

A maintainer or operator using a model that doesn't think by default (Haiku 4.5, Sonnet 4.x, Opus 4.x, unknown models, non-Anthropic providers) sees no change in behaviour or in the bytes sent. Recorded cassettes keep replaying without re-recording.

**Why this priority**: A hard requirement. A changed request for non-thinking models would break replay tests and silently alter production behaviour on models that were never affected.

**Independent Test**: For each of the four calls, build the first request for `claude-haiku-4-5` and `claude-sonnet-4-6` and compare it byte for byte with the request produced before this change. Run the existing cassette replay tests unchanged.

**Acceptance Scenarios**:

1. **Given** `claude-haiku-4-5`, **When** any of the four calls issues its first request, **Then** the body is byte-identical to the pre-change body (same cap, no `output_config`).
2. **Given** an unknown or non-Anthropic model id, **When** any of the four calls runs, **Then** the request is unchanged.
3. **Given** the existing recorded cassettes, **When** the replay tests run, **Then** they pass without any cassette being re-recorded.

---

### User Story 3 - Operator can tune or disable the effort setting (Priority: P2)

An operator who finds low effort too aggressive for their workload sets `LCG_SHORT_CALL_EFFORT` to `medium` or `high`. Or they set it to `default` to send no effort setting but still get the larger cap. A mistyped value doesn't break the service.

**Why this priority**: Gives a safe escape hatch if low effort hurts answer quality, but the default already delivers the fix.

**Independent Test**: Run the four calls on a Claude 5-family model under each setting value and inspect the request body. Then set an invalid value and check that a single warning is logged and `low` is used.

**Acceptance Scenarios**:

1. **Given** `LCG_SHORT_CALL_EFFORT=medium` (or `high`) and a Claude 5-family model, **When** a short call runs, **Then** the request carries that effort value and the larger cap.
2. **Given** `LCG_SHORT_CALL_EFFORT=default`, **When** a short call runs on a Claude 5-family model, **Then** the request has no `output_config` and still uses the larger cap.
3. **Given** an unset variable, **When** a short call runs, **Then** effort is `low`.
4. **Given** an invalid value such as `turbo`, **When** several short calls run, **Then** one warning is logged (not one per call) and effort is `low`.
5. **Given** a non-thinking model and any value of the variable, **When** a short call runs, **Then** the request is unchanged.

---

### User Story 4 - The existing retry backstop still works (Priority: P2)

If, despite the larger cap and low effort, a reply is still consumed by thinking, the service recovers exactly as it does today: one retry at 4× the (new) first-attempt cap, and then the bounded fallback for consolidation.

**Why this priority**: The first-attempt fix reduces cap hits but can't eliminate them. The backstop from #975 and #936 must keep protecting users.

**Independent Test**: Feed a canned reply that stops on the output limit with only thinking content to the new first request. Verify that exactly one retry is sent at 4× the new cap, and that a second such reply triggers the bounded fallback for consolidation.

**Acceptance Scenarios**:

1. **Given** a thinking-only limit-stop reply to the first request, **When** consolidation or the judge handles it, **Then** exactly one retry is issued at 4× the new first-attempt cap.
2. **Given** the retry is also a thinking-only limit-stop reply, **When** consolidation handles it, **Then** it falls back to the bounded merge.
3. **Given** classification, **When** its first reply stops on the limit, **Then** its existing one-shot doubling retry behaves as before, based on the new first-attempt cap.

---

### User Story 5 - Operators can see per-call cap hits and per-call token usage (Priority: P2)

An operator or the overseer reading the logs and telemetry can tell how many first-attempt cap hits each of the four calls had. They can also see consolidation and judge token usage under their own roles instead of lumped in with extraction. This is what lets the live Validate check measure whether the change worked.

**Why this priority**: Required to verify the fix and to monitor for regressions, but doesn't change request behaviour.

**Independent Test**: Run each call against canned replies that do and don't hit the cap on the first attempt. Check that the cap-hit count for that call increments only on a hit, and that the `token_usage` events carry the call's own role.

**Acceptance Scenarios**:

1. **Given** a first reply that stops on the limit with no text block, **When** the call handles it, **Then** the first-attempt cap-hit count for that call increases by one in the existing telemetry or log output.
2. **Given** a first reply that contains answer text, **When** the call handles it, **Then** the cap-hit count does not change.
3. **Given** consolidation and judge calls, **When** their token usage is logged, **Then** each `token_usage` event carries a role specific to that call, distinct from `extraction` and from each other.

---

### Edge Cases

- **Model id forms**: ids are matched as sent and case-insensitively, including Bedrock-prefixed (`us.anthropic.claude-haiku-5-5…`, `anthropic.claude-…`) and Vertex-suffixed (`claude-haiku-5-5@…`) forms. Ids that merely contain "5" (for example a 4.5 model) or belong to a non-Anthropic provider must not match.
- **Ceiling clamp**: if the configured token ceiling is lower than 2048, the first-attempt cap is clamped to the ceiling rather than exceeding it. The existing ceiling rules apply to the new cap and to the 4× retry.
- **Classification already above 2048**: for large batches the existing computed cap exceeds 2048 and is kept (`max`), so the cap never shrinks.
- **Provider rejection**: if a supported provider does not accept the effort setting for these models, effort is not sent there and only the larger cap applies. This is stated in the PR.
- **Thinking explicitly disabled**: `thinking` is never set to "disabled" by this change, since that is rejected on models where thinking is always on.
- **Invalid effort value**: warns once per process, not once per call, and falls back to `low`.
- **Effort value casing/whitespace**: handled consistently with how other `LCG_*` settings are parsed.
- **Thinking-only reply after the change**: still handled by the existing retry and fallback paths.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: The system MUST provide a single predicate that reports whether a model id denotes a Claude 5-family model that thinks by default. It returns true for Claude 5-family ids and false for all others (Claude 4.x, unknown, non-Anthropic).
- **FR-002**: The predicate MUST match the model id as sent, case-insensitively, and MUST recognise provider-prefixed Bedrock ids (`us.anthropic.claude-…-5-…`, `anthropic.claude-…`) and Vertex ids (`claude-…-5-…@…`).
- **FR-003**: The predicate's behaviour MUST be pinned by a unit-test table covering at least: `claude-haiku-5-5`, `claude-sonnet-5-5`, `claude-opus-5-5`, `claude-opus-5`, `claude-fable-5-2`, a Bedrock id and a Vertex id (true); `claude-haiku-4-5`, `claude-sonnet-4-6`, `claude-opus-4-8` and `some-other-model` (false).
- **FR-004**: For summary consolidation, the dedup judge, entity classification and relation classification, when the model thinks by default, the first request MUST set `output_config.effort` to the configured short-call effort (default `low`).
- **FR-005**: For those four calls and models, the first-attempt output cap MUST be at least 2048. For the two classification calls it MUST be `max(2048, classify_max_tokens(n, baseline))`. In all cases it MUST be clamped to the configured maximum-token ceiling.
- **FR-006**: The first request for those calls MUST NOT set `thinking` (in particular, never `thinking: {type: "disabled"}`).
- **FR-007**: For any model that does not think by default, the first request for all four calls MUST be byte-identical to the request produced before this change, and no existing recorded cassette may need re-recording.
- **FR-008**: The existing #975 and #936 retry behaviour MUST remain: a thinking-only limit-stop reply to the new first request triggers one retry at 4× the new first-attempt cap (consolidation and judge, then the bounded fallback for consolidation), and classification keeps its one-shot doubling retry.
- **FR-009**: The system MUST read `LCG_SHORT_CALL_EFFORT` to set the effort for these calls on thinking-by-default models. Accepted values are `low` (default when unset), `medium`, `high` and `default`.
- **FR-010**: When `LCG_SHORT_CALL_EFFORT=default`, the request MUST carry no `output_config` but MUST still use the larger first-attempt cap.
- **FR-011**: When `LCG_SHORT_CALL_EFFORT` has an invalid value, the system MUST log a warning once (not per call) and behave as if it were `low`.
- **FR-012**: For each provider lcg supports (Anthropic API, Bedrock, Vertex), the implementer MUST confirm from provider documentation or existing endpoint tests that `output_config.effort` is accepted for these models. Where a provider does not accept it, the system MUST NOT send it there and MUST apply only the larger cap. The outcome per provider MUST be stated in the PR.
- **FR-013**: The system MUST count first-attempt cap hits (a limit stop with no text block that triggers the retry) separately for each of the four calls, in the existing telemetry or log lines.
- **FR-014**: `token_usage` events from summary consolidation and from the dedup judge MUST each carry a role of their own, distinct from `extraction` and from each other, as classification already does.
- **FR-015**: Unit tests MUST cover the request body of each of the four calls using canned replies:
  - on `claude-haiku-5-5` and a Bedrock Haiku 5.5 id: low effort and the larger cap;
  - on `claude-haiku-4-5` and `claude-sonnet-4-6`: byte-identical to the pre-change request;
  - with `LCG_SHORT_CALL_EFFORT=default`: no `output_config`;
  - with `LCG_SHORT_CALL_EFFORT=medium`: `medium`.
- **FR-016**: A test MUST verify that a thinking-only limit-stop reply to the new first request still triggers one retry at 4× the new cap and then the bounded fallback (consolidation).
- **FR-017**: `LCG_SHORT_CALL_EFFORT` MUST be documented in every place `LCG_EXTRACTION_MAX_TOKENS_CEILING` is documented as a user-facing setting (the README and the configuration reference).
- **FR-018**: A changelog fragment MUST be added, categorised as Fixed, with the text "Consolidation, the dedup judge and classification no longer run out of output tokens on Claude 5-family models". This is a patch-level change with no storage migration and no feature string.
- **FR-019**: The PR description MUST state that the live check (see SC-005) is pending at Validate, and MUST note whether query expansion shows the same problem on Haiku 5.5, without changing it.

### Key Entities *(if applicable)*

- **Short-answer call**: One of summary consolidation, the LLM dedup judge, entity classification, relation classification. Each is a small-output LLM request with a first-attempt cap, an optional retry, and a role label on its usage events.
- **Thinks-by-default model**: A Claude 5-family model id (as sent, in any supported provider form) for which the provider enables thinking unless the request says otherwise.
- **Short-call effort setting**: The `LCG_SHORT_CALL_EFFORT` value (`low` | `medium` | `high` | `default`) deciding which effort, if any, the four calls send on thinking-by-default models.
- **First-attempt cap hit**: A first reply that stopped on the output limit with no answer text block, which triggers the retry. It is counted per call.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: On a Claude 5-family model, the first request of each of the four calls carries low effort (by default) and a cap of at least 2048, verified by unit tests for each call.
- **SC-002**: On non-thinking models (`claude-haiku-4-5`, `claude-sonnet-4-6`) the first request of each of the four calls is byte-identical to the pre-change request, and the full existing cassette replay suite passes with zero cassettes re-recorded.
- **SC-003**: The #975 retry sequence (one retry at 4× the new cap, then the bounded fallback) is demonstrated by tests to still operate on the new first request.
- **SC-004**: In the logs and telemetry, consolidation and judge token usage appears under their own roles, and first-attempt cap hits are reported per call. Both can be read off a single run's output.
- **SC-005**: At Validate, the overseer runs `lcg-eval retrieval` on `retrieval-v2` with Haiku 5.5 and the LLM dedup judge on, before and after the change. The change passes if:
  - first-attempt cap hits on consolidation fall to near zero;
  - bounded-fallback count does not increase;
  - graph-integrity value-fact and link numbers do not regress.
  The overseer also posts first-attempt cap hits and retries per call, the bounded-fallback count, and the cost of these calls. This check is pending until Validate; workers have no model access and don't attempt it.
- **SC-006**: `LCG_SHORT_CALL_EFFORT` is documented alongside `LCG_EXTRACTION_MAX_TOKENS_CEILING` everywhere that setting is documented, and the changelog fragment is present.

## Assumptions

- "Claude 5-family" means model ids whose Claude major version is 5 (for example Haiku 5.5, Sonnet 5 / 5.5, Opus 5 / 5.5, Fable). Claude 4.x and earlier do not think by default, and the predicate is limited to Claude ids.
- Future Claude models (major version 6 and later) are not covered by this change. Extending the predicate for them is a follow-up.
- The 2048 minimum is the agreed value for the first-attempt cap on thinking-by-default models. It applies uniformly to all four calls, with classification keeping its larger computed cap where that is bigger.
- Effort `low` is an appropriate default for these short, simple tasks, and the live Validate check is the gate for confirming it doesn't hurt quality.
- Provider support for the effort setting on Bedrock and Vertex is verified during implementation (FR-012) rather than assumed. The fallback of "larger cap only" makes the change safe if a provider rejects it.
- Cap-hit counting and the new roles reuse the existing telemetry and log lines rather than introducing a new reporting channel.
- The environment variable is read in the same way as the other `LCG_*` token-budget settings, so the same parsing conventions for case and whitespace apply.

## Out of Scope *(optional)*

- Entity and edge extraction calls, whose caps are computed from chunk size (floor 4,096) and aren't affected.
- Query expansion (256-token cap). The PR notes whether it shows the same problem on Haiku 5.5, but it isn't changed here.
- Changing the effort or caps for non-thinking models.
- The live model-based evaluation, which is run by the overseer at Validate.
- Sending `thinking: {type: "disabled"}` in any form.

## Source References *(optional)*

- Issues #975 / #974 (thinking-first text-block fix and its retry) and #936 (classification caps and roles).
- ADR-0307 (token budget policy and edge-exhaustion semantics) and the existing documentation of `LCG_EXTRACTION_MAX_TOKENS_CEILING` in `docs/configuration.md` and `docs/ipc-mcp-reference.md`.
- Anthropic guidance for Claude 5-family models: size `max_tokens` for thinking plus answer, and use `output_config.effort` for short tasks rather than disabling thinking.
