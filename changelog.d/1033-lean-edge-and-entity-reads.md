### Upgrading

- **BREAKING for raw-socket and MCP clients (#1033): edge reads no longer return endpoint mentions
  by default, and entity mention lists are capped.** A client that reads
  `edge["episode_uuids"]` / `edge["source_descriptions"]`, or expects a complete `episode_uuids` on
  an entity, must change. To get the old edge shape pass
  `include: ["endpoint_mentions"]` on `knowledge_get_entity_neighbors`,
  `knowledge_list_relationships`, `knowledge_find_relationships`, `knowledge_get_edges_by_group`
  or `knowledge_get_edges_by_uuids`. To get (up to) the old entity lists pass
  `mentions_limit: 500` (the maximum); to read every mention page `knowledge_get_episodes` with
  `entity_uuid`. Detect the new behaviour with the `lean_reads` feature string in
  `knowledge_capabilities`. The edge's own provenance (`episodes`,
  `episode_source_descriptions`, `belief`) is unchanged.

### Changed

- **Lean edge and entity reads (#1033, implements #1022).** A `knowledge_get_entity_neighbors`
  reply with `num_results: 150` on a hub entity was 7-50 MB because every edge repeated both
  endpoints' mention lists; it is now a few kilobytes per edge.
  - Edge reads omit `episode_uuids` and `source_descriptions` unless `include:
    ["endpoint_mentions"]` is given. On `knowledge_find_relationships`,
    `knowledge_get_edges_by_group` and `knowledge_get_edges_by_uuids` they were always `[]`, so the
    include returns `[]` there. `knowledge_walk` edges never carried them and are unchanged.
  - Entity reads (`knowledge_get_entity_neighbors` nodes, `knowledge_list_entities`,
    `knowledge_get_entities_by_source`) return at most 20 mentions, newest first (the order was
    previously unspecified), plus `mention_count` and, when cut, `mentions_truncated: true`.
    `knowledge_find_entities` with `include_episodes` keeps its existing default of 50 live
    episodes (`episodes_truncated`, ADR-0857) and also reports `mention_count` and
    `mentions_truncated`. `mentions_limit` raises or lowers the cap on every entity read, up to 500.

### Added

- **`fields` projection on the edge reads, `knowledge_walk` and the entity reads (#1033).**
  Only the named keys are returned. Naming `episode_uuids` or `source_descriptions` on an edge
  without `include: ["endpoint_mentions"]` is an invalid-params error. `knowledge_get_entity_neighbors`
  takes `fields` for edges and `node_fields` for nodes.
- **`entity_uuid` filter on `knowledge_get_episodes` (#1033).** Pages every episode that mentions an
  entity, newest first, with `cursor` and `fields`.
- **`lean_reads` feature string (#1033).** Listed by `knowledge_capabilities`.

### Response schemas

- **Result schemas for the edge and entity reads (#1033).** `episode_uuids` and `source_descriptions`
  on `GraphEdge` / `RelationshipEdge` are optional; entities gain optional `mention_count` and
  `mentions_truncated`; every affected method's params schema gains `include`, `fields`,
  `node_fields`, `mentions_limit` or `entity_uuid` as listed above.
