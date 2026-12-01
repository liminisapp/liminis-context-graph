### Added

- **Document-scoped short-name resolution (#973, implements #971, [ADR-0973](docs/adr/0973-document-scoped-short-name-resolution.md)).** For an ontology type with `short_name_resolution: true`, a first-name mention in an episode with a `doc_id` now resolves to the one same-type entity, mentioned by a live episode of the same document, whose name it is a strict whole-token prefix of (`Dana` in section 3 resolves to `Dana Whitfield` named in section 1). It runs in Phase B before the exact-name and alias steps and skips the veto, embedding and LLM steps. Two or more qualifying full names (`Dana Whitfield` and `Dana Brandt`) merge nothing and count in `short_name_ambiguous`. Forward references only; no alias is recorded; superseded episodes, other documents and the sections a revision is replacing are never candidates. Accepted risk: two different people sharing a first name in one document, with only one spelled out in full, merge. Ships as a minor release: opt-in through the existing flag, no storage migration, existing graphs are not repaired (re-ingest fixes them).
- **Feature string `short_name_resolution_document` (#973).** Advertised by `knowledge_status` / `capabilities`.

### Response schemas

- **`knowledge_process_chunk` and `knowledge_process_document` `dedup_paths` gain `short_name_document` (#973).** One additive integer field (always present, `0` without the flag or a `doc_id`). Not BREAKING for raw-socket clients: nothing is removed or retyped.

### Documentation

- `docs/ontology.md` covers the document scope, forward references only and the same-first-name risk; `docs/ipc-mcp-reference.md` lists the counter and the feature string.
