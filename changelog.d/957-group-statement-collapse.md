### Added

- **Group statements no longer become pairwise person cliques under an ontology (#957, [ADR-0957](docs/adr/0957-group-statement-collapse.md)).** A sentence such as "A, B, C and D discussed X" was extracted as every pairwise person-to-person edge with one fact text (6 edges for four people, 45 for ten; 26 of 51 edges on one sample meeting note). The ontology-mode edge prompt now asks for one edge per participant to the topic (or the meeting) and no pairwise edges unless the text states a relationship between two specific people. Because models still emit some, ingest also detects each *group clique* (at least three edges sharing one relation and normalised fact text whose endpoints cover every pair of three or more participants): when every participant also has an edge from the same episode to an entity outside the group, the clique's edges are not stored; otherwise they are stored with `attributes.group_statement = true`. Other edges, including two-person pairs with the same fact and explicit pairwise statements, are unaffected. The free-form prompt is unchanged. Patch release; no storage migration, and existing graphs are not repaired.
- **Feature string `group_statement_collapse` (#957).** Advertised by `knowledge_status` / `capabilities`.

### Response schemas

- **`knowledge_process_chunk` reports `edges_group_collapsed` and `edges_group_flagged` (#957).** Two additive integer fields beside `edges_literal_object` (always present, `0` with no ontology). Not BREAKING for raw-socket clients such as the Liminis app composer (`graphiti_service.py`): nothing is removed or retyped, and a collapsed edge is simply absent from `edges_extracted`.

### Documentation

- `docs/ontology.md` documents the group-statement rule and the collapse and flag behaviour; `docs/ipc-mcp-reference.md` lists the counters and feature string; `docs/graph-integrity-evaluation.md` documents `value_facts.clique_edges` and the `meetings-v1` fixture.

### Internal

- `lcg-eval graph-integrity` gains `value_facts.clique_edges` (edges in a pairwise group clique). Reports from before this change read it as `0/0`.
