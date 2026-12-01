### Upgrade notes

- **`symmetric: true` relations no longer accept literal self-loops by default (#950).** A symmetric relation such as `COLLABORATES_WITH` now defaults to the new `literal_object: false`, so a self-loop the model puts on it is re-pointed at the entity its fact names, stored on the ontology's `literal_target` relation, or kept and flagged `suspected_misattachment`. Set `literal_object: true` on the relation to keep the old behaviour. Ontology content hashes are unchanged, there is no storage migration, and existing graphs are not repaired (re-extract to pick up the change).

### Added

- **Literal-object self-loops that name another entity are re-pointed or flagged (#950, [ADR-0950](docs/adr/0950-literal-object-repoint-and-flag.md)).** Under an ontology, when an edge would be stored as a `literal_object` self-loop, ingest matches its fact against the other entities of the same chunk. Exactly one match re-points the edge at that entity (stored as an ordinary edge with `attributes.repointed_from_literal = true`, after the usual direction/signature check); several matches keep the self-loop with `suspected_misattachment = true`; no match behaves as before. The ontology-mode extraction prompt now limits the same-entity form to literal values (number, amount, date, duration, status, role or title) and tells the model not to extract value-free descriptions. The free-form prompt is unchanged.
- **`literal_object` and `literal_target` relation fields (#950).** `literal_object` (default `true`, `false` for `symmetric: true`) says whether a relation may hold a literal self-loop; `literal_target: true` (at most one extractable relation, otherwise the ontology fails to load naming both) names the relation that receives genuine value facts from relations that refuse them, keeping the model's choice in `attributes.original_relation_type`. lcg adds no built-in relation; declare `HAS_ATTRIBUTE` with `literal_target: true` in your own ontology.
- **Feature string `literal_object_repoint` (#950).** Advertised by `knowledge_status` / `capabilities`.

### Response schemas

- **`knowledge_process_chunk` reports `edges_literal_repointed` and `edges_literal_misattached` (#950).** Two additive integer fields beside `edges_literal_object` (always present). Not BREAKING for raw-socket clients: nothing is removed or retyped, and `edges_literal_object` keeps its meaning (every edge stored with `literal_object`, including flagged ones).
- **`knowledge_get_ontology` relation entries carry `literal_object` and `literal_target` (#950).** Two additive booleans per relation (effective `literal_object`). Not BREAKING; the Liminis app composer can read them.

### Documentation

- `docs/ontology.md` documents the narrowed literal rule, both fields and the `HAS_ATTRIBUTE` pattern; `docs/ipc-mcp-reference.md` lists the new counters and feature string; `docs/graph-integrity-evaluation.md` documents the new `value_facts.self_loop_naming_entity` metric.

### Internal

- `lcg-eval graph-integrity` gains `value_facts.self_loop_naming_entity` (self-loops whose fact names another graph entity). Reports from before this change read it as `0/0`.
