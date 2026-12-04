# ADR-1015: One Transient-Failure Retry Policy for Every Extractor Backend

**Status**: Accepted
**Date**: 2026-12-03
**Issue**: #1015
**Relates to**: [ADR-1006](1006-ordered-extraction-pipeline.md), [ADR-0914](0914-process-deadline-and-inflight-join.md), [ADR-1012](1012-concurrent-consolidation-of-distinct-entities.md), [ADR-0042](0042-oai-extractor-uds-connection-pooling.md), [ADR-0808](0808-replay-embed-retry-and-zero-vector-record.md); cites ADR-0040 for the "a timeout is never retried" rule only.

## Context

Rate limiting was handled differently by the two extractor backends, and badly by both. The Anthropic path retried a 429 or 529 three times after fixed 1, 2 and 4 s sleeps, ignoring `Retry-After`, with no jitter, in five copies of the same loop (entity and edge extraction share one; consolidation, classify, judge and relation classification each had their own). The OpenAI-compatible path (HTTP and the UDS sidecar) returned any non-2xx at once. A failure before any response (connection reset, DNS, TLS, the peer closing early) was never retried on either.

With 0.24.0 and 0.24.1 one document or batch call can put up to 8 requests in flight (`LCG_EXTRACTION_CONCURRENCY` + `LCG_CONSOLIDATION_CONCURRENCY`). A 429 failed an extraction unit, or silently degraded a consolidation to the bounded merge so the graph differed from an unthrottled run. An integrator pinned concurrency to 1 only because of this.

## Decision

A single policy, `crates/core/src/llm_retry.rs`, is shared by the Anthropic backend and the OpenAI-compatible backend (both transports), for all six call types.

- **What is retried.** HTTP 429 and 503 everywhere; 529 on Anthropic; and a *pre-response transport failure*: a send or connect failure where no HTTP status was received and which is not a client-side timeout (`reqwest`: `!is_timeout() && !is_builder() && (is_connect() || is_request())`; on UDS a dial failure, or a broken connection that survives the existing re-dial).
- **What is not.** A client-side timeout (ADR-0040's outcome: a server that never answers gets exactly one request), 502 and 504 (usually a gateway giving up on a slow upstream; a retry adds load; reversible by widening `is_retryable_status`), every other 4xx/5xx, and any failure after a status was received (including a body cut off mid-read).
- **Backoff.** Exponential with jitter, the ADR-0808 shape: ceiling `1 s · 2^n`, uniform in `[ceiling/2, ceiling]`. A `Retry-After` (delta-seconds or HTTP-date, parsed with `chrono`; zero, past and malformed values ignored) is a *floor*: `max(Retry-After, jittered) + up to ceiling/4` extra jitter, so callers given the same header still do not retry at one instant.
- **Bounds.** One attempt budget and one wait budget per call for every cause: `LCG_EXTRACTION_RETRIES` (default 3, 0–10; 0 disables all retry) and `LCG_EXTRACTION_RETRY_MAX_BACKOFF_MS` (default 30 000, 0–600 000). A wait is clamped to the unspent budget. The defaults keep the Anthropic retry count and a wait of the same order as the old 1+2+4 s, while honouring a typical short `Retry-After`. Both are read per request and fall back to the default with a stderr warning when unparseable. That differs deliberately from ADR-0808's startup-fatal parse, matching `LCG_EXTRACTION_CONCURRENCY`.
- **Independence.** The retry wraps one send. On Anthropic it sits inside each call's one-shot output-token-cap loop (#936/#975), so neither consumes the other's budget. On the OpenAI-compatible backend it wraps `send_chat`, *outside* `send_chat_uds`: a sleeping call releases its UDS pool slot, and the existing one-shot re-dial stays inside a single attempt (a failure that persists after the re-dial then counts as one transport failure under the shared policy).
- **Deadline and cancel: by future-drop, not a trait change.** Every caller (`episode.rs`, `consolidation.rs`, `ordered.rs`) already races the extractor future against the request's deadline/cancel token and drops it, which interrupts the backoff sleep and sends nothing further; the outcome is the existing partial-deadline result. The `Extractor` trait gets no deadline parameter (eight implementers, and it would reach only some call types). The one observable difference: a `Retry-After` longer than the time left sleeps until the deadline rather than failing early.
- **Errors.** When at least one retry was made, the final error says so and names the last cause: `entity extraction HTTP 429 (after 3 retries)`, `chat completion HTTP 503 (after 3 retries): <body>`, `entity extraction failed after 3 retries: transport error: <cause>`. With no retry the text is unchanged. Transport causes are scrubbed of the request URL (#346). The four Anthropic non-extraction calls now report `chat completion HTTP n: <body>` instead of `reqwest`'s `HTTP status client error` text, and keep the response body.
- **Telemetry.** One event, `llm_retry` (`call`, `backend`, `reason` = `rate_limited`|`transport`, `status`, `outcome` = `retry`|`give_up`, `attempt`, `delay_ms`). Token usage is emitted only for a parsed success, so a retried call is counted once.
- **Testing seam.** `with_request_timeout` on both extractors lets a test reach the client-timeout path; the default stays "no client timeout" (a production default would be a separate behaviour change).

## Consequences

- Raising `LCG_EXTRACTION_CONCURRENCY` / `LCG_CONSOLIDATION_CONCURRENCY` against a rate-limited endpoint is safe: a throttled run builds the graph an unthrottled one builds (tested end to end at N = 1 and N = 8).
- A sleeping retry holds its concurrency slot; wall time per unit can rise by up to the wait budget. That is the intended trade, and `deadline_ms` still bounds the request.
- `LlmRouter` is unchanged: it falls back, and latches `primary_failed`, on a final `Err`, which now arrives only after the retry budget is spent.
- The dedup judge keeps its own 30 s `JUDGE_TIMEOUT`, which can cut its retries short; the judge is advisory (a timeout means "not a duplicate").
- A connection dropped after the request was sent may have been processed upstream, costing a duplicate completion. Accepted: extractor calls are read-only.

## Alternatives considered

- **A deadline parameter on the `Extractor` trait** so the extractor can skip a sleep that will not fit. Rejected: large blast radius for an unobservable gain.
- **Retrying 502/504.** Rejected for now (see above).
- **Separate knobs for transport failures, or per call type.** Rejected: one budget is easier to reason about.
- **Adaptive concurrency** (shrink the limits after a 429). A worthwhile follow-up once `llm_retry` shows whether it is needed; out of scope here.
