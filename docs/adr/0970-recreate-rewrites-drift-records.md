# ADR-0970: Recreate Rewrites the Ontology Drift Records

**Status**: Accepted
**Date**: 2026-12-01
**Issue**: #970 (community report #948); builds on [ADR-0018](0018-ontology-hash-sidecar.md), [ADR-0451](0451-per-group-ontology-drift-cache-and-clear-scope.md), [ADR-0495](0495-resolve-ontology-insert-if-absent.md)

## Context

`knowledge_clear_all` with `preserve_wal: false` (the host's **Recreate**) wiped the graph, the
identity stamps and the per-group ontology cache, but left the workspace drift record
`.lcg/ontology-hash.json`, the per-group records `.lcg/ontology-hash/<group>.json` and the
in-memory `AppState::ontology_drift` untouched. Those records are rewritten only after a successful
episode commit or a non-dry-run WAL replay — not by `knowledge_assert_entity` /
`knowledge_assert_relationship`. The empty graph therefore kept reporting drift against data that no
longer existed, immediately and after a restart, because the next `resolve_ontology` re-read the stale
per-group record.

## Decision

On the Phase 2 success path of `handle_clear_all`, under `write_lock`, when `!preserve_wal` and a
workspace root is configured:

1. Rewrite the workspace record with `state.ontology` and reset `ontology_drift` (only when the write
   succeeds — same as the ingest and replay sites, so flag and record never disagree).
2. Rewrite each **existing** per-group record (`ontology_sidecar::list_group_sidecar_ids`) with
   `peek_or_load_ontology(group)` — not `resolve_ontology`, which would compute and warn about drift
   against the very record being replaced.
3. Invalidate the group cache again, because `clear_group_drift` is a no-op on an absent entry and a
   concurrent `resolve_ontology` (no `write_lock`) could have cached a drifted entry after the first
   invalidation.

Failures are non-fatal and logged as `liminis-context-graph: ontology-sidecar: …`.

**The records are rewritten, never deleted.** `compute_drift_from_sidecar` treats "no record, data in
scope, ontology loaded" as drift (ADR-0018), so deleting them would make the first assert-only write
report drift again. Do not "simplify" this to a delete.

`preserve_wal: true` is untouched: replayed data was built under the old ontology, so drift is real.

## Consequences

- Known gap: a group with **no** record before Recreate gets none. If it receives only assert-style
  writes, it can report drift after a later restart (record absent + data present). Out of scope; ingest
  and replay write the record as before.
- No change to how drift is computed, to ingest or replay; no storage migration; no new feature string.
