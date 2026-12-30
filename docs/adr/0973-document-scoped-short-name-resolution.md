# ADR-0973: Document-Scoped Short-Name Resolution as a Phase B Decision

**Status**: Accepted
**Date**: 2026-12-01
**Issue**: #973 (implements community report #971; builds on [ADR-0958](0958-short-name-resolution.md) and #972)

## Context

[ADR-0958](0958-short-name-resolution.md) merges a first-name mention into a full-name entity of
the same type, but only within one episode. A document is ingested one section per episode
([ADR-0785](0785-document-mode-revisions-and-commit-boundary.md)): a person is named in full once
and by first name in later sections. On four real notes (30 chunks), 19 of 83 Person entities were
first-name duplicates of a full-name Person, and none shared an episode with it. Within one chunk
the model already emits only the full name, so the within-episode rule never fires.

## Decision

Extend the rule to the **document scope**, as a **Phase B decision** rather than a pre-Phase-B
rewrite. It needs the database (the earlier sections are already in the graph), and the first-name
entity stays in the batch with a `Merge { existing_uuid }` decision, so edges naming it map to the
full-name entity's uuid in Phase C with no rewriting. The decision is baked into the statements
Phase C writes to the WAL, so replay and rebuild reproduce it; no WAL, schema, protocol or storage
change.

Applies to an extracted entity when the episode has a `doc_id`, its type has
`short_name_resolution: true`, and the within-episode rule neither merged it nor flagged it
ambiguous (that rule has already refused; the document scope does not second-guess it or count it
twice).

- **Candidates**: entities of the same group, kind and primary type mentioned (`MENTIONS`) by the
  document's live episodes, using `live_episode_uuids_for_doc`'s predicate
  (`group_id`, `doc_id`, `superseded_at IS NULL`). The current revision's pending episodes count:
  document mode writes units one at a time, so earlier sections' entities are already in the graph.
  `Merged` tombstones are excluded. The primary type is the last non-`Entity` label.
- **Match**: the extracted name is a strict whole-token prefix of the candidate's name, by
  `crate::short_name` exactly (trim, collapse whitespace, case-insensitive, whole tokens, fewer
  tokens). An identically named leftover entity is not a candidate.
- **One candidate** resolves like an exact-name match (`PhaseBResult::ShortNameDocumentMatch`):
  veto, embedding and LLM steps are skipped, the origin guard applies (`protected` ->
  `link_only`), the summary merges. Counted in `dedup_paths.short_name_document`.
- **Two or more** merge nothing, count in `short_name_ambiguous`, and continue through the normal
  steps (unlike `AliasAmbiguous`, which inserts).
- **Order**: before the exact-name and alias steps; the document is more specific evidence than a
  group-wide name.
- **Cost**: one candidate query per episode, loaded lazily on the first eligible entity, and only
  when the episode has a `doc_id` and the ontology has a short-name type. No `doc_id`, no query.
- **No aliases.** Aliases are group-wide and persistent ([ADR-0959](0959-entity-aliases.md)); the
  lookup is recomputed from the document's live episodes each time, so it follows current content.

### Exclude the revision's retiring episodes

A revision supersedes its replaced episodes only in the single commit step after every unit
(ADR-0785 §4), so while its units extract, the old episodes of changed and removed chunks are still
`superseded_at IS NULL`. Taken literally, the predicate would resolve a first name against a full
name the same revision is removing, or report a stale ambiguity when a full name is renamed.
`EpisodeOpts.retiring_episode_uuids` carries the episodes the commit will supersede (previous
episodes of every non-unchanged chunk, removed chunks, stale and mode-transition episodes), and the
candidate set drops mentions from them. The revision's own new (pending) episodes and unchanged
chunks' episodes remain candidates, so a revision that changes only a first-name section still
resolves through the unchanged full-name section.

### Reporting

`DedupPathCounts.short_name_document` reaches the `knowledge_process_chunk` and
`knowledge_process_document` results (the latter sums it via `ExtractionCounters`, #976), both
published schemas (additive, `required`), the MCP tool description and `docs/ipc-mcp-reference.md`.
The feature string `short_name_resolution_document` is advertised. There is no separate telemetry
target: nothing in `telemetry.rs`, `lcg-eval` or the service serializes `dedup_paths` (see
ADR-0958), so the process results and schemas are the full reporting set.

## Consequences

- Opt-in via the existing flag; with no flag, no `doc_id`, or no short-name type the path does no
  work and behaviour is unchanged. Additive; no migration; `PROTOCOL_VERSION` unchanged.
- **Accepted risk**: two different people sharing a first name in one document, with only one full
  name spelled out, merge into that one. The ambiguity rule protects only the case where both full
  names appear.
- **Forward references only.** A first name used before the full name is not resolved (it would
  need merging entities at the document commit). Cross-document resolution and episodes without a
  `doc_id` are out of scope. Existing graphs are not repaired; re-ingest fixes them.
- **Aborted revisions**: the pending episodes of a revision that failed part-way still count as
  live, so a retry can resolve against entities of the half-written revision.
- The pending-episode rule makes resolution depend on section order within the ingest, which is
  deterministic for a document; WAL replay does not re-run it (it replays the decisions).
