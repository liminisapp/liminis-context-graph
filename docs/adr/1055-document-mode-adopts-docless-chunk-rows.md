# ADR-1055: Document Mode Adopts Doc-less Chunk-Mode Episodes by Source Identity

**Status**: Accepted
**Date**: 2026-12-08
**Issue**: #1055 (implements the community request #1053; numbered by issue)
**Builds on**: ADR-0785 (document mode, mode transition FR-023), ADR-0853 (source identity),
ADR-0707 (optional `doc_id` on chunk mode)

## Context

A document's first `knowledge_process_document` revision supersedes the episodes chunk-mode ingest
wrote for it (ADR-0785 FR-023, `mode_transition_superseded_episode_uuids`). The baseline was loaded
by `doc_id` alone. `knowledge_process_chunk` takes `doc_id` only optionally, and ADR-0707 says it is
never defaulted from `source_file`, so most chunk-mode episodes carry none. The transition list was
then empty and the old episodes stayed live beside the new ones: the same text was returned twice by
passage search and counted twice in the graph. The client-side workaround,
`knowledge_delete_by_source`, also matches document-mode rows, so it is unsafe once a document
revision exists.

## Decision

`Conn::document_baseline_episodes` returns, besides the rows with the document's `doc_id`, the live
episodes of the same group that

1. have no `doc_id` (NULL or empty),
2. are chunk-eligible (`write_path` NULL, empty or `chunk`), which excludes document-mode rows, and
3. belong to the document by the exact source-identity rule of `knowledge_delete_by_source`
   (`source_identity::episode_matches_source`): a stored `source_file` byte-equal to the `doc_id`,
   or, for legacy rows with no stored `source_file`, the #853 legacy rule.

Cypher selects a candidate superset and the Rust function decides each row. The result is
de-duplicated by uuid. The rows flow through the existing `Baseline::from_episodes`, retire list,
commit-step supersede and response field; nothing downstream changes.

- **Every revision, not only the first.** Chunk-mode rows written later without a `doc_id` are
  adopted by the next revision, the same every-commit rule as FR-023.
- **No storage, WAL or migration change.** Adoption is decided at ingest and recorded as the
  ordinary `SET superseded_*` statements of the commit, so replay reproduces it.
- **No new locking.** Chunk-mode writes never take the per-document lock. A chunk row written after
  the baseline read survives the commit and is adopted by the next revision; one superseded in
  between is skipped by the guarded supersede statement.

## Rejected alternatives

- **Defaulting `doc_id` from `source_file` in chunk mode.** Contradicts ADR-0707 and does not help
  rows already written.
- **`chunk_id`-prefix, prefix, substring or normalised-path matching.** A guess; a wrong adoption
  silently supersedes live knowledge, which is worse than the duplication.
- **First revision only.** Leaves later strays live with no remedy.
- **Reusing `episode_uuids_for_source` as is.** It has no `doc_id` or `write_path` filter and would
  adopt document-mode rows; its semantics are out of scope.

## Consequences

- Rows with a different `doc_id`, other groups, document-mode rows and `write_path = 'episode'`
  rows are never adopted.
- **Edge:** a pre-0.19.0 raw `add_episode` row (NULL `write_path`) whose `source_description` equals
  the `doc_id` is chunk-eligible and attributed by whole-string equality, so it is adopted. This
  mirrors `knowledge_delete_by_source`.
- Adoption is irreversible once superseded; recovery is the same as for today's mode transition.
- A document sent with a `source_path` different from its `doc_id` is matched on `doc_id` only.
