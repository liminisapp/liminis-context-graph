# Feature Specification: `knowledge_process_document` reports the per-chunk extraction counters, summed

**Feature Branch**: `fabrik/issue-976`
**Created**: 2026-12-01
**Status**: Specified
**Input**: User description: "Follow-up from the v0.22.0-rc.1 test on community report #951.

## Problem

`knowledge_process_document` returns none of the per-chunk extraction counters that `knowledge_process_chunk` reports. So a host using document mode can't see the 0.22.0 fixes working:
- `edges_literal_object`, `edges_literal_repointed` and `edges_literal_misattached` (#950);
- `edges_group_collapsed` and `edges_group_flagged` (#957);
- `dedup_paths`, including `short_name`, `alias` and `alias_ambiguous` (#958, #959).

`ProcessDocumentResult` (`crates/core/src/contract/episodes.rs`, around L113) has only `nodes_extracted`, `edges_extracted` and `extraction_calls`. `document::ingest::process_document` (`crates/core/src/document/ingest.rs`) gets an `AddEpisodeResult` from each `add_episode_with_opts` call (around L411) and keeps only the totals.

## Change

Sum, across every unit this call extracted, the same counters `knowledge_process_chunk` reports. Use the full set the chunk result carries as of `main`, not just those listed above. Include the other `edges_*` counters too: `edges_dropped_unresolvable`, `edges_signature_mismatch`, `edges_suspected_misattachment` and the rest. Report them on `ProcessDocumentResult` with the **same field names and shapes**: top-level integers, and a `dedup_paths` object with the same keys, summed per key.

- Unchanged chunks aren't extracted, so they contribute nothing. An `unchanged` result reports every counter as 0.
- Implement the sum once: a `DedupPathCounts` add, or an `impl AddAssign`. Then a counter added later (for example `short_name_document` from #973) is summed automatically. Note that in a test or a doc comment.
- Additive only. Publish the result schema and update `contract/`, the MCP tool description, `docs/ipc-mcp-reference.md` and the contract tests. Not BREAKING.

## Acceptance criteria

1. A document-mode test with canned output, whose units between them trigger a literal re-point, a group collapse and a short-name merge. The document result's counters equal the sum of the per-unit results. The test can sum `AddEpisodeResult`s from a parallel chunk-mode run, or compare against fixed numbers.
2. An `unchanged` resubmission reports all counters as 0.
3. The published schema lists the new fields, and the schema and contract tests pass.
4. A changelog fragment (Added, response schemas). No storage migration. No feature string, since the fields are self-describing; add one only if the repo's contract rules require it for new result fields.

## Out of scope

- Per-chunk counters on each entry of `chunks[]`.
- Progress events."

## Background

`knowledge_process_chunk` reports a rich set of per-extraction counters: how many edges were dropped, re-pointed, collapsed or flagged, and which deduplication path resolved each entity. Hosts use these to confirm that the extraction-quality fixes shipped in 0.22.0 (#950, #957, #958, #959) are working on their data.

`knowledge_process_document` extracts through the same machinery, one extraction call per unit of the document, but its result carries only `nodes_extracted`, `edges_extracted` and `extraction_calls`. The per-unit counters are produced internally and then discarded. A host that ingests in document mode therefore has no way to see those fixes working. This was found while testing v0.22.0-rc.1 against community report #951.

The fix is to surface, on the document result, the sum of every counter the chunk result reports, under the same names and shapes, so a host can read both modes with the same code.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - See extraction counters on a document result (Priority: P1)

A host application ingests a document with `knowledge_process_document`. The extraction produces several units, and between them the 0.22.0 fixes fire: a literal object is re-pointed, a group of edges is collapsed, and an entity is merged by short name. The host reads the document result and finds each counter populated with the total across all units, using the same field names it already reads from `knowledge_process_chunk`.

**Why this priority**: This is the whole request. Without it, document-mode hosts cannot observe the 0.22.0 fixes.

**Independent Test**: Run a document-mode ingest with canned extraction output whose units trigger a literal re-point, a group collapse and a short-name merge. Compare the document result's counters with the sum of the per-unit results, either from a parallel chunk-mode run or from fixed expected numbers.

**Acceptance Scenarios**:

1. **Given** a document whose units between them trigger a literal re-point, a group collapse and a short-name merge, **When** it is processed with `knowledge_process_document`, **Then** `edges_literal_repointed`, `edges_group_collapsed` and `dedup_paths.short_name` each equal the sum of that counter across the extracted units.
2. **Given** the same document, **When** every other chunk-result counter is compared with the sum of the per-unit results, **Then** every integer counter and every `dedup_paths` key matches.
3. **Given** a document-mode result and a chunk-mode result, **When** a host reads the counters, **Then** the field names are identical, and top-level counters are integers and `dedup_paths` is an object with the same keys.

---

### User Story 2 - Unchanged resubmission reports zeros (Priority: P1)

A host resubmits a document that has not changed. Nothing is extracted, so every counter reads 0. It does not read as missing or as stale totals from an earlier run.

**Why this priority**: A host reading these fields needs them to be present and well-defined on every result, including the no-op path. Otherwise it needs special-case handling.

**Independent Test**: Process a document, then resubmit it unchanged, and assert that all new counters are 0 and `dedup_paths` has every key at 0.

**Acceptance Scenarios**:

1. **Given** a document already ingested, **When** it is resubmitted unchanged and the result is `unchanged`, **Then** every new top-level counter is 0 and every `dedup_paths` key is 0.
2. **Given** a document where only some units changed, **When** it is processed, **Then** only the units actually extracted contribute to the counters.

---

### User Story 3 - Future counters are summed automatically (Priority: P2)

A maintainer later adds a new counter to the chunk result's `dedup_paths`, for example `short_name_document` from #973. The document result picks it up without a separate edit to the document-ingest code.

**Why this priority**: It prevents the drift that caused this issue. The counters exist on one path and are silently missing on the other.

**Independent Test**: Add a counter to the shared dedup-path counts type and confirm the document total includes it with no change to the document-ingest summing logic. A test or doc comment records this property.

**Acceptance Scenarios**:

1. **Given** the summing is defined once on the counter types, **When** a new `dedup_paths` key is added there, **Then** the document result sums it per key with no further wiring.

---

### Edge Cases

- A document with zero extracted units (all unchanged, or empty) reports all counters as 0.
- A document in which some units fail or are skipped: only units whose extraction completed contribute.
- Counters at 0 are still serialized, with the same always-present shape as the chunk result, so a host can rely on the keys.
- `dedup_paths` keys that are 0 across all units still appear in the summed object.
- `knowledge_process_chunk` results must not change.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: The `knowledge_process_document` result MUST report, for every integer extraction counter that `knowledge_process_chunk` reports on an ingested result as of `main`, the sum of that counter across all units extracted in the call. This includes `edges_dropped_unresolvable`, `edges_dropped_self_loop`, `edges_reclassified_unclassified`, `edges_swapped`, `edges_signature_mismatch`, `edges_literal_object`, `edges_literal_repointed`, `edges_literal_misattached`, `edges_group_collapsed`, `edges_group_flagged`, `edges_suspected_misattachment`, `entities_reclassified_unclassified`, `entities_dropped_malformed`, `entities_dropped_source_id` and `edges_dropped_malformed`.
- **FR-002**: The document result MUST report a `dedup_paths` object with the same keys as the chunk result's `dedup_paths`, each summed across the extracted units.
- **FR-003**: The new fields MUST use the same names and shapes as on the chunk result: top-level integers, and `dedup_paths` as an object of integers.
- **FR-004**: Units that are not extracted (unchanged) MUST contribute nothing. A document result in which nothing was extracted, including an `unchanged` resubmission, MUST report every counter as 0.
- **FR-005**: The summing of per-unit counters MUST be defined once, on the counter types, so that a counter later added to `dedup_paths` is included in the document total with no separate change to document ingest. A test or doc comment MUST record this property.
- **FR-006**: The change MUST be additive. Existing fields (`nodes_extracted`, `edges_extracted`, `extraction_calls`, `chunks[]` and the rest) keep their names, types and meaning.
- **FR-007**: The published result schema, the `contract/` artifacts, the MCP tool description for `knowledge_process_document`, and `docs/ipc-mcp-reference.md` MUST list the new fields, and the schema and contract tests MUST pass.
- **FR-008**: The change MUST include a changelog fragment under "Added" for response schemas, with no BREAKING flag and no storage migration.
- **FR-009**: `knowledge_process_chunk`'s result MUST NOT change.

### Key Entities *(if applicable)*

- **Document result**: the result of `knowledge_process_document`. It gains the summed counters and `dedup_paths`.
- **Chunk result**: the result of `knowledge_process_chunk`. It is the reference for field names, shapes and the set of counters.
- **Dedup path counts**: the per-key count of how entities were resolved (exact name, embedding merge, short name, alias and so on). It is summed per key.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: In a document-mode test whose units trigger a literal re-point, a group collapse and a short-name merge, every new counter and every `dedup_paths` key on the document result equals the sum of the per-unit results.
- **SC-002**: An `unchanged` resubmission reports 0 for every new counter and every `dedup_paths` key.
- **SC-003**: The published result schema for `knowledge_process_document` lists every new field, and the schema and contract tests pass.
- **SC-004**: A host can read document-mode and chunk-mode counters with the same field names and types, with no mode-specific mapping.
- **SC-005**: Adding a key to `dedup_paths` requires no edit to the document-ingest summing code for it to appear in the document total.

## Assumptions

- "The full set the chunk result carries" means the integer counters plus `dedup_paths`. Non-counter fields on the chunk result (the `dropped_edges` list, `warning`/`warnings`, `joined`, `deadline_exceeded`, `left_alone_episode_uuids`, `duration_seconds` and identifiers) are not summed or surfaced.
- Document mode is not charged for failed units. Only units whose extraction returned a result contribute.
- No feature string is added. The new fields are additive and self-describing, and the contract rules reserve feature strings for new capabilities. If the contract tests or the reference require one for new result fields, the implementer adds it.
- No storage migration is needed. The counters are computed per call and not persisted.
- `short_name_document` (#973) is mentioned only as an example of a future counter. It is not part of this change unless it has already landed on `main`, in which case it is summed like the others.

## Out of Scope *(optional)*

- Per-chunk counters on each entry of `chunks[]`.
- Progress events.
- Surfacing the `dropped_edges` list or other non-counter fields on the document result.

## Source References *(optional)*

- Community report #951 (v0.22.0-rc.1 test)
- #950 (literal-object counters), #957 (group collapse/flag), #958 and #959 (dedup paths, aliases), #973 (`short_name_document`)
