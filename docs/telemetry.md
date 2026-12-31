---
layout: default
title: Telemetry
---

# Telemetry

The `liminis-context-graph` service emits structured JSON Lines (JSONL) telemetry events that give operators per-call timing, token usage with estimated cost, and WAL throughput counters.

## Transport

**Default**: Events are written to **stderr**, one JSON object per line.

```
{"type":"ipc_call","ts_ms":1716100000000,"method":"knowledge_find_entities","request_id":1,"duration_ms":42,"success":true}
```

**Future**: Set `LIMINIS_TELEMETRY_SOCKET` to a UNIX socket path to stream events there instead of (or in addition to) stderr. This transport is not yet implemented.

To capture events from the default transport:

```sh
./liminis-context-graph 2> telemetry.jsonl
```

## Event Types

Telemetry is scoped to the process, not to individual graphs within it: no event type carries a
`group_id` (or similar per-graph) field today, including `ipc_call` for calls that operate on a
specific group — this is a gap for anyone trying to attribute telemetry to one graph in a
multi-graph workspace, not a documentation omission.

All events share two common fields:

| Field | Type | Description |
|-------|------|-------------|
| `type` | string | Discriminant identifying the event kind (see table below) |
| `ts_ms` | u64 | Unix epoch timestamp in milliseconds when the event was emitted |

### `ipc_call`

Emitted after every IPC request completes, from `handlers::dispatch()`. This is a **hot-path event** — it fires on every request.

| Field | Type | Description |
|-------|------|-------------|
| `method` | string | JSON-RPC method name (e.g. `knowledge_add_episode`) |
| `request_id` | any | JSON-RPC request `id` value as-is |
| `duration_ms` | u64 | Wall-clock time from request receipt to response, in milliseconds |
| `success` | bool | `true` if the handler returned `Ok`, `false` for any error |

Example:
```json
{"type":"ipc_call","ts_ms":1716100000000,"method":"knowledge_add_episode","request_id":1,"duration_ms":42,"success":true}
```

### `token_usage`

Emitted after every successful LLM call from `extractor.rs`, by both `AnthropicExtractor` and `OaiExtractor` (the OpenAI-compatible HTTP and UDS path). This is a **hot-path event** for `knowledge_add_episode` calls. On the OpenAI-compatible path the event is skipped when the response has no `usage` object, the cache fields are always `0`, and `estimated_cost_usd` is `null` unless the model is in the pricing table.

