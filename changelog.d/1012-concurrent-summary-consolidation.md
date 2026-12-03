### Changed

- **Summary consolidation runs for up to N entities at once within a unit, with the same graph
  (#1012).** When a unit merges extracted entities into several existing entities, their summary
  consolidations (ADR-0651) now overlap, up to N = `LCG_CONSOLIDATION_CONCURRENCY` (default `4`,
  clamped to `1`–`32`, read per request; an unparseable value warns and uses the default). The
  consolidations for any one entity still run one at a time in decision order, each on the
  previous result, so every consolidation request and every summary is the one a serial run
  produces, and recorded cassettes replay with no misses and no re-recording. `1` reproduces the
  old call order and timing. Applies to `knowledge_process_chunk`, `knowledge_add_episode`,
  document units and `knowledge_process_batch` items. Units still resolve and commit one at a time
  in order (ADR-1006). A backend can now see up to `LCG_EXTRACTION_CONCURRENCY` +
  `LCG_CONSOLIDATION_CONCURRENCY` calls at once (8 at the defaults); lower either for a tight
  backend. See [ADR-1012](docs/adr/1012-concurrent-consolidation-of-distinct-entities.md).
  No client action is needed and nothing is breaking.

### Response schemas

- `contract/knowledge_status.schema.json` gains the top-level integer `consolidation_concurrency`
  (1–32) in every status shape: the effective `LCG_CONSOLIDATION_CONCURRENCY` (#1012). Additive;
  raw-socket clients (the Liminis app's `graphiti_service.py`) can ignore it. Not breaking.
