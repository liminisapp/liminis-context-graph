# Feature Specification: Shared transient-failure retry (429/503/529 and pre-response transport failures) with backoff and Retry-After for every extractor backend

**Feature Branch**: `fabrik/issue-1015`
**Created**: 2026-12-03
**Status**: Specified
**Input**: User description: "Extractors: retry 429/503 with backoff and Retry-After on every backend, so extraction and consolidation concurrency is safe on a rate-limited endpoint. Make every extractor backend handle rate limiting the same way: retry a 429 (and 503/529) with backoff and honour `Retry-After`. Then a caller can raise `LCG_EXTRACTION_CONCURRENCY` / `LCG_CONSOLIDATION_CONCURRENCY` without a tight endpoint turning a busy moment into failed units." (Full original issue text: see the issue's edit history; its numbered requirements and success criteria are folded into the sections below.)

## Background

Today the two extractor backends handle rate limiting differently, and neither handles it well.

- **Anthropic path.** A 429 or 529 is retried up to 3 times after fixed delays of 1, 2 and 4 s. `Retry-After` is ignored. There is no jitter, so concurrent calls that hit a 429 together retry together. The same loop is copied into the classify, judge and relation-classify sends.
- **OpenAI-compatible path** (`LCG_EXTRACTION_URL` / `--extractor-http`, and the UDS sidecar). Any non-2xx response is returned at once. There is no retry on 429, 503 or anything else. The UDS transport retries only a broken connection, once.

Consequences of the OpenAI-compatible behaviour:

- **Extraction:** a 429 fails the unit (`entity extraction HTTP 429` / `edge extraction HTTP 429`). Under the ordered engine (ADR-1006) the job then fails at its earliest failing unit.
- **Consolidation** (ADR-1012): a 429 drops to the bounded merge, so the graph quietly differs from a run that was not throttled.

Concurrency makes this more likely. 0.24.0 runs extraction at `LCG_EXTRACTION_CONCURRENCY` (default 4). 0.24.1 adds consolidation at `LCG_CONSOLIDATION_CONCURRENCY` (default 4). One document or batch call can put up to 8 requests in flight against one backend. Corporate gateways and hosted OpenAI-compatible endpoints often allow only a few concurrent requests. At least one integrator (the Liminis app) pins extraction concurrency to 1 whenever `LCG_EXTRACTION_URL` is set, purely because a 429 is not retried, and will have to do the same for consolidation.

The goal is that rate limiting is absorbed by a single, predictable retry policy, so raising concurrency is safe on a rate-limited endpoint and a throttled run produces the same graph as an unthrottled one.

Precedent in the product: WAL replay already retries transient *embedder* failures (HTTP 429, 5xx) with jittered exponential backoff (`LCG_REPLAY_EMBED_RETRIES`, `LCG_REPLAY_EMBED_BACKOFF_MS`, ADR-0808). ADR-0040 establishes that a client-side timeout is never retried.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Extraction survives a 429 on an OpenAI-compatible endpoint (Priority: P1)

An integrator points `LCG_EXTRACTION_URL` at a rate-limited gateway and runs `knowledge_process_document` or `knowledge_process_batch` at the default extraction concurrency. When the gateway answers some requests with 429 (with or without `Retry-After`), the service waits and retries, and the units commit as if nothing had happened.

**Why this priority**: This is the failure the issue reports. It forces integrators to pin concurrency to 1, and it fails whole jobs.

**Independent Test**: Run an extraction against a mock HTTP endpoint that answers 429 once per request and then 200. Verify the units commit and the resulting graph equals the graph from an unthrottled run, at concurrency 1 and at 8.

**Acceptance Scenarios**:

1. **Given** an endpoint that returns 429 with `Retry-After: 1` and then 200, **When** a unit's entity or edge extraction is sent, **Then** the call waits at least the advertised interval, retries, and the unit commits.
2. **Given** an endpoint that returns 429 without `Retry-After` and then 200, **When** extraction runs, **Then** the call retries after a jittered exponential backoff and the unit commits.
3. **Given** extraction concurrency 8 and an endpoint that throttles some of the concurrent calls, **When** the job completes, **Then** the graph is identical to the one produced at concurrency 1 against an unthrottled endpoint.

---

### User Story 2 - Consolidation does not silently degrade under throttling (Priority: P1)

A consolidation call (merging summaries of a duplicate entity) that is throttled with a 429 and then succeeds produces the consolidated summary, not the bounded-merge fallback.

**Why this priority**: Without this, a busy moment silently changes the graph content, with no error to alert the operator.

**Independent Test**: Run a consolidation against a mock endpoint that returns 429 then 200. Verify the summary is the consolidated one.

**Acceptance Scenarios**:

1. **Given** a consolidation call and an endpoint returning 429 once and then a valid completion, **When** the merge runs, **Then** the stored summary is the consolidated summary.
2. **Given** an endpoint that returns 429 on every attempt, **When** the retry budget is exhausted, **Then** consolidation falls back exactly as it does today for an unavailable backend, and the give-up is recorded in telemetry.

---

### User Story 3 - One policy for every backend and every call type (Priority: P1)

A maintainer and an operator get the same retry behaviour whichever backend is configured (Anthropic, OpenAI-compatible HTTP, UDS sidecar) and whichever call is made (entity extraction, edge extraction, consolidation, classify, duplicate judging, relation classification).

**Why this priority**: Today six near-identical Anthropic loops exist and the other backend has none, so behaviour diverges by accident.

**Independent Test**: For each backend and each call type, drive a mock that returns a retryable status then success, and verify the same retries happen. Repeat with a non-retryable status and verify no retry.

**Acceptance Scenarios**:

1. **Given** any backend and any call type, **When** the endpoint returns 429 or 503 and then success, **Then** the call succeeds after a retry.
2. **Given** the Anthropic backend, **When** the endpoint returns 529 and then success, **Then** the call succeeds after a retry.
3. **Given** any backend, **When** the endpoint returns a non-retryable 4xx (for example 400, 401, 403, 404, 422), **Then** the call fails at once with no retry.

---

### User Story 4 - Retries are bounded and respect the request deadline (Priority: P1)

A call that keeps getting throttled stops after a configurable number of attempts and a bounded total wait, reports a clear error naming the status, and never keeps waiting past the request's `deadline_ms`.

**Why this priority**: Unbounded waiting would turn rate limiting into hung requests and break the deadline contract (ADR-0914, ADR-1006).

**Independent Test**: Use a mock that always returns 429. Verify the call fails after the configured attempts with an error naming 429. Repeat with a short `deadline_ms` and `Retry-After` longer than the time left, and verify the result is the existing partial-deadline outcome, with no further request sent after the deadline.

**Acceptance Scenarios**:

1. **Given** an endpoint that always returns 429 and a retry limit of N, **When** a call is made, **Then** it makes at most N retries, then fails with an error that names the HTTP status (for example `entity extraction HTTP 429`).
2. **Given** a `Retry-After` longer than the time left before `deadline_ms`, **When** the retry would not fit, **Then** the call is cut off at the deadline: it sends no further request, and the request reports the deadline through the existing partial-deadline semantics (committed units stay committed, `deadline_exceeded` on batch), not a hard error. The wait itself is not skipped up front; the caller drops the extractor future at the deadline, which ends it (ADR-1015).
3. **Given** a `Retry-After` larger than the configured maximum wait, **When** the call retries, **Then** it waits no longer than the maximum.
4. **Given** a client-side timeout, **When** the request times out, **Then** it is not retried (ADR-0040).

---

### User Story 5 - Operator can see throttling (Priority: P2)

An operator can tell from telemetry whether a backend is throttling and for which kind of call, to decide whether to lower the concurrency settings.

**Why this priority**: The retry makes throttling invisible to callers on success, so without a signal the operator cannot tune concurrency.

**Independent Test**: Run a throttled workload and inspect telemetry for retry and give-up counts broken down by call type and status.

**Acceptance Scenarios**:

1. **Given** a call that retried after a 429 and then succeeded, **When** telemetry is read, **Then** it shows a retry for that call type, status 429 and reason `rate_limited`.
2. **Given** a call that exhausted its retries, **When** telemetry is read, **Then** it shows a give-up for that call type and last status.

---

### User Story 6 - Operator can tune the policy (Priority: P2)

An operator can set the maximum retry attempts and the maximum total backoff through environment variables, read the same way as the concurrency knobs, with defaults that keep today's Anthropic behaviour roughly the same.

**Why this priority**: Different gateways need different tolerance, and the defaults must not regress current Anthropic users.

**Independent Test**: Set each variable to a valid and an invalid value; verify the effective policy, the warning-and-default behaviour for an unparseable value, and that `docs/configuration.md` documents both.

**Acceptance Scenarios**:

1. **Given** the retry-attempts variable set to 0, **When** an endpoint returns 429, **Then** the call fails at once, the pre-change OpenAI-compatible behaviour.
2. **Given** an unparseable value, **When** a request starts, **Then** a warning is written to stderr and the default is used.
3. **Given** the variables unset on the Anthropic backend, **When** an endpoint returns 429 repeatedly, **Then** the number of retries matches today's (3) and the total wait is of the same order as today's 1 + 2 + 4 s.

---

### User Story 7 - A transient connection failure does not end the run (Priority: P1)

A request that fails before any HTTP response arrives (connection refused or reset, DNS or TLS failure, or the peer closing the connection before the response headers) is retried under the same shared policy, so one transient network hiccup no longer fails an extraction or silently degrades a consolidation. This was observed live: in the 0.24.0 check on the Anthropic backend at concurrency 1, a single transient `error sending request` failed an extraction and ended the run.

**Why this priority**: It is the same class of problem as a 429, a transient failure that is safe to retry because no response arrived and nothing was consumed, and it ended a real run.

**Independent Test**: Run each transport against a test server that accepts the connection and then drops it without responding on the first attempt, and serves a valid response on a later attempt. Verify the call succeeds.

**Acceptance Scenarios**:

1. **Given** a server that accepts a connection and drops it without responding, then answers normally, **When** a call is made on any transport (Anthropic, OpenAI-compatible HTTP, UDS sidecar), **Then** the call is retried after a jittered exponential backoff and succeeds on a later attempt.
2. **Given** a server that never responds, **When** the client timeout fires, **Then** the call fails as a timeout and exactly one request was sent.
3. **Given** a consolidation call whose first attempt fails with a transport failure that a retry absorbs, **When** the merge runs, **Then** the stored summary equals the summary from an unthrottled run, as for a 429.
4. **Given** a transport failure on every attempt, **When** the retry budget is exhausted, **Then** the final error says the call was retried and names the last cause, and telemetry records the give-up with reason `transport`.
5. **Given** a UDS sidecar connection that stays broken after the existing one-shot re-dial, **When** the re-dial also fails, **Then** that failure counts as a transport failure under the shared policy, and the re-dial does not consume the shared retry budget.

---

### Edge Cases

- A `Retry-After` given as an HTTP-date in the past, zero, or negative: retry after the minimum backoff, not an unbounded or immediate tight loop.
- A malformed `Retry-After`: ignored; fall back to jittered exponential backoff.
- A 503 with `Retry-After`: honoured the same as 429.
- Concurrent calls that all receive 429 together must not all retry at the same instant (jitter), including when `Retry-After` is present and identical.
- A cancelled request (client disconnect or cancel) during a backoff sleep: the sleep is interrupted and no further attempt is made.
- A retry after a truncated or `max_tokens`-bounded call: the existing one-shot token-cap retry (#936) and the rate-limit retry are independent; a rate-limit retry does not consume the token-cap retry, and vice versa.
- The UDS sidecar returning 429/503 in its response: retried under the same policy. The existing single re-dial on a broken connection is unchanged and independent of the shared budget; a failure that persists after the re-dial is handled as a transport failure under the shared policy.
- Response bodies of failed attempts are still captured for extraction-failure telemetry on the final failure.
- Retried attempts must not double-count token usage: a throttled or failed attempt produced no completion.
- Deadline exhausted while the call is idle between retries, with units already committed under concurrency > 1: committed work is kept, uncommitted finished work follows the existing ADR-1006 deadline rules.
- A transport failure has no `Retry-After`, so the computed backoff always applies. The deadline limit, the maximum total backoff and cancellation apply to it exactly as they do to a rate-limit wait.
- A failure after an HTTP status was received (for example a response cut off partway through its body, or a non-retryable status) is not a transport failure for this purpose and is not retried, except for the retryable statuses in FR-003.
- A mixed sequence (for example a transport failure, then a 429, then success) draws on one shared attempt budget and one shared total-backoff budget.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: A single transient-failure retry policy MUST be shared by the Anthropic backend and the OpenAI-compatible backend (HTTP and UDS sidecar transport). The separately copied Anthropic retry loops MUST be replaced by it.
- **FR-002**: The policy MUST apply to every extractor call type: entity extraction, edge extraction, consolidation, classify, duplicate judging, and relation classification.
- **FR-003**: HTTP 429 and 503 MUST be retried on every backend. HTTP 529 MUST be retried on the Anthropic backend.
- **FR-004**: HTTP 502 and 504 MUST NOT be retried. Other 4xx statuses and client-side timeouts MUST NOT be retried; they fail at once as they do today. Any failure after an HTTP status was received, other than the retryable statuses in FR-003, MUST NOT be retried.
- **FR-005**: The delay between attempts MUST be exponential with jitter, so concurrent callers do not retry in lockstep.
- **FR-006**: When the response carries a `Retry-After` header (delta-seconds or HTTP-date), the wait before the next attempt MUST be at least that value, capped at the configured maximum total backoff. A malformed, zero or past value falls back to the computed backoff.
- **FR-007**: The total time a single call spends waiting between retries, for any retryable cause, MUST be bounded by the configured maximum total backoff.
- **FR-008**: No retry MUST start after the request's `deadline_ms` has passed, and a backoff that would end past it MUST NOT outlive it: the caller drops the extractor future at the deadline, which interrupts the sleep, so no further request is sent (the `Extractor` trait takes no deadline, see ADR-1015). In that case the call MUST end through the existing partial-deadline semantics (committed work kept, deadline reported as a result where the method does that today), not as a hard error.
- **FR-009**: A call that exhausts its retries MUST fail with an error that names the HTTP status and call type, matching the current error text shape (for example `entity extraction HTTP 429`), and consolidation MUST then fall back to the bounded merge as it does today for an unavailable backend. When the last cause was a transport failure there is no status; the error names the call type and the last transport cause instead (see FR-021).
- **FR-010**: Retried calls that eventually succeed MUST give the same result as an unthrottled call: the graph produced at any concurrency against a throttled endpoint MUST equal the graph produced against an unthrottled one.
- **FR-011**: A maximum-retry-attempts setting MUST be configurable by an environment variable, read per request in the same way as `LCG_EXTRACTION_CONCURRENCY`. A value of `0` disables retry for every retryable cause. An unparseable value logs a warning to stderr and uses the default.
- **FR-012**: A maximum-total-backoff setting MUST be configurable by an environment variable, with the same reading and fallback rules as FR-011.
- **FR-013**: The defaults MUST keep today's Anthropic behaviour roughly the same: 3 retries and a total backoff budget of the same order as the current 1 + 2 + 4 s, enough to honour a typical short `Retry-After`.
- **FR-014**: Both variables, their defaults, ranges and the retry semantics (including transport failures) MUST be documented in `docs/configuration.md`, and the change MUST have a changelog fragment.
- **FR-015**: Telemetry MUST record each retry and each give-up, per call type, with the reason (`rate_limited` or `transport`) and, for `rate_limited`, the HTTP status, so an operator can see whether a backend is throttling or the network is unreliable.
- **FR-016**: A request cancelled during a backoff wait MUST stop waiting and make no further attempt.
- **FR-017**: Transient-failure retry MUST be independent of the existing one-shot output-token-cap retry and the UDS broken-connection re-dial; neither consumes the other's budget.
- **FR-018**: A request that fails before any HTTP response is received MUST be retried under the same shared policy as FR-003. That covers a refused or reset connection, a DNS or TLS failure, and the peer closing the connection before the response headers. It uses the same jittered exponential backoff, the same maximum attempts and the same maximum total backoff; there is no `Retry-After` to honour.
- **FR-019**: Transport-failure retry MUST apply on all three transports (Anthropic, OpenAI-compatible HTTP, UDS sidecar) and to all six call types.
- **FR-020**: A client-side timeout MUST NOT be retried as a transport failure (ADR-0040): a server that never responds results in exactly one request being sent.
- **FR-021**: When the retry budget is exhausted, the final error MUST say the call was retried and name the last cause (the HTTP status for a rate-limit or overload status, or the transport failure for a send or connect failure).
- **FR-022**: Under consolidation, a transport failure that a retry absorbs MUST yield the same summary as an unthrottled run; one that exhausts the budget falls back as in FR-009.

### Key Entities *(if applicable)*

- **Retry policy**: The set of retryable causes (statuses and pre-response transport failures), maximum attempts, backoff curve, `Retry-After` handling, maximum total backoff, and deadline limit; shared by all backends and call types.
- **Retry/give-up telemetry record**: An event keyed by call type and reason (`rate_limited` or `transport`), carrying the HTTP status where there is one, with a retry or give-up outcome.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: Against a mock endpoint that returns 429 (with and without `Retry-After`) and then 200, an extraction job commits every unit and produces a graph identical to an unthrottled run, at extraction concurrency 1 and at 8.
- **SC-002**: A consolidation call that gets a 429 and then succeeds stores the consolidated summary, not the bounded-merge fallback.
- **SC-003**: A call that keeps getting 429 fails after the configured number of attempts with an error naming the status, and consolidation then degrades as it does today.
- **SC-004**: With a request deadline shorter than the next required wait, no HTTP request is sent after the deadline and the outcome is the existing partial-deadline result, not an error.
- **SC-005**: A non-retryable 4xx (and a client-side timeout) fails at once with exactly one request sent.
- **SC-006**: The same retry behaviour, for both rate-limit statuses and pre-response transport failures, is verified for each of the three backend transports and each of the six call types.
- **SC-007**: With no environment variables set, the Anthropic backend retries a 429/529 3 times with a total wait of the same order as today's.
- **SC-008**: After a throttled run, an operator can read from telemetry the retry count and give-up count per call type, reason and status.
- **SC-009**: With the integrator's current workaround removed (extraction concurrency above 1 against `LCG_EXTRACTION_URL`), a throttling endpoint no longer causes failed extraction units within the retry budget.
- **SC-010**: A test server that accepts and then drops the connection without responding is retried and the call succeeds on a later attempt, on each of the three transports.
- **SC-011**: A server that never responds hits the client timeout and exactly one request is sent.
- **SC-012**: A consolidation whose transport failure is absorbed by a retry stores the same summary as an unthrottled run, and a transport failure that persists ends with an error that says it was retried and names the last cause.

## Assumptions

- **Retry statuses (decision on 502/504):** 502 and 504 are not retried. They often mean a gateway timed out waiting for a long-running upstream call, and a retry would add load and echo ADR-0040's "a timeout is never retried". The choice is reversible later by adding them to the retryable set.
- **Defaults:** 3 retries, and a total-backoff budget on the order of tens of seconds (about 30 s) so a typical `Retry-After` of a few seconds is honoured; the exact figures are for Plan to set, within FR-013. Variable names follow the existing `LCG_*` convention.
- **Backoff curve:** base 1 s doubling per attempt, with jitter in the upper half of the interval, as in the replay-embedding retry (ADR-0808).
- **Retry-After over the cap:** a `Retry-After` longer than the maximum is clamped to the maximum rather than treated as an immediate give-up.
- **Idempotency:** extractor calls are read-only requests to the LLM; retrying them has no side effect other than cost. A connection dropped after the request was sent may in rare cases have been processed upstream, which can cost a duplicate completion; this is accepted.
- **One budget for all causes:** rate-limit retries and transport-failure retries share one attempt count and one total-backoff budget per call, controlled by the same two variables; there are no separate knobs for transport failures.
- **Transport failure boundary:** a failure counts as a transport failure only if no HTTP status was received and it is not a client-side timeout. The Plan stage decides how the client library's error kinds map onto that definition.
- **Telemetry surface:** the existing telemetry event stream is the operator-facing signal; adding counters to `knowledge_status` is not required.
- **Consolidation scope:** `LCG_CONSOLIDATION_CONCURRENCY` and ADR-1012 are part of 0.24.1 and later; this work applies to the consolidation call wherever it is made.
- **One policy per process:** a single set of retry settings applies to all call types; per-call-type tuning is not needed.
- The mock-endpoint tests from the issue's success criteria and the dropped-connection tests above are the acceptance tests.

## Out of Scope *(optional)*

- Adaptive concurrency (shrinking the effective extraction and consolidation limits after a 429, AIMD or similar). It is a valuable follow-up, but the retry policy must land first and telemetry from it will show whether it is needed. File as a separate issue.
- Rate-limit handling for the embedder and reranker (replay-embedding retry already exists under ADR-0808; live-ingest embedding is not covered here).
- Retrying 502, 504, other 5xx, other 4xx, client-side timeouts, or any failure after an HTTP status was received other than the retryable statuses.
- Per-call-type or per-model retry tuning, or separate retry knobs for transport failures.
- Changing the default values of `LCG_EXTRACTION_CONCURRENCY` or `LCG_CONSOLIDATION_CONCURRENCY`.
- A client-side request-rate limiter or token bucket.
- Changing the UDS sidecar's existing one-shot re-dial on a broken connection.

## Source References *(optional)*

- Issue #1015 (original text, including the code locations observed at v0.24.1) and the follow-up comment adding pre-response transport failures (live 0.24.0 check, Anthropic backend, concurrency 1, one transient `error sending request`).
- ADR-1006 (ordered extraction pipeline) and ADR-0914 (process deadline); ADR-1012 (concurrent consolidation); ADR-0040 (timeouts never retried); ADR-0808 (replay embedding retry and backoff precedent).
- `docs/configuration.md`: `LCG_EXTRACTION_CONCURRENCY`, `LCG_REPLAY_EMBED_RETRIES`, `LCG_REPLAY_EMBED_BACKOFF_MS`.
- RFC 9110 §10.2.3 (`Retry-After`: delta-seconds or HTTP-date).