| Field | Type | Description |
|-------|------|-------------|
| `role` | string | Which LLM use-case produced these tokens: `"extraction"`, `"dedup"` (the LLM dedup judge, #652), `"classify"` (entity/relation classification, #936) or `"consolidate"` (entity-summary consolidation, #991) |
| `model` | string | Model identifier (e.g. `claude-haiku-4-5-20251001`) |
| `input_tokens` | u64 | Input tokens billed by the API |
| `output_tokens` | u64 | Output tokens billed by the API |
| `cache_read_tokens` | u64 | Tokens served from the prompt cache (cheaper rate) |
| `cache_creation_tokens` | u64 | Tokens written into the prompt cache |
| `estimated_cost_usd` | f64 or null | Estimated cost in USD, or `null` if the model is not in the pricing table |

Example:
```json
{"type":"token_usage","ts_ms":1716100000001,"role":"extraction","model":"claude-haiku-4-5-20251001","input_tokens":512,"output_tokens":128,"cache_read_tokens":384,"cache_creation_tokens":0,"estimated_cost_usd":0.000512}
```

### `short_call_cap_hit`

Emitted when the **first** request of a short-answer Anthropic call (summary consolidation, the LLM dedup judge, entity or relation classification) stops on the output-token limit and so triggers the one-shot cap retry (#975, #936). One event per call, first attempt only — a second-attempt hit is not counted. Emitted for every Anthropic model, so a non-thinking model gives a before/after baseline (#991). For consolidation and the judge the trigger is a `max_tokens` stop with no `text` block (thinking spent the budget); for classification it is any `max_tokens` stop, matching the retry.

| Field | Type | Description |
|-------|------|-------------|
| `call` | string | `"consolidate_summary"`, `"judge_duplicates"`, `"classify_entities"` or `"classify_relations"` |
| `model` | string | Model identifier |
| `max_tokens` | u32 | The first-attempt cap that was hit |
| `thinking_default` | bool | `true` when the model thinks by default (the larger cap and `LCG_SHORT_CALL_EFFORT` applied) |

Example:
```json
{"type":"short_call_cap_hit","ts_ms":1716100000003,"call":"consolidate_summary","model":"claude-haiku-5-5","max_tokens":2048,"thinking_default":true}
```

### `llm_retry`

Emitted for each transient-failure retry and each give-up of an extractor call, on every extractor backend (#1015, [ADR-1015](adr/1015-shared-transient-retry-for-extractor-backends.md); policy: `LCG_EXTRACTION_RETRIES`, `LCG_EXTRACTION_RETRY_MAX_BACKOFF_MS`). A retry that then succeeds is invisible to the caller, so this is how an operator sees that a backend is throttling or the network is unreliable, and whether to lower `LCG_EXTRACTION_CONCURRENCY` / `LCG_CONSOLIDATION_CONCURRENCY`. A call that fails with a non-retryable error emits nothing.

| Field | Type | Description |
|-------|------|-------------|
| `call` | string | `"extract_entities"`, `"extract_edges"`, `"consolidate_summary"`, `"judge_duplicates"`, `"classify_entities"` or `"classify_relations"` |
| `backend` | string | `"anthropic"`, `"oai_http"` or `"oai_uds"` |
| `reason` | string | `"rate_limited"` (HTTP 429, 503, or 529 on Anthropic) or `"transport"` (no HTTP response arrived) |
| `status` | u16 \| null | The HTTP status for `rate_limited`; `null` for `transport` |
| `outcome` | string | `"retry"` (a wait then another attempt) or `"give_up"` (the retry or wait budget is spent; the call fails) |
| `attempt` | u32 | For `retry`, the number of the retry about to be made (1-based); for `give_up`, the number of retries already made |
| `delay_ms` | u64 | For `retry`, the wait before the next attempt (including any `Retry-After`); `0` for `give_up` |

Example:
```json
{"type":"llm_retry","ts_ms":1716100000004,"call":"extract_entities","backend":"oai_http","reason":"rate_limited","status":429,"outcome":"retry","attempt":1,"delay_ms":1180}
```

### `extraction_truncated`

Emitted when an entity or edge extraction call stops on the output-token limit (`stop_reason: "max_tokens"` on Anthropic, `finish_reason: "length"` on the OpenAI-compatible path) and triggers a budget-doubling retry; both `AnthropicExtractor` and `OaiExtractor` emit it. Emitted once per affected call, after the retry resolves (either with success or with a second budget overflow), or straight away with `retry_succeeded: false` when the budget cannot be raised further. If `retry_succeeded` is `false`, the chunk was lost and an error was returned to the caller.

| Field | Type | Description |
|-------|------|-------------|
| `ts_ms` | integer | Unix timestamp in milliseconds |
| `model` | string | Model identifier that triggered the overflow |
| `chunk_len_bytes` | integer | Length of the episode body chunk in bytes |
| `initial_max_tokens` | integer | The `max_tokens` value used for the first (overflowing) attempt |
| `retry_succeeded` | bool | `true` if the doubled-budget retry produced a valid result; `false` if the retry also overflowed or could not be made |
| `chunk_key` | string or null | The episode name (production) or corpus chunk title (`lcg-eval`), or `null` |

Example:
```json
{"type":"extraction_truncated","ts_ms":1716100000050,"model":"claude-sonnet-4-6","chunk_len_bytes":12480,"initial_max_tokens":8192,"retry_succeeded":true,"chunk_key":"notes-0001"}
```

### `llm_fallback`

Emitted when the primary LLM is unavailable and extraction falls back to the secondary model
configured via `LCG_EXTRACTION_LLM`'s `primary:fallback` form.

| Field | Type | Description |
|-------|------|-------------|
| `role` | string | Which LLM use-case triggered the fallback |
| `primary_model` | string | Model that failed |
| `fallback_model` | string | Model being used instead |
| `error_reason` | string | Reason the primary model was unavailable (e.g. `"rate_limit_exceeded"`) |

Example:
```json
{"type":"llm_fallback","ts_ms":1716100000002,"role":"extraction","primary_model":"claude-sonnet-4-6","fallback_model":"claude-haiku-4-5-20251001","error_reason":"rate_limit_exceeded"}
```

### `wal_append`

Intended to be emitted after each WAL entry is written. **Not currently emitted**: the event type is defined, but the WAL writer does not emit it, so only tests construct it.

| Field | Type | Description |
|-------|------|-------------|
| `duration_us` | u64 | Time to append the WAL entry, in microseconds |
| `bytes` | integer | Size of the appended WAL entry in bytes |

Example:
```json
{"type":"wal_append","ts_ms":1716100000003,"duration_us":180,"bytes":1024}
```

### `service_state`

Emitted when the daemon changes operational state: on degraded startup, after successful recovery, and during graceful shutdown.

| Field | Type | Description |
|-------|------|-------------|
| `state` | string | One of `"degraded"`, `"healthy"`, `"shutting_down"`, or `"stopped"` |
| `reason` | string or absent | Machine-readable reason code (e.g. `"lbug_wal_corrupt"`). Present when `state = "degraded"`, and as `"startup_auto_recovery"` on the `"healthy"` event that follows a successful automatic recovery at startup. |
| `detail` | JSON value or absent | Structured detail. When `state = "degraded"`, a string carrying the error. When `state = "stopped"`, `{"drained": N, "cancelled": M}`: the connection tasks drained at shutdown and the in-flight ingests the shutdown cancelled ([ADR-0013](adr/0013-cancellation-token-shutdown.md)). |

Degraded example (emitted at startup when lbug WAL is corrupt):
```json
{"type":"service_state","ts_ms":1716523200000,"state":"degraded","reason":"lbug_wal_corrupt","detail":"database error: Lbug(Runtime exception: Corrupted wal file. Read out invalid WAL record type.)"}
```

Healthy example (emitted after successful `knowledge_recover`):
```json
{"type":"service_state","ts_ms":1716523260000,"state":"healthy"}
```

Shutting-down example (emitted at the start of graceful shutdown, before in-flight tasks are drained):
```json
{"type":"service_state","ts_ms":1716523270000,"state":"shutting_down"}
```

Stopped example (emitted immediately before `exit(0)`, after initiating the WAL checkpoint; if the shutdown timeout, `LCG_SHUTDOWN_TIMEOUT_MS`, was exceeded, in-flight tasks were aborted and the checkpoint is best-effort):
```json
{"type":"service_state","ts_ms":1716523271000,"state":"stopped","detail":{"drained":2,"cancelled":0}}
```

The renderer uses this event to update the recovery UI state without polling `knowledge_status`. On every clean exit, the telemetry stream ends with `"shutting_down"` → `"stopped"`.

### `wal_replay_complete`

Emitted once when WAL replay finishes — at startup, after `knowledge_rebuild_from_wal`, and at the end
of autonomous recovery.

| Field | Type | Description |
|-------|------|-------------|
| `mutations_replayed` | u64 | WAL mutations successfully applied |
| `unrecognised_lines` | u64 | Lines whose shape matched no known mutation template |
| `failed_lines` | u64 | Lines that parsed but whose statement failed to execute |
| `unparseable_lines` | u64 | Lines that were not valid JSON |
| `legacy_skipped_lines` | u64 | Lines skipped as a superseded legacy format |
| `duration_ms` | u64 | Total replay wall-clock time in milliseconds |

A nonzero `failed_lines`, `unrecognised_lines`, or `unparseable_lines` means the rebuilt graph is
not a faithful reconstruction of the WAL — each counts a line whose content did not make it into
the graph, whether it failed to execute, matched no known template, or was not valid JSON. Use
`LCG_REPLAY_FAILURE_SAMPLES` to surface examples. `legacy_skipped_lines` is the one counter that
does not indicate loss: those lines are a superseded format that is intentionally not replayed.

Example:
```json
{"type":"wal_replay_complete","ts_ms":1716100000004,"mutations_replayed":1284,"unrecognised_lines":0,"failed_lines":0,"unparseable_lines":0,"legacy_skipped_lines":0,"duration_ms":380}
```

### `structured_output_parse`

Emitted by both `AnthropicExtractor` and `OaiExtractor` for every entity/edge extraction response
(the Anthropic path has emitted it since #342), recording whether the model's structured output was
usable as-is.

| Field | Type | Description |
|-------|------|-------------|
| `model` | string | Model that produced the response |
| `call_type` | string | `"entities"` or `"edges"` |
| `outcome` | string | `"clean"` (valid JSON as returned), `"recovered"` (needed fence/prefix stripping; OpenAI-compatible path only, since Anthropic tool-use responses are never fence-wrapped), `"salvaged"` (parsed, but one or more items were dropped by per-item salvage; takes precedence over `"recovered"`), `"malformed"` (not valid JSON at all), or `"schema_invalid"` (valid JSON that failed schema/field validation on a genuinely required field, [ADR-0314](adr/0314-missing-summary-salvage-and-schema-invalid-classification.md)) |

A high `"recovered"`, `"salvaged"` or `"malformed"` rate is the main signal that a local model is a
poor fit for extraction. A string-encoded array that was repaired is reported separately, by
[`structured_output_repair`](#structured_output_repair).

Example:
```json
{"type":"structured_output_parse","ts_ms":1716100000060,"model":"qwen3.6-27b","call_type":"edges","outcome":"recovered"}
```

### `structured_output_repair`

Emitted *in addition to* the normal `structured_output_parse` event (#1056) when a recoverable
defect in the model's output was repaired before parsing. Today the only repair is
`"decoded_string_array"`: some Claude models occasionally return a nested array tool parameter as
a JSON-encoded string (`{"entities": "[{\"name\": …}]"}`) instead of a real array. The extractor
decodes that string once, and only if it holds a JSON array; the items then go through the normal
per-item salvage. Any other string (an object, invalid JSON, a non-array value, a double-encoded
string) is not repaired and still fails as `"schema_invalid"`.

It is a separate event rather than an `outcome` value so the repair is never hidden by `"salvaged"`
or `"recovered"`: a response that was both fence-recovered or salvaged *and* string-array decoded
reports both. A repaired response is a success, so it is never retried and writes no
`extraction_failure` record.

| Field | Type | Description |
|-------|------|-------------|
| `model` | string | Model that produced the response |
| `call_type` | string | `"entities"` or `"edges"` |
| `repair` | string | `"decoded_string_array"` |

The `lcg-eval` report counts these as `structured_output.decoded_string_array`.

Example:
```json
{"type":"structured_output_repair","ts_ms":1716100000061,"model":"claude-haiku-5-5","call_type":"entities","repair":"decoded_string_array"}
```

### `entities_missing_summary`

Emitted by `OaiExtractor::do_extract_entities` on every successful entity-extraction parse that
produced at least one entity — OAI-only; the Anthropic path's tool-use schema doesn't need this
signal and never emits it. Its `tool_use` schema requires the `summary` key to be present but not
non-empty, so a model can satisfy the schema while still returning entities with no summary text.
This event surfaces that missing-summary rate as its own signal, separate from the pass/fail
classification in `structured_output_parse`/`extraction_failure`: an empty summary is a degraded
entity, not a failed extraction. See [ADR-0314](adr/0314-missing-summary-salvage-and-schema-invalid-classification.md).

| Field | Type | Description |
|-------|------|-------------|
| `model` | string | Model that produced the response |
| `chunk_key` | string or null | The episode name (production) or corpus chunk title (`lcg-eval`), or `null` |
| `entities_extracted` | usize | Total entities parsed from this chunk |
| `missing_summary` | usize | Count of those entities whose `summary` is empty — absent, explicit `null`, and explicit `""` in the source JSON are all indistinguishable after parsing and all count here |

Example:
```json
{"type":"entities_missing_summary","ts_ms":1716100000058,"model":"qwen3.6-27b","chunk_key":"notes-0001","entities_extracted":6,"missing_summary":1}
```

### `extraction_failure`

Emitted at all three extraction-call failure sites (HTTP error, budget exhaustion that persists
after one retry, or a malformed/unparseable response) from inside `AnthropicExtractor` /
`OaiExtractor`. This is the heavier, complete-body sibling of `extraction_truncated` and
`structured_output_parse` — it carries the full raw response body for forensics, where those two
stay lightweight counting-only events. It is consumed only by the sidecar-writing
`ExtractionFailureSink` (see the [failure-record sidecar](testing-and-evaluation.md#failure-record-sidecar)),
not by the counting sink `ipc_call`/`token_usage` use.

| Field | Type | Description |
|-------|------|-------------|
| `model` | string | The model name in force for the failing call |
| `call_type` | string | `"entities"` or `"edges"` |
| `chunk_key` | string or null | The episode name (production) or corpus chunk title (`lcg-eval`), or `null` |
| `classification` | string | `"http_error"`, `"truncation"`, `"malformed"` (content that never parsed as JSON at all), or `"schema_invalid"` (valid JSON that failed schema/field validation, [ADR-0314](adr/0314-missing-summary-salvage-and-schema-invalid-classification.md)) |
| `raw_body` | string | The complete raw response body — never truncated to a prefix. A UTF-8 decoding failure is stored lossily rather than dropping the record. May echo back source-text content from the failing call; apply the same review-before-sharing care as [LLM cassettes](testing-and-evaluation.md#recordreplay-cassettes). |
| `finish_reason` | string or null | The provider's stop/finish reason, or `null` for an HTTP-level failure |
| `completion_tokens` | u64 or null | Output token count, or `null` if unavailable |
| `max_tokens` | u32 | The `max_tokens` value in force for the failing call |
| `entities_extracted` | usize or null | Entities already extracted for this chunk before an edge-call failure discarded them from the caller's return value. `Some(count)` only at `call_type: "edges"` failure sites; `None` at `call_type: "entities"` sites, where there is nothing to report yet. |

Example:
```json
{"type":"extraction_failure","ts_ms":1716100000055,"model":"qwen3.6-27b","call_type":"edges","chunk_key":"notes-0001","classification":"truncation","raw_body":"{\"choices\":[{\"message\":{\"content\":\"[{\\\"predicate\\\"...\"}}]}","finish_reason":"length","completion_tokens":8192,"max_tokens":8192,"entities_extracted":4}
```

See [ADR-0306](adr/0306-extraction-failure-sidecar-and-truncation-visibility.md) for the design
rationale, and [Testing & Evaluation](testing-and-evaluation.md#failure-record-sidecar) for the
on-disk sidecar file this event's consumer writes.

### `wal_rotated`

Emitted when the WAL rolls over to a new file.

| Field | Type | Description |
|-------|------|-------------|
| `from_file_seq` | u32 | Sequence number of the file just closed |
| `to_file_seq` | u32 | Sequence number of the file now being written |
| `closed_bytes` | u64 | Size of the closed file in bytes |
| `closed_events` | u64 | Number of events in the closed file |

Example:
```json
{"type":"wal_rotated","ts_ms":1716100000070,"from_file_seq":3,"to_file_seq":4,"closed_bytes":8388608,"closed_events":15220}
```

### `workspace_migration`

Emitted at each phase of a workspace layout migration.

| Field | Type | Description |
|-------|------|-------------|
| `phase` | string | Migration phase reached |
| `detail` | JSON value or absent | Structured phase detail |

Example:
```json
{"type":"workspace_migration","ts_ms":1716100000080,"phase":"complete"}
```

### `wal_auto_recovery`

Emitted at each phase of autonomous WAL-corruption self-recovery — the observability for the
self-healing path described in [Operations](operations.md). Every field except `phase` is optional
and present only where the phase produces it.

| Field | Type | Description |
|-------|------|-------------|
| `phase` | string | One of `"corruption_detected"`, `"checkpoint_drop_complete"`, `"cursor_derived"`, `"replay_complete"`, `"index_build_complete"`, `"recovery_complete"`, `"fallback_triggered"`, `"files_set_aside"` |
| `from_seq` | u64 or absent | WAL sequence the replay resumed from |
| `cursor_reason` | string or absent | How the resume cursor was derived: `"applied_position"` (the position the database records), `"generation_mismatch"` (that position belongs to another WAL generation, so nothing is replayed), else `"uuid_match"`, `"no_episodes"` or `"uuid_not_found"` (the last episode) |
| `mutations_replayed` | u64 or absent | Mutations applied during recovery replay |
| `elapsed_ms` | u64 or absent | Wall-clock time for the phase |
| `fallback_reason` | string or absent | Why the database could not be reopened and is being rebuilt, on `"fallback_triggered"` |

A stream ending in `"recovery_complete"` means the service healed itself. `"fallback_triggered"`
means it moved on to a full rebuild from the WAL; if no `"recovery_complete"` follows, it needs
manual intervention.

`"files_set_aside"` (issue #1088) is emitted whenever a database file or log is moved aside instead
of deleted, including by `knowledge_recover`. It carries no paths: the service's log line says what
was moved and where.

Example:
```json
{"type":"wal_auto_recovery","ts_ms":1716100000090,"phase":"replay_complete","from_seq":7,"mutations_replayed":412,"elapsed_ms":1830}
```

### `chunk_text_oversized`

Emitted by `knowledge_process_chunk` when `chunk_text`'s character count exceeds the advisory
threshold (default `8000`, overridable via `LCG_CHUNK_TEXT_ADVISORY_MAX_CHARS` — see
[Configuration](configuration.md)). A lightweight, counting-only event mirroring
`extraction_truncated`'s shape, so oversized ingestion is visible in aggregate across a telemetry
stream, not just in the single call's response `warning` field. Ingestion itself is unaffected —
no truncation or splitting, and no rejection below the hard `LCG_CHUNK_TEXT_MAX_BYTES` cap (a chunk over it is refused and emits no event) — this event is purely observational, and fires on every
oversized call, including repeated resubmissions of the same `chunk_id`.

**The threshold and this event's `chunk_text_chars` field are measured in characters, not
bytes.**

| Field | Type | Description |
|-------|------|-------------|
| `ts_ms` | integer | Unix timestamp in milliseconds |
| `chunk_id` | string | The oversized call's `chunk_id` |
| `source_file` | string | The oversized call's `source_file` |
| `chunk_text_chars` | integer | Character count of `chunk_text` (not bytes) |
| `threshold_chars` | integer | The advisory threshold in effect for this call |

Example:
```json
{"type":"chunk_text_oversized","ts_ms":1716100000095,"chunk_id":"page-042","source_file":"webbrain/page-042.html","chunk_text_chars":21953,"threshold_chars":8000}
```

---

## Sample Output

A complete session ingesting one episode and running one search:

```jsonl
{"type":"ipc_call","ts_ms":1716100000000,"method":"knowledge_build_indices","request_id":1,"duration_ms":12,"success":true}
{"type":"token_usage","ts_ms":1716100000100,"role":"extraction","model":"claude-haiku-4-5-20251001","input_tokens":512,"output_tokens":128,"cache_read_tokens":384,"cache_creation_tokens":0,"estimated_cost_usd":0.000512}
{"type":"ipc_call","ts_ms":1716100000150,"method":"knowledge_add_episode","request_id":2,"duration_ms":320,"success":true}
{"type":"ipc_call","ts_ms":1716100000500,"method":"knowledge_find_entities","request_id":3,"duration_ms":18,"success":true}
```

---

## Pricing Table

Token cost estimates use the compiled-in pricing table at `assets/llm_pricing.json`. To override at runtime without recompiling:

```sh
LIMINIS_LLM_COST_TABLE_PATH=/path/to/my_pricing.json ./liminis-context-graph
```

The JSON schema matches the built-in table:

```json
{
  "claude-haiku-4-5-20251001": {
    "input_per_mtok": 0.80,
    "output_per_mtok": 4.00,
    "cache_read_per_mtok": 0.08,
    "cache_creation_per_mtok": 1.00
  }
}
```

Rates are in USD per million tokens. Models not present in the table produce `"estimated_cost_usd": null`. Cache-read and cache-creation tokens are priced at their own rates.

The built-in table includes `claude-haiku-5-5` (input $0.10, output $0.50, cache read $0.01, 5-minute cache write $0.125 per MTok). Anthropic prices Haiku 5.5 by prompt length, and the table is flat, so it carries only the rates for prompts up to 100,000 tokens. A request whose prompt is over 100,000 tokens (counting cache reads and writes) is billed at 5x those rates and is under-estimated here; extraction prompts are normally far below that. Lookup is an exact match on the model string.

---

## Environment Variables

Two variables affect telemetry, both described in
[Configuration](configuration.md#environment-variables): `LIMINIS_LLM_COST_TABLE_PATH` (the
pricing-table override above) and `LCG_SHUTDOWN_TIMEOUT_MS`, the shutdown grace period (default
5000 ms) after which in-flight tasks are aborted and the `stopped` event is emitted.
`LIMINIS_TELEMETRY_SOCKET` is not implemented (see [Transport](#transport)).
