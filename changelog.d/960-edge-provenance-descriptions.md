### Added

- **`episode_source_descriptions` on edges, and `episodes` on two edge reads (#960).** `knowledge_list_relationships` and `knowledge_get_entity_neighbors` now return, on every edge that has a producing episode, `episodes` (the episodes that produced the edge, #705) and `episode_source_descriptions`, index-aligned with it. An episode that no longer exists, or has no description, gives `""`. Both keys are omitted for a direct assertion or a legacy row with no producing episode. Only the producing episodes are looked up. Additive patch: `episode_uuids` and `source_descriptions` keep their values and meaning (episodes mentioning either endpoint, not provenance).
- **Feature string `edge_provenance_descriptions` (#960).** Advertised by `knowledge_capabilities`.

### Response schemas

- **Edges in `knowledge_list_relationships` and `knowledge_get_entity_neighbors` carry `episodes` and `episode_source_descriptions` (#960).** Two optional array fields on the shared edge schema (`GraphEdge`), regenerated into `contract/`. Not BREAKING for raw-socket clients such as the Liminis app (`graphiti_service.py`): nothing is removed or retyped, and a client that ignores unknown keys is unaffected.

### Documentation

- `docs/ipc-mcp-reference.md` opens a new "Edge fields: provenance vs endpoint mentions" section with a table mapping `episodes` / `episode_source_descriptions` to provenance and `episode_uuids` / `source_descriptions` to endpoint mentions. The `episodes` and `episode_uuids` schema descriptions and the two MCP tool descriptions say the same.
