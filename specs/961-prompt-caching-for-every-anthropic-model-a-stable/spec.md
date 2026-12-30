# Feature Specification: Prompt caching for every Anthropic model, a stable edge tool definition, and no beta header

**Feature Branch**: `fabrik/issue-961`
**Created**: 2026-11-30
**Status**: Specified
**Input**: User description: "Implements community report #955. The decisions below were agreed on that issue.

Prompt caching never applies to non-Sonnet extraction. On a Haiku 5.5 rebuild, all 595 extraction calls reported `cache_read_tokens: 0` and `cache_creation_tokens: 0`, although about 88% of their input sits in a prefix that repeats on every call. There are three causes, all in `crates/core/src/extractor.rs`: (1) `caching_enabled()` is `is_sonnet() && prompt_caching`. (2) `build_edge_tool_schema` puts the batch's entity names in the `enum` for `source_name` and `target_name`. The API renders `tools` before `system`, so a tool that differs per call invalidates the cached prefix behind it. (3) The obsolete `anthropic-beta: prompt-caching-2024-07-31` header is still sent.

Part 1 (low risk): put `cache_control` on the stable prefix of every Anthropic entity-extraction, edge-extraction, dedup-judge and summary call, whatever the model; a prefix below the model's minimum simply isn't cached. Stop sending the beta header. Keep `LCG_ANTHROPIC_PROMPT_CACHING=off` (no `cache_control` sent in that mode). Add a price entry for Claude Haiku 5.5, from Anthropic's published pricing, so `estimated_cost_usd` isn't `null`, and use the cache read and write tokens in that estimate.

Part 2 (measured): make the edge tool definition byte-identical across calls: plain-string `source_name` / `target_name`, with the batch's entity names moved into the user message. Endpoint salvage (ADR-0051) stays the authority for names outside the batch. This is gated on measurement: run the eval fixtures live before and after, and compare the edge endpoint resolution rate and `edges_dropped_unresolvable`. Part 2 doesn't ship (part 1 still does) if `edges_dropped_unresolvable` rises by more than 10% relative, or the resolution rate drops by more than 1 percentage point. The enum was added deliberately in `c4f9f361` to enforce the endpoint contract; note its removal, and the measurement, in an ADR.

Acceptance criteria: (1) Cache hits: with a non-Sonnet model and caching on, consecutive entity calls in one ingest report `cache_read_tokens > 0` after the first call; with part 2 in, consecutive edge calls do too; check against a live or recorded run and post the numbers on the PR, naming the model. (2) Stable prefix: a test asserts two edge-extraction requests for different batches have byte-identical `tools` and `system` blocks (part 2), or identical `system` blocks (part 1 only). (3) Off switch and header: `LCG_ANTHROPIC_PROMPT_CACHING=off` sends no `cache_control`, and no beta header is sent in either mode. (4) Endpoint quality: live before/after numbers are on the PR, and part 2 is in or out per the gate. (5) Cassettes: re-record those the request change invalidates, and list them. (6) Docs and release: docs updated and a changelog fragment added; ships as a patch, with no storage or protocol change.

Sequencing: blocked by #950, which changes edge extraction. Keep the eval baselines separate."

## Background

Anthropic prompt caching only helps when the request prefix (rendered as `tools`, then `system`, then `messages`) is identical across calls. Today the service enables caching only for Sonnet-class models, so users running cheaper models such as Haiku 5.5 for bulk extraction pay full input price on every call. A reported Haiku 5.5 rebuild made 595 extraction calls and got zero cache reads and zero cache writes, even though roughly 88% of each call's input is a prefix that repeats on every call.

Three causes were identified on community report #955:

1. Caching is gated on the model being Sonnet.
2. The edge-extraction tool definition embeds the current batch's entity names as an allowed-values list for the source and target endpoints. Because the tool definition is part of the prefix and differs per batch, it invalidates the cached prefix behind it, so edge calls can never hit the cache even on Sonnet.
3. A deprecated beta header for prompt caching is still sent. Caching is now generally available and the header is unnecessary.

The allowed-values list was added deliberately (commit `c4f9f361`) to enforce the endpoint contract, and endpoint salvage (ADR-0051) is the fallback for names outside the batch. Removing it trades a hard schema constraint for cacheability, so that half of the work is gated on measured extraction quality. The first half (caching everywhere, no beta header, pricing) carries no such trade-off and ships regardless.

This issue is blocked by #950, which changes edge extraction; eval baselines for the two must be kept separate so each change's effect is attributable.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Cache hits for every Anthropic model (Priority: P1)

An operator ingesting or rebuilding a corpus with a non-Sonnet Anthropic model (e.g. Haiku 5.5) with caching on sees the repeated prefix of entity-extraction, dedup-judge, summary and edge-extraction calls cached, with usage reporting non-zero cache read tokens after the first call.

**Why this priority**: It delivers the main cost and latency benefit with the lowest risk, and does not depend on the measured Part 2.

