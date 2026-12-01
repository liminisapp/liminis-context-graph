### Added

- **Short-name resolution within an episode (#958, [ADR-0958](docs/adr/0958-short-name-resolution.md)).** An ontology entity type can set `short_name_resolution: true` (default `false`, not inherited through `parent`). When an episode names someone in full and again by first name, the first-name entity is merged into the one same-type entity whose name it is a whole-token prefix of (`Dana` into `Dana Whitfield` or `Dana W.`; `Da` and `Dana Walsh` never match `Dana W.`). Edges and summary facts attached to the short name move to the full-name entity, which then resolves against the graph by the usual steps. Two or more candidates (`Dana Whitfield` and `Dana Brandt`) merge nothing. Only entities of the same episode are compared; cross-episode mentions are out of scope. Ships as a patch: opt-in, ontology hashes are unchanged for ontologies that don't set the field, no storage migration, existing graphs are not repaired.
- **Feature string `short_name_resolution` (#958).** Advertised by `knowledge_status` / `capabilities`.

### Response schemas

- **`knowledge_process_chunk` `dedup_paths` gains `short_name` and `short_name_ambiguous` (#958).** Two additive integer fields (always present, `0` without the flag). Not BREAKING for raw-socket clients: nothing is removed or retyped.
- **`knowledge_get_ontology` entity types carry `short_name_resolution` (#958).** One additive boolean per entity type. Not BREAKING; the Liminis app composer can read it.

### Documentation

- `docs/ontology.md` documents the field and its matching and ambiguity rules; `docs/ipc-mcp-reference.md` lists the counters, the ontology field and the feature string.
