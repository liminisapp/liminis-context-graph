# Feature Specification: Read the answer by block type in the four non-tool Anthropic calls (Haiku 5.5 compatibility)

**Feature Branch**: `fabrik/issue-975`
**Created**: 2026-12-01
**Status**: Specified
**Input**: User description: "Implements community report #974.

## Problem

`claude-haiku-5-5` runs adaptive thinking when a request doesn't set `thinking`. A reply can then begin with one or more `thinking` blocks (with empty text by default), and thinking counts toward `max_tokens`.

Four non-tool calls in `crates/core/src/extractor.rs` read the answer as `resp[\"content\"][0][\"text\"]` and fail with \"… response missing content text\" when the first block isn't text:
- `do_consolidate_summary` (around L789);
- `do_classify_entities` (around L895);
- `do_judge_duplicates` (around L955);
- the relation classifier (around L1062, \"classify_relations response missing content text\").

With `max_tokens: 512` (consolidation) or the classify caps, thinking can also use up the budget, giving `stop_reason: \"max_tokens\"` and no text block at all.

Entity extraction isn't affected, because it forces a tool call (`tool_choice: {type: \"tool\"}`), and on Haiku 5.5 a forced tool call skips thinking.

Reported: every consolidation fails on Haiku 5.5 (36 of 36 on rc.1, 27 on 0.21.1), and none fail on Haiku 4.5. The Liminis app now defaults to Haiku 5.5, so summaries fall back to the bounded merge, and the LLM dedup judge is presumably broken too.

## Change

1. **Select by type.** Add one helper that returns the first `type == \"text\"` block of a Messages reply, ignoring `thinking` / `redacted_thinking` blocks. Use it in all four call sites, and check for any other `content` reads that index by position (`grep -n 'first()' crates/core/src/extractor.rs`).
2. **Explain a missing text block.** When there is no text block, the error, and the log line where the caller falls back, includes `stop_reason` and the list of content block types (e.g. `stop_reason=max_tokens blocks=[thinking]`). Never log block contents.
3. **Retry once when the cap ran out before any text.** When `stop_reason == \"max_tokens\"` and there's no text block, retry the call once with a larger `max_tokens`. Reuse the existing `next_retry_max_tokens` / `resolve_max_tokens_ceiling` helpers if they fit; otherwise use 4× the original, capped at the ceiling.
4. **Keep the request shape unchanged.** Don't add `thinking` or `output_config.effort` to these requests, and keep the initial `max_tokens`:
   - Haiku 4.5, the default model, rejects `effort`;
   - Opus 5.5 and Sonnet 5.5 reject `thinking: {type: \"disabled\"}`;
   - the recorded replay (cassette) keys depend on the request bytes.

   Only the retry in (3) sends a different body.

## Acceptance criteria

1. Unit tests with canned HTTP responses, for each of the four call sites:
   - `[thinking, text]` → the text is used;
   - `[text]` → unchanged;
   - `[thinking]` with `stop_reason: \"max_tokens\"` → exactly one retry with a larger `max_tokens`, and its text is used;
   - `[thinking]` both times → an error naming `stop_reason` and the block types, and the caller's existing fallback runs (the bounded merge for consolidation).
2. Requests are byte-identical to today on the first attempt. Existing cassette and replay tests pass without re-recording.
3. A changelog fragment (Fixed), naming Haiku 5.5 and the four calls. No storage migration and no feature string.

The live check on Haiku 5.5 (no \"missing content text\" lines over the reporter's four notes) happens on the release candidate, not in this PR.

## Out of scope

- Changing the default model.
- Tuning effort for these calls.
- The OpenAI-compatible path (`resp[\"choices\"]`)."

## Background

Community report #974: with `claude-haiku-5-5`, a request that doesn't set `thinking` runs adaptive thinking. The reply can start with one or more `thinking` blocks (empty text by default), and thinking tokens count against `max_tokens`. Four non-tool Anthropic calls read the answer from the first content block by position. When that block is a `thinking` block, they fail with a "missing content text" error. When the token cap is spent on thinking, the reply has no text block at all (`stop_reason: "max_tokens"`).

The four affected calls are:
- consolidation summary;
- entity classification;
- duplicate judging (the LLM dedup judge);
- relation classification.

Entity extraction is not affected. It forces a tool call, and on Haiku 5.5 a forced tool call skips thinking.

Observed impact: every consolidation fails on Haiku 5.5 (36 of 36 on rc.1, 27 on 0.21.1) and none fail on Haiku 4.5. The Liminis app now defaults to Haiku 5.5. Summaries therefore fall back to the bounded merge, and the LLM dedup judge, classifier and relation classifier are presumably broken too.

Constraints that shape the fix: Haiku 4.5, the default model, rejects `effort`. Opus 5.5 and Sonnet 5.5 reject `thinking: {type: "disabled"}`. Recorded replay (cassette) keys depend on the request bytes. The fix therefore has to be on the response-reading side. It cannot change how these requests are built.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Answers are read correctly when the reply starts with thinking (Priority: P1)

An operator running Haiku 5.5 triggers consolidation, entity classification, duplicate judging and relation classification. Each call finds the text answer even when `thinking` blocks come before it, so the LLM result is used instead of the fallback.

**Why this priority**: This is the reported regression. Without it, every Haiku 5.5 consolidation falls back and the other three calls are presumed broken.

**Independent Test**: For each of the four calls, feed a canned reply whose content is `[thinking, text]` and confirm the text is used. Feed `[text]` and confirm behaviour is unchanged.

**Acceptance Scenarios**:

1. **Given** a reply with content `[thinking, text]`, **When** any of the four calls parses it, **Then** the text block's content is used as the answer.
2. **Given** a reply with content `[text]`, **When** any of the four calls parses it, **Then** behaviour is identical to today.
3. **Given** a reply with `redacted_thinking` before the text block, **When** parsed, **Then** the text block is still selected.

---

### User Story 2 - Recover when thinking consumed the whole token cap (Priority: P1)

When the reply has no text block and `stop_reason` is `max_tokens`, the call retries once with a larger cap, so a thinking-heavy reply still yields an answer.

**Why this priority**: Without it, the small caps on these calls (for example consolidation's 512) can still produce zero text on Haiku 5.5 even after the by-type fix.

**Independent Test**: With a canned first reply of `[thinking]` plus `stop_reason: "max_tokens"` and a second reply containing text, confirm exactly one retry is sent with a larger `max_tokens` and its text is used.

**Acceptance Scenarios**:

1. **Given** a first reply of `[thinking]` with `stop_reason: "max_tokens"`, **When** the call handles it, **Then** it sends exactly one retry with a larger `max_tokens`, and uses the retry's text.
2. **Given** the retry also returns no text block, **When** the call handles it, **Then** it does not retry again and returns an error.
3. **Given** a missing text block with a `stop_reason` other than `max_tokens`, **When** the call handles it, **Then** no retry happens and the error is returned.

---

### User Story 3 - A missing answer is diagnosable and falls back safely (Priority: P2)

When no text can be obtained, the error and the caller's fallback log line say why: the `stop_reason` and the block types. The caller's existing fallback still runs (the bounded merge for consolidation).

**Why this priority**: The current "missing content text" message hid the cause and made #974 hard to diagnose. Fallback behaviour is already in place and must keep working.

**Independent Test**: With canned replies of `[thinking]` on both attempts, confirm the error contains `stop_reason=… blocks=[thinking]`, that no block contents appear in it, and that each caller's fallback ran.

**Acceptance Scenarios**:

1. **Given** no text block after the allowed attempts, **When** the call fails, **Then** the error includes text of the form `stop_reason=max_tokens blocks=[thinking]`.
2. **Given** the same failure, **When** the caller logs its fallback, **Then** the log line includes the same `stop_reason` and block-type list.
3. **Given** the same failure during consolidation, **When** the caller falls back, **Then** the bounded merge produces the summary.

---

### User Story 4 - Default-model behaviour and recorded replays are untouched (Priority: P1)

Operators on Haiku 4.5 (the default) and anyone relying on recorded replays see no change. First-attempt requests are byte-identical to today.

**Why this priority**: Haiku 4.5 rejects `effort`, Opus 5.5 and Sonnet 5.5 reject `thinking: {type: "disabled"}`, and replay keys depend on the request bytes. Any change to the first request would break users or force a re-record.

**Independent Test**: Existing cassette and replay tests pass without re-recording. A request-body comparison for the first attempt of each call shows no difference from before.

**Acceptance Scenarios**:

1. **Given** any of the four calls, **When** the first request is built, **Then** its body is byte-identical to the current body (no `thinking`, no `output_config.effort`, same initial `max_tokens`).
2. **Given** existing cassette and replay tests, **When** they run, **Then** they pass without re-recording.

---

### Edge Cases

- The reply has several `thinking` blocks before the text block: the first text block is chosen.
- The reply has several text blocks: the first one is chosen, as today.
- The reply has no `content`, or it is empty: reported as a missing text block, with `stop_reason` and an empty block list.
- A reply carries a `stop_reason` of `max_tokens` and a text block (truncated answer): treated as today, with no new retry. The retry applies only when no text block exists.
- A larger `max_tokens` for the retry would exceed the model's configured ceiling: it is capped at the ceiling. If the original cap is already at the ceiling, the call should not send an identical or lower-cap retry.
- A text block whose text is empty or whitespace: handled by each call's existing logic, not changed here.
- Block contents must never appear in errors or logs, because they may hold user content or model reasoning.
- Any other place that reads the reply's `content` by position is found and covered, or explicitly justified (entity extraction's forced-tool path is known to be safe).

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: The consolidation summary, entity classification, duplicate judging and relation classification calls MUST select the answer as the first content block with `type == "text"`. They MUST ignore `thinking` and `redacted_thinking` blocks and MUST NOT rely on block position.
- **FR-002**: The by-type selection MUST be implemented once, in a single shared helper that all four calls use. Any other positional `content` read in the Anthropic response handling MUST be reviewed and either converted or documented as safe.
- **FR-003**: When no text block is found, the returned error MUST include the reply's `stop_reason` and the ordered list of content block types, for example `stop_reason=max_tokens blocks=[thinking]`. It MUST NOT include block contents.
- **FR-004**: When a caller falls back after such an error, its log line MUST include the same `stop_reason` and block-type information, and MUST NOT include block contents.
- **FR-005**: When a reply has no text block and `stop_reason == "max_tokens"`, the call MUST retry exactly once with a larger `max_tokens`. It MUST use the existing max-tokens retry helpers if they fit. Otherwise the retry value is 4× the original, capped at the configured ceiling.
- **FR-006**: If the retry also yields no text block, the call MUST NOT retry again. It MUST return the error described in FR-003 and the caller's existing fallback MUST run (for consolidation, the bounded merge).
- **FR-007**: No retry MUST occur when the missing text is not accompanied by `stop_reason == "max_tokens"`, or when a text block was found.
- **FR-008**: The first-attempt request body for each of the four calls MUST be byte-identical to the current body. It MUST NOT add `thinking` or `output_config.effort`, and MUST keep the existing initial `max_tokens`. Only the retry in FR-005 sends a different body.
- **FR-009**: Unit tests with canned HTTP responses MUST cover each of the four call sites for four cases: `[thinking, text]` uses the text; `[text]` is unchanged; `[thinking]` with `max_tokens` retries once and uses the retry's text; `[thinking]` on both attempts gives an error naming `stop_reason` and block types, and the caller's fallback runs.
- **FR-010**: Existing cassette and replay tests MUST pass without re-recording.
- **FR-011**: A changelog fragment under the repo's fragment convention MUST be added with a Fixed entry that names Haiku 5.5 and the four affected calls. The change MUST NOT add a storage migration or a feature string.

### Key Entities *(if applicable)*

- **Messages reply**: The provider response, with a list of typed content blocks (`text`, `thinking`, `redacted_thinking`, `tool_use`, …) and a `stop_reason`.
- **Text-block selection result**: The first `text` block's text. When there is none, a failure carrying `stop_reason` and the list of block types.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: For all four calls, a canned `[thinking, text]` reply yields the text answer, with 0 "missing content text" failures.
- **SC-002**: For all four calls, a canned `[thinking]` + `max_tokens` reply followed by a text reply yields the text after exactly one retry. The retry's `max_tokens` is strictly greater than the original and no greater than the ceiling.
- **SC-003**: For all four calls, a canned `[thinking]` reply on both attempts yields an error containing both `stop_reason` and the block-type list, and the caller's fallback runs. The error and log contain no block contents.
- **SC-004**: The first-attempt request bytes for every affected call are identical to the pre-change bytes, and the existing cassette and replay suite passes with no re-recording.
- **SC-005**: On the release candidate, a live run on Haiku 5.5 over the reporter's four notes produces no "missing content text" log lines (checked on the release candidate, not in this PR).

## Assumptions

- The existing max-tokens retry helpers are reused if they fit these calls. If they don't, the fallback rule is 4× the original capped at the ceiling.
- A single retry is enough. If the larger cap is also exhausted by thinking, falling back is acceptable.
- The bounded merge, and the other callers' existing fallbacks, stay the correct degraded behaviour and are not changed.
- Entity extraction needs no change, since a forced tool call skips thinking on Haiku 5.5.
- Only the Anthropic Messages path is affected. The OpenAI-compatible path is untouched.
- Because the fix is response-side only and fragment-level, no contract, method-table or schema updates are expected.

## Out of Scope *(optional)*

- Changing the default model.
- Tuning `effort` for these calls, or setting or disabling `thinking` on them.
- The OpenAI-compatible path (`resp["choices"]`).
- Live verification on Haiku 5.5, which happens on the release candidate.
- Re-recording cassettes.

## Source References *(optional)*

- Community report #974 (the originating report).
- Issue #975 (this issue).
