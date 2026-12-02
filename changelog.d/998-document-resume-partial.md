### Added

- **`knowledge_process_document` resumes after a deadline (#996).** A retry adopts the units an abandoned attempt already extracted, and reclaims the rest at commit.
  - A unit is adopted, with no extractor call, only when its text, rendered context, the ontology in force, the extraction model, the embedding identity, the `attributes`, a client-supplied `reference_time` and the service release all match; otherwise it is extracted again. A pending row written by an earlier release is never adopted.
  - The commit step hard-deletes the pending rows of earlier attempts it did not adopt, with the edges and entities only they supported, so `knowledge_status` counts match a clean single-attempt ingest. Reclaim and adoption are WAL-replayable ([ADR-0998](docs/adr/0998-resume-partial-document-ingest.md)).
  - The success result gains `units_adopted` and `units_reclaimed` (`0` on `unchanged`). The `-32006` `error.data` of a document ingest gains `units_done` and `units_remaining`, so a client can retry while `units_done` grows and stop when it does not. The `chunked` progress frame's `units_to_extract` now excludes adopted units and gains `units_adopted`.
  - Raw-socket clients: additive only. New feature string `document_resume_partial` in `knowledge_capabilities`. New nullable `Episodic.extraction_fingerprint` column, added on open with no backfill (the ADR-0959 pattern); a rebuild from an older WAL leaves it NULL.

### Response schemas

- `contract/knowledge_process_document.schema.json` gains `units_adopted` and `units_reclaimed`; `contract/progress/knowledge_process_document.progress.schema.json`'s `chunked` frame gains `units_adopted` (#998).
