### Added

- **`knowledge_entity_context`: one LLM-free read of an entity's excerpts, facts and neighbours (#1041, implements #841).**
  A read-scope method and MCP tool that replaces the multi-call recipe clients used for caller-side
  synthesis (`knowledge_find_entities`, a scan of recent episodes, substring-matching the entity's
  name against their text, and a `knowledge_get_entity_neighbors` call per seed). Give `entity_uuid`,
  or `name` plus an optional `kind` (resolved exactly as `knowledge_resolve_entity`; an unresolved
  name is `found: false`). The reply holds the entity with capped mentions; `excerpts`, the newest
  live episodes that stored-`MENTIONS` the entity (never text-matched), each with a bounded `text`
  passage; `facts`, the entity's top edges ranked believed, then `corroboration`, then newest, with
  their own provenance and `belief` and no endpoint mentions; and `neighbors`, the distinct entities
  at the other end of those facts with the `relation_types` that link them. `max_excerpts`
  (10), `max_facts` (20), `max_neighbors` (20) and `excerpt_chars` (400) bound it; every list has
  `counts` (`total`, `returned`, `truncated`) and a cut list a `next` hint naming the paged read
  that continues it. The reply fits `LCG_RESPONSE_MAX_BYTES` by cutting lists at item boundaries,
  never failing. A fixed number of read queries per call, independent of the entity's mention
  count. Additive: no existing method, storage, WAL or migration changes, and no LLM call
  (ADR-0820). Detect it with the `entity_context` feature string in `knowledge_capabilities`.
  Raw-socket clients (the liminis Electron app's `graphiti_service.py`) are unaffected; MCP clients
  gain one read-scope tool (62 in total).

### Response schemas

- **New `contract/knowledge_entity_context.schema.json` and
  `contract/params/knowledge_entity_context.params.schema.json` (#1041).**

### Documentation

- **`docs/ipc-mcp-reference.md`** documents the method, its params, ranking, excerpt rule and size
  behaviour; **`docs/integrator-guide.md`** replaces the multi-call caller-side synthesis recipe with
  this call.
