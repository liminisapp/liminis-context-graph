### Upgrade notes

- **Read replies are now capped at `LCG_RESPONSE_MAX_BYTES` (#1034, implements #1023).** This is the
  one behavioural change for existing callers, and it is not **BREAKING** for any client whose
  replies stay under the 16 MiB default. A pageable read whose reply would pass the ceiling is now
  cut at an item boundary and returned with `truncated: true` and a `next_cursor`, instead of being
  emitted whole; a read that cannot be paged fails with JSON-RPC `-32007`
  (`error.data.reason: "response_too_large"`) and the oversized line is never written. Raw-socket
  clients, the liminis Electron app (`graphiti_service.py`) and `--mcp-stdio` / `--connect` MCP
  clients that read very large replies (a hub's neighbors, a whole group) must follow `next_cursor`
  or handle the error. A call with no `cursor` whose reply is under the ceiling returns exactly what
  it did before, and unpaged `knowledge_list_relationships` and `knowledge_get_entity_neighbors`
  keep their order. A cut unpaged `knowledge_list_relationships` call continues only through the
  rows its own `num_results` selected. Detect the new behaviour with the `read_paging` feature
  string in `knowledge_capabilities`.
- **`num_results` is now validated on the paged reads (#1034, FR-010).** A value that is zero,
  negative or not an integer is invalid-params (`-32602`, `reason: "invalid_params"`) with or without
  a `cursor`. Before, `knowledge_find_entities`, `knowledge_find_relationships` and
  `knowledge_get_entity_neighbors` read it with a lenient parse (`0` returned an empty page, a
  negative or non-integer value fell back to the default), and `knowledge_list_relationships`
  answered `num_results <= 0` with `-32000`. `knowledge_walk` previously ignored `num_results` and now
  validates it too. Callers that pass such a value must stop; valid positive values behave as before.
  `knowledge_get_edges_by_group` and `knowledge_get_nodes_by_group` are the exception: without a
  `cursor` they still ignore `num_results` and return the whole group, as before.
- **`knowledge_get_edges_by_group` and `knowledge_get_nodes_by_group` now return in a defined order
  (#1034):** `created_at`, then `uuid`. It was previously unspecified.

### Added

- **Cursor paging on seven more reads (#1034).** `knowledge_list_relationships`,
  `knowledge_get_edges_by_group`, `knowledge_get_nodes_by_group`, `knowledge_get_entity_neighbors`,
  `knowledge_walk`, `knowledge_find_relationships` and `knowledge_find_entities` take `cursor`
  (`""` starts) and return `next_cursor` (`null` at the end), in the ADR-0667 shape, with
  `num_results` as the page size (default per read, at most 10,000).
  - List reads order by `created_at` then `uuid` and push the keyset and `LIMIT` into the query.
  - Ranked searches and the walk page one snapshot of the first page's ranking, so a walk yields
    each hit exactly once even while the graph changes.
  - `knowledge_get_entity_neighbors` pages the hub's *edges*, with the nodes each page reaches.
  - A malformed cursor, one from another read, or one replayed with different membership params is
    invalid-params (`-32602`, `reason: "invalid_cursor"`). `knowledge_get_episodes` and
    `knowledge_list_entities` keep their `-32000` cursor errors.
- **Filters on `knowledge_list_relationships` (#1034, absorbs #691).** `relation_types`,
  `source_uuid`, `target_uuid`, `endpoint_uuid`, `source_kind`, `target_kind`, `valid_at` and
  `invalid_at`, composing with each other, with `cursor` and with `fields`. A full walk with `fields`
  yields `relationship_count` edges on a well-formed graph.
- **`LCG_RESPONSE_MAX_BYTES` (#1034).** The reply ceiling (default 16 MiB, 4 KiB to 2 GiB), validated
  at startup, applied on the socket, the named pipe and `--mcp-stdio`. `knowledge_get_episodes` and
  `knowledge_list_entities` are cut at an item boundary under it too.
- **`limits` in `knowledge_capabilities` and the `read_paging` feature (#1034).** Reports
  `response_max_bytes`, `row_ceiling` (always `null`), `max_page_size` and the
  `default_page_size` of each of the seven paged reads (`knowledge_get_episodes` and
  `knowledge_list_entities` keep their own page parameters and are not clamped or listed).
  Over `--mcp-stdio` a `response_too_large` error still reports the configured `limit_bytes`; its
  message gives the lower effective limit that leaves room for the wire encoding.

### Response schemas

- **Paged result fields (#1034).** The seven reads' results gain optional `next_cursor` and
  `truncated`; `knowledge_get_entity_neighbors` and `knowledge_walk` results are described per page;
  the params schemas gain `cursor`, `num_results` where missing and the `knowledge_list_relationships`
  filters; the `knowledge_capabilities` result gains `limits`.

### Documentation

- **Read paging guide (#1034).** `docs/ipc-mcp-reference.md` (protocol, filters, ceiling,
  `response_too_large`), `docs/integrator-guide.md` (walking a group or a hub) and
  `docs/configuration.md` (`LCG_RESPONSE_MAX_BYTES`), with
  [ADR-1034](docs/adr/1034-read-paging-and-response-size-guard.md).