**Independent Test**: Run (or replay a recorded run of) an ingest with a non-Sonnet model and caching on; confirm the second and later entity-extraction calls report `cache_read_tokens > 0`, and that request bodies for every call type carry `cache_control` on the stable prefix.

**Acceptance Scenarios**:

1. **Given** a non-Sonnet Anthropic model and caching enabled, **When** an entity-extraction, edge-extraction, dedup-judge or summary request is built, **Then** its stable prefix carries `cache_control`.
2. **Given** a non-Sonnet model and caching on, **When** two consecutive entity-extraction calls run in one ingest, **Then** the second reports `cache_read_tokens > 0`.
3. **Given** a stable prefix shorter than the model's minimum cacheable length, **When** the request is sent, **Then** it succeeds normally and simply is not cached (no error, no retry).

---

### User Story 2 - Off switch and no beta header (Priority: P1)

An operator who disables caching, or whose gateway rejects unknown headers, gets requests with no caching markers and no obsolete beta header.

**Why this priority**: The off switch is an existing operator contract and strict gateways (#346) are sensitive to extra headers.

**Independent Test**: Build requests with caching on and off and assert on headers and bodies.

**Acceptance Scenarios**:

1. **Given** `LCG_ANTHROPIC_PROMPT_CACHING=off`, **When** any Anthropic request is built, **Then** no `cache_control` appears anywhere in the body.
2. **Given** caching on or off, **When** any Anthropic request is built, **Then** no `anthropic-beta` prompt-caching header is sent.

---

### User Story 3 - Cost estimate for Haiku 5.5 including cache tokens (Priority: P2)

An operator running Haiku 5.5 sees a numeric `estimated_cost_usd`, which accounts for cache-read and cache-write tokens at their respective prices.

**Why this priority**: Without it the savings from Story 1 are invisible, and the estimate is `null` for this model today.

**Independent Test**: Compute the estimate for a usage record with known input, output, cache-read and cache-write token counts and compare it to a hand calculation from Anthropic's published Haiku 5.5 pricing.

**Acceptance Scenarios**:

1. **Given** a usage record for Haiku 5.5, **When** the cost is estimated, **Then** the result is a number, not `null`.
2. **Given** a usage record with non-zero cache-read and cache-write tokens, **When** the cost is estimated, **Then** those tokens are priced at the cache-read and cache-write rates rather than the plain input rate (or ignored).

---

### User Story 4 - Stable edge tool definition, gated on measurement (Priority: P2)

Edge-extraction requests for different batches share a byte-identical tool definition and system prompt, with the batch's entity names supplied in the user message, so consecutive edge calls hit the cache — provided endpoint quality does not regress beyond the agreed thresholds.

**Why this priority**: Edge calls are a large share of extraction traffic and cannot cache otherwise, but this changes a deliberate contract, so it ships only if measurement supports it.

**Independent Test**: A test builds edge-extraction requests for two different batches and asserts byte-identical `tools` and `system` blocks. A live before/after eval run on the fixtures yields the gate numbers.

**Acceptance Scenarios**:

1. **Given** two edge-extraction requests for different batches, **When** compared, **Then** their `tools` and `system` blocks are byte-identical and only the user message differs.
2. **Given** the live eval fixtures run before and after, **When** `edges_dropped_unresolvable` rises by no more than 10% relative and the endpoint resolution rate drops by no more than 1 percentage point, **Then** Part 2 ships.
3. **Given** either threshold is breached, **When** the gate is evaluated, **Then** Part 2 is left out, Part 1 still ships, and the measurement is recorded.
4. **Given** Part 2 is in and a model returns an endpoint name outside the batch, **When** the edge is processed, **Then** endpoint salvage (ADR-0051) decides whether it is kept, as before.

---

### Edge Cases

- Prefix below the model's minimum cacheable length: no caching, no failure.
- Strict or proxy gateways (#346) that reject unrecognised fields or headers: removing the beta header must not break them; `cache_control` is only sent when caching is on.
- Haiku-class models with a higher minimum cacheable prefix than Sonnet: short prompts silently won't cache.
- A model name with no price entry still yields a `null` estimate rather than a wrong number.
- Cassette-based tests whose recorded requests change because of the new `cache_control` blocks, removed header, or moved entity names.
- Batches containing entity names that need sanitising or are very numerous, now rendered into the user message instead of a schema list.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: When caching is enabled, every Anthropic entity-extraction, edge-extraction, dedup-judge and summary request MUST carry `cache_control` on its stable prefix regardless of the configured model.
- **FR-002**: No Anthropic request MUST send the `anthropic-beta: prompt-caching-2024-07-31` header, in either caching mode.
- **FR-003**: With `LCG_ANTHROPIC_PROMPT_CACHING=off`, no Anthropic request body MUST contain `cache_control`.
- **FR-004**: A prefix shorter than the model's minimum cacheable length MUST NOT cause an error or a changed request flow.
- **FR-005**: The cost estimator MUST have a price entry for Claude Haiku 5.5 taken from Anthropic's published pricing, so `estimated_cost_usd` is not `null` for it.
- **FR-006**: The cost estimate MUST include cache-read and cache-write tokens, priced at their respective rates, for all models with a price entry.
- **FR-007**: *(Part 2, conditional on the gate)* The edge-extraction tool definition MUST be byte-identical across calls, with `source_name` and `target_name` as plain strings and no per-batch values.
- **FR-008**: *(Part 2)* The batch's entity names MUST be supplied to the model in the edge-extraction user message.
- **FR-009**: *(Part 2)* Endpoint salvage (ADR-0051) MUST remain the authority for resolving or rejecting endpoint names outside the batch.
- **FR-010**: Part 2 MUST NOT ship if, on the live eval fixtures, `edges_dropped_unresolvable` rises by more than 10% relative or the edge endpoint resolution rate drops by more than 1 percentage point versus the pre-change baseline; Part 1 ships either way.
- **FR-011**: Eval baselines for this change MUST be recorded separately from #950's, so each change's effect on edge quality is attributable.
- **FR-012**: A test MUST assert that two edge-extraction requests for different batches have identical `system` blocks (Part 1), and identical `tools` blocks as well if Part 2 ships.
- **FR-013**: Tests MUST cover the presence/absence of `cache_control` and of the beta header in both caching modes, for each of the four call types.
- **FR-014**: If Part 2 ships, an ADR MUST record the removal of the endpoint enum (added in `c4f9f361`) and the before/after measurement; if Part 2 is held back, the ADR MUST record the measurement and why. The ADR MUST be named for this issue number per the repository's ADR convention.
- **FR-015**: Recorded cassettes invalidated by the request changes MUST be re-recorded and listed on the PR.
- **FR-016**: User-facing and operator docs MUST be updated to reflect model-independent caching, the removed header, and (if shipped) the stable edge tool; a changelog fragment MUST be added.
- **FR-017**: The change MUST NOT alter storage formats or the wire protocol, and ships as a patch release.

### Key Entities *(if applicable)*

- **Stable prefix**: the portion of an Anthropic request (tool definitions, then system prompt) that is identical across calls of the same type and therefore cacheable.
- **Usage record**: per-call token counts (input, output, cache read, cache creation) used to compute `estimated_cost_usd`.
- **Edge endpoint resolution rate / `edges_dropped_unresolvable`**: eval metrics measuring how often extracted edges' endpoints map to known entities, and how many edges are dropped because they do not.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: On a live or recorded ingest with a non-Sonnet model (named on the PR) and caching on, entity-extraction calls after the first report `cache_read_tokens > 0`; on the reported Haiku 5.5 scenario, the zero-cache-read result is eliminated. Numbers are posted on the PR.
- **SC-002**: If Part 2 ships, edge-extraction calls after the first in one ingest also report `cache_read_tokens > 0`, with numbers posted on the PR.
- **SC-003**: With caching off, zero requests contain `cache_control`; in either mode, zero requests contain the beta header.
- **SC-004**: `estimated_cost_usd` for a Haiku 5.5 run is a number and matches a hand calculation from published pricing, including cache tokens, to rounding.
- **SC-005**: Live before/after eval numbers for edge endpoint resolution rate and `edges_dropped_unresolvable` are on the PR, and Part 2 is in only if both gate thresholds are respected.
- **SC-006**: The full local test gate and CI pass after cassettes are re-recorded, and the re-recorded cassettes are listed.

## Assumptions

- Part 1 and Part 2 may land in one PR, but Part 2 can be dropped independently without affecting Part 1.
- The "before" baseline for the gate is the state after #950 merges, so #950's edge-quality changes are not attributed to this issue.
- "Resolution rate" and `edges_dropped_unresolvable` are the existing eval metrics for edge endpoints; no new metrics are required.
- Live eval runs need Anthropic API access during the Implement/Validate stages; if unavailable, Part 2 cannot be shown to pass the gate and is held back.
- A place for the cache-token numbers is the PR description; they need not be committed.
- Haiku 5.5 pricing is taken from Anthropic's published pricing page at implementation time.
- Models other than Haiku 5.5 that lack a price entry continue to report a `null` estimate; adding more entries is not required here.

## Out of Scope *(optional)*

- Changes to edge extraction itself (#950).
- Caching for non-Anthropic providers.
- Changing cache TTL or adding multiple cache breakpoints beyond the stable prefix.
- Price entries for models other than Haiku 5.5.
- Any storage or protocol change.

## Source References *(optional)*

- Community report #955 (where the decisions were agreed); blocked by #950; strict gateways #346
- ADR-0051 (endpoint salvage); commit `c4f9f361` (introduced the endpoint enum)
- Areas named in the issue: the extractor module (`caching_enabled`, `build_edge_tool_schema`, request headers), `anthropic_config.rs`, `telemetry.rs` (`cost_for_usage`)
