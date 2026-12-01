### Added

- **`knowledge_process_document` reports the per-extraction counters, summed (#976).** The result now carries every integer counter `knowledge_process_chunk` reports (`edges_dropped_unresolvable`, `edges_dropped_self_loop`, `edges_reclassified_unclassified`, `edges_swapped`, `edges_signature_mismatch`, `edges_literal_object`, `edges_literal_repointed`, `edges_literal_misattached`, `edges_group_collapsed`, `edges_group_flagged`, `edges_suspected_misattachment`, `entities_reclassified_unclassified`, `entities_dropped_malformed`, `entities_dropped_source_id`, `edges_dropped_malformed`) and a `dedup_paths` object with the same keys, each summed over the units the call extracted, so a document-mode host can see the 0.22.0 literal re-point, group collapse and short-name/alias fixes working. Unchanged chunks are not extracted and contribute nothing; a `status: unchanged` resubmission reports every counter as `0`. The sum is defined once on the counter types, so a counter added to `dedup_paths` later is summed with no change to document ingest (the published schema and docs still need the new key; a test enforces it). No storage migration and no feature string (the fields are self-describing).

### Response schemas

- **`knowledge_process_document` result gains the extraction counters and `dedup_paths` (#976).** Sixteen additive, always-present fields with the same names and shapes as on `knowledge_process_chunk` (top-level integers; `dedup_paths` an object of integers). Not BREAKING for raw-socket clients: nothing is removed or retyped, and clients that ignore unknown keys are unaffected.

### Documentation

- `docs/ipc-mcp-reference.md` and the `knowledge_process_document` MCP tool description list the new fields.
