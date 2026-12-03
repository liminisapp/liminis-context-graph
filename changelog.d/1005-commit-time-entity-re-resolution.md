### Changed

- **Concurrent ingests no longer create exact-name duplicate entities (#1005).** Two requests in flight that mention the same new entity both used to insert it; Phase C now re-checks new entities under the write lock and binds each to the one live committed entity that holds its name or alias.
  - The re-check uses Phase B's exact-match rules (same group and kind, case-insensitive name, then aliases) in one batched indexed lookup. Everything in the episode that pointed at the would-be entity (MENTIONS, edge endpoints, provenance) points at the match, and the WAL records only the existing statements, so a rebuild reproduces the graph. No LLM or embedder call runs under the lock: a rebind whose summaries both carry text links the episode and leaves the stored summary as it is.
  - Several live holders are ambiguous: the entity is inserted as before and counted. Near-duplicates that only embedding candidates or the LLM judge would catch can still be created by concurrent ingests, and duplicates already in a graph are not repaired ([ADR-1005](docs/adr/1005-commit-time-exact-name-re-resolution.md), amending ADR-0029).
  - Raw-socket clients: additive only. One request at a time is unchanged apart from two counters reading `0`. No storage migration. Minor release.

### Response schemas

- `dedup_paths` on `contract/knowledge_process_chunk.schema.json` and `contract/knowledge_process_document.schema.json` gains `commit_rebind` and `commit_rebind_ambiguous` (#1005); `knowledge_process_document` sums them across its chunks.
