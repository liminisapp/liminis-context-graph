### Response schemas

- **Params, result and progress-frame schemas for every method (#937).** `contract/` and each release now
  carry a JSON Schema (draft-07) for the `params` and the `result` of **every** method in the dispatch
  table (before: results for seven), and for the `{"type":"progress",...}` frames of the nine methods that
  stream (`knowledge_process_chunk`, `knowledge_process_document`, `knowledge_rebuild_from_wal`,
  `knowledge_reprocess_entity_types`, `knowledge_canonicalize_relations`,
  `knowledge_backfill_relation_types`, `knowledge_reembed_missing`,
  `knowledge_backfill_summary_embeddings`, `knowledge_reprocess_relation_types`). A test fails when a
  dispatched method lacks one. Files: `<method>.schema.json` (results, unchanged names),
  `<method>.params.schema.json`, `<method>.progress.schema.json`.
  - **Release manifests.** `contract-manifest.json` is unchanged: result schemas only, one entry per
    method, no `kind`. A new `contract-manifest-v2.json` lists the result, params and progress schemas, each
    entry tagged with its `kind` (`method` repeats across kinds there).
  - **`warnings` on every result.** Every result schema now declares an optional `warnings` array of strings
    (additive).
  - **Formats are documented.** `source_description` is `<source_file>:<chunk_id>` for chunk writes
    (free-form for `knowledge_add_episode`); each timestamp field states whether it is zone-less
    (`YYYY-MM-DD HH:MM:SS`, UTC) or RFC 3339 with an offset, with a pattern where real values were verified.
    Nothing on the wire changed. Affected clients: any raw-socket or MCP client that reads these schemas
    (Liminis Notes).

### Added

- **Unknown params are reported instead of silently dropped (#937).** A request key a method does not read
  (for example `offset` where lcg reads `cursor`, `group_ids` on `knowledge_reprocess_entity_types`, or
  `corrections_file`) is named in the result's `warnings` array and the call otherwise proceeds exactly as
  before; a request with only known keys gets a byte-identical response. Send `"_strict": true` to have such a
  request rejected with JSON-RPC `-32602` (`data.reason: "unknown_params"`) before any side effect. Affected
  clients: any raw-socket client or MCP client that sends extra keys will now see `warnings` entries (an
  additive field). `_strict` is advertised on every MCP tool.

- **Feature strings (#937).** `knowledge_capabilities` advertises `unknown_params_warnings` (unknown params
  reported in `warnings`), `strict_params` (`"_strict": true` rejects them with `-32602`) and
  `unknown_method_degraded` (an unknown method answers `Method not found` in degraded mode too).

### Fixed

- **An unknown method is `Method not found` even in degraded mode (#937).** The existence check now runs
  before the degraded-mode guard, so a method lcg does not have no longer answers `DbUnavailable` (`-32001`)
  while the database is down. The code of the unknown-method error is unchanged (`-32000`); existing methods
  keep their degraded behaviour. Affected clients: raw-socket clients that treated `-32001` for any method as
  "retry later" will now get a hard `Method not found` for a method that does not exist.
