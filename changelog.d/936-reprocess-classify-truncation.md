### Fixed

- **`knowledge_reprocess_entity_types` / `knowledge_reprocess_relation_types` no longer lose the whole run when one classification batch is cut off (#936).** A batch truncated by the output-token limit used to abort the call and discard every batch already classified. The classify token limit now scales with batch size (a full 50-item entity batch asks for more than the old fixed 512), a cut-off response is retried once with a larger limit (never above `LCG_EXTRACTION_MAX_TOKENS_CEILING`), and a batch that still fails is left unchanged while the run continues. Successful batches are applied (or reported in the dry-run plan) regardless of later failures. A cut-off classify batch no longer trips the permanent primary-to-fallback model switch.

### Response schemas

- **`failed_batches` and `failed_count` added to both reprocess responses (#936).** Additive integers, present (and `0`) on every success-shaped dry-run and apply response, including the empty-scope ones; clients that ignore unknown keys (the Liminis app) are unaffected. `success: false` is now returned only when every batch fails; a partially failed run returns `success: true` with non-zero counts. Items in failed batches are excluded from `reclassified_count`, `would_reclassify_count` and `unchanged_count`. Raw-socket clients can detect this behaviour through the new `reprocess_partial_failure` feature string in `knowledge_capabilities`; since `success: true` can now mean a partial run, clients that need a complete run should check `failed_count == 0`. Not BREAKING.

### Changed

- **Classification token-usage records carry role `classify` instead of `extraction` (#936),** so reprocess cost can be separated from ingest cost.
