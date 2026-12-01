### Upgrading

- **Minor release: this adds a storage migration (#959, [ADR-0959](docs/adr/0959-entity-aliases.md)).** The first start adds a nullable `Entity.aliases` column with the existing probe-then-`ALTER` step. There is no backfill and no operator action: a 0.21.x database opens as it is, every entity reads `aliases: []`, and a WAL written by 0.21.x replays unchanged. lbug stays 0.21.2 and `PROTOCOL_VERSION` stays 1. A graph that never gets an alias writes the same WAL statements as before.
- **Rolling back after aliases exist is unsupported.** A WAL or a `knowledge_dump_wal` that records an alias names the new column, so an older binary cannot rebuild from it: the statement fails to prepare and batched replay drops every row that shares it. Rebuilding from a WAL that predates the aliases is safe. Raw-socket clients are not affected: nothing is removed or retyped.

### Added

- **Entity aliases (#959, [ADR-0959](docs/adr/0959-entity-aliases.md); part B of #952).** An entity now carries `aliases`, the alternative names it answers to. Two things record them: `knowledge_merge_entities` and `same_as` corrections record the merged-away name and any aliases it held on the survivor, and `knowledge_assert_entity` accepts an optional `aliases` array (added to the existing set, never replacing it). A short-name merge (#958) records no alias: aliases match group-wide and persist, and a first name is too weak an identifier for that (#972). The exact-match step of entity resolution also matches aliases, case-insensitively, within the same group and entity kind. Exactly one holder: the name resolves to it. Several holders: nothing merges and the case is counted as `alias_ambiguous`. A primary-name match keeps precedence.
- **A merged-away name resolves to its survivor.** Extracting the name of an entity that was merged into another now resolves to the live survivor instead of landing on the merged tombstone and re-creating the duplicate. This also applies to merges made before this release, and follows chains (B into A, A into C).
- **Feature string `entity_aliases` (#959).** Advertised by `knowledge_capabilities`.

### Response schemas

- **Entity reads gain `aliases` (#959).** An additive array of strings (`[]` when none) on every entity result: `knowledge_get_nodes_by_group`, `knowledge_resolve_entity`, `knowledge_find_entities`, `knowledge_list_entities` (also selectable in `fields`) and `knowledge_get_entity_neighbors`. Not BREAKING: nothing is removed or retyped.
- **`knowledge_process_chunk` `dedup_paths` gains `alias` and `alias_ambiguous` (#959).** Two additive integer fields, always present, `0` for a graph with no aliases. Not BREAKING for raw-socket clients.
- **`knowledge_assert_entity` accepts `aliases` (#959).** An optional array of strings, declared in the params schema and the MCP tool.

### Documentation

- `docs/ipc-mcp-reference.md` documents entity aliases (recording, resolution, upgrade and downgrade), the `aliases` input and read field, the counters and the feature string; `docs/ontology.md`, `docs/integrator-guide.md` and `docs/operations.md` cover the host workflow and the migration.
