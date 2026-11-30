# ADR-0936: Classification Truncation Recovery and Per-Batch Failure Isolation

**Status**: Accepted
**Date**: 2026-11-30
**Issue**: #936

## Context

`knowledge_reprocess_entity_types` and `knowledge_reprocess_relation_types` classify in batches of 50
with a fixed `max_tokens` (512 entities, 1024 relations). A cut-off response failed to parse and the
handler returned `success: false` on the first batch error, discarding every batch already classified
(observed: ~57 good batches and ~$0.30 lost on a ~3,000-entity run).

## Decision

1. **Scaled limit.** `token_budget::classify_max_tokens(n, baseline) = min(max(baseline, 64 + 16n),
   ceiling)`. A 50-item entity batch asks for 864 tokens. The ceiling is `resolve_max_tokens_ceiling()`
   and is never exceeded.
2. **Recover inside the provider impl.** Each of the four `do_classify_*` implementations checks the
   stop reason (`stop_reason == "max_tokens"` / `finish_reason == "length"`) before parsing and retries
   once with `next_retry_max_tokens`. If the retry is also cut off, or the limit is already at the
   ceiling, it returns the new `Error::ClassifyTruncated`. The `Extractor` trait, cassette wrappers
   and ~20 test stubs are unchanged; cassette keys exclude `max_tokens`, so recordings stay valid.
   Retry, not split: it reuses the extraction retry's bounded semantics and needs no
   re-alignment logic. Providers that omit the stop reason still surface a parse error, which the
   handler treats as a failed batch.
3. **`LlmRouter` does not latch on `ClassifyTruncated`.** Truncation is a property of the batch, not
   of the primary model. Latching would silently demote all later extraction to the fallback for the
   process lifetime. Every other classify error keeps today's latch-and-fallback behaviour.
4. **Per-batch failure isolation in the handlers.** Any batch `Err` fails that batch only. Phase B
   keeps one slot per item as `Option<String>`; `None` means failed. Failed items are skipped
   (no plan entry, no write, not "unchanged") and counted in `failed_count` / `failed_batches`.
   **Relations must not use `""` for failed items**: ADR-0037 makes `""` abstention, which writes
   `UNCLASSIFIED`, so it would overwrite exactly the edges that must be left alone. Only when every
   batch fails does the call return `success: false`.
5. **Role `classify`** on classification token-usage records (the router's `classification` /
   `relation_classification` strings are a separate fallback-telemetry channel).

## Consequences

- A cut-off batch costs at most two calls. A persistently unavailable provider makes a run walk every
  batch before reporting all-batches-failed; an early exit was deliberately left out of scope.
- Truncation that still parses (a response ending exactly on `]` from a provider that reports no stop
  reason) remains undetected and is padded by the existing `resize`.
- The IPC layer still logs these calls as successful when the payload says `success: false`
  (out of scope).
