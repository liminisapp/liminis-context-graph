# Feature Specification: Recreate (clear_all, preserve_wal:false) must not leave stale ontology drift records

**Feature Branch**: `fabrik/issue-970`
**Created**: 2026-12-01
**Status**: Specified
**Input**: User description (verbatim issue body, implements community report #948):

> Implements community report #948.
>
> ## Problem
>
> After `knowledge_clear_all` with `preserve_wal: false` (the host's **Recreate**), the empty graph still reports ontology drift. This happens both straight away and after a restart, until the first episode is ingested.
>
> - `handle_clear_all` (`crates/core/src/handlers.rs`, `!preserve_wal` path, around L4716) already removes the identity stamps and calls `invalidate_all_group_ontologies()`. It leaves these alone:
>   - the workspace drift record `.lcg/ontology-hash.json` (`ontology_sidecar::sidecar_path`);
>   - the per-group drift records `.lcg/ontology-hash/<group>.json` (`group_sidecar_path`);
>   - the in-memory `AppState::ontology_drift`.
> - Those records are only rewritten after a successful episode commit (`crates/core/src/episode.rs`, around L2626) or a non-dry-run WAL replay (`handlers.rs`, around L5722). `knowledge_assert_entity` and `knowledge_assert_relationship` don't rewrite them.
> - Clearing the group cache only hides the per-group drift. The next time a group is resolved, `compute_group_drift` reads the stale record and reports drift again.
>
> ## Change
>
> In `handle_clear_all`, when `preserve_wal` is false and a workspace root is configured, after the database has been recreated:
>
> 1. **Rewrite** the workspace drift record with the current workspace ontology (`ontology_sidecar::write_sidecar(root, state.ontology.as_deref())`), then reset `state.ontology_drift` to `OntologyDriftState::default()`. This is the same pattern as the ingest and replay paths.
> 2. **Rewrite** each per-group drift record under `.lcg/ontology-hash/` with that group's current resolved ontology. Resolve it the way the WAL-replay path does (`peek_or_load_ontology`, not `resolve_ontology`), so that fetching it doesn't compute or warn about drift against the stale record. Do this after the cache invalidation, or in a way that leaves no stale `Resolved` cache entry carrying drift.
>    - **Don't just delete the records.** With no record and data in the scope (`has_prior_data`), `compute_drift_from_sidecar` counts it as drift. Assert-only writes after the clear would then report drift again.
> 3. Failures are non-fatal and get the same `eprintln!` warning as the other sidecar writes. The clear itself still succeeds.
>
> With `preserve_wal: true` nothing changes. The replayed data was built under the old ontology, so the drift is real.
>
> ## Acceptance criteria
>
> In `crates/core/tests/it/tier1c_deletion.rs`, using a workspace root and an ontology changed after the first ingest so that drift is reported:
>
> 1. After `knowledge_clear_all{confirm:true, preserve_wal:false}`, with no episode ingested:
>    - `knowledge_status` reports `ontology.drifted` false and an empty `group_ontology_drift`, straight away;
>    - it still reports no drift after reopening the state from the same workspace (a simulated restart);
>    - it still reports no drift after one `knowledge_assert_entity` call.
> 2. After `knowledge_clear_all{confirm:true, preserve_wal:true}`, drift is still reported. This is unchanged.
> 3. Existing tests pass. Add a changelog fragment (Fixed). This needs no storage migration and no feature string.
>
> ## Out of scope
>
> - Any change to how drift is computed, or to the ingest and replay paths.
> - Host or app changes.

## Background

"Recreate" (`knowledge_clear_all` with `preserve_wal: false`) wipes the graph and its history so the user starts from a clean slate under the current ontology. Afterwards, the empty graph should have nothing to drift from. Today it still reports ontology drift (a warning that the stored data was built under a different ontology), both immediately and after a service restart, until the first episode is ingested.

The cause is that Recreate clears the graph and the identity stamps but leaves the on-disk records of "which ontology the data was built under" (one workspace-level record, plus one per group) and the in-memory drift state as they were. Those records are normally refreshed only after a successful episode ingest or a full history replay. Asserting entities or relationships directly does not refresh them. The stale records therefore keep reporting drift against data that no longer exists. Hiding the drift in a cache doesn't fix this, because the next lookup re-reads the stale record.

Simply deleting the records is not enough either. A missing record, combined with data present in the scope, is itself treated as drift. So after Recreate, the first direct assertion would flip the status back to "drifted". The records must be rewritten to match the current ontology, not removed.

When history is preserved (`preserve_wal: true`), the replayed data really was built under the old ontology, so drift is correct and must keep being reported.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Recreate yields a clean drift status (Priority: P1)

An operator whose ontology has changed since the last ingest uses Recreate to start over under the new ontology. They expect the empty graph to report no ontology drift, and for that to stay true across a restart and after they begin adding data by direct assertion.

**Why this priority**: This is the reported bug. A false drift warning on a freshly recreated graph misleads the user into thinking something is wrong or that a re-index is needed.

**Independent Test**: With a workspace root configured, ingest an episode, change the ontology so drift is reported, run `knowledge_clear_all{confirm:true, preserve_wal:false}`, and check `knowledge_status`.

**Acceptance Scenarios**:

1. **Given** a workspace where ontology drift is currently reported, **When** `knowledge_clear_all{confirm:true, preserve_wal:false}` completes with no episode ingested, **Then** `knowledge_status` reports `ontology.drifted` as false and an empty `group_ontology_drift`.
2. **Given** the state after scenario 1, **When** the service state is reopened from the same workspace (simulated restart), **Then** `knowledge_status` still reports no drift and an empty `group_ontology_drift`.
3. **Given** the state after scenario 1, **When** one `knowledge_assert_entity` call is made, **Then** `knowledge_status` still reports no drift and an empty `group_ontology_drift`.
4. **Given** groups that each had a drift record before Recreate, **When** Recreate completes, **Then** every such group reports no drift when resolved afterwards.

---

### User Story 2 - Preserved history still reports real drift (Priority: P2)

An operator clears the graph but keeps the history (`preserve_wal: true`) so it can be replayed. Because that data was built under the old ontology, drift must still be reported.

**Why this priority**: Guards against over-correcting; behaviour here must not change.

**Independent Test**: Same setup as User Story 1, but with `preserve_wal: true`; verify drift is still reported.

**Acceptance Scenarios**:

1. **Given** a workspace where ontology drift is reported, **When** `knowledge_clear_all{confirm:true, preserve_wal:true}` completes, **Then** `knowledge_status` still reports drift exactly as it did before the call.

---

### User Story 3 - Housekeeping failures don't fail the clear (Priority: P3)

If refreshing the drift records fails (for example, a file can't be written), the Recreate itself must still succeed, and the failure is surfaced as a warning in the same way as other drift-record write failures.

**Why this priority**: The data wipe is the primary operation; the drift records are secondary bookkeeping.

**Independent Test**: Make a drift record unwritable, run Recreate, and confirm the call succeeds and a warning is emitted.

**Acceptance Scenarios**:

1. **Given** a drift record that cannot be written, **When** Recreate runs, **Then** the clear reports success and a warning is logged in the same form as other drift-record write warnings.

---

### Edge Cases

- No workspace root is configured: there are no on-disk drift records, so nothing is rewritten; Recreate behaves as before.
- No ontology is configured: the records are rewritten to reflect "no ontology", and no drift is reported.
- Groups with no existing drift record, or a record whose group no longer exists: only groups that have a record under the per-group drift directory are rewritten; no new records are invented for unknown groups.
- A group's ontology cannot be resolved or loaded: that group's record write is skipped with a warning, and the remaining groups and the clear still complete.
- A group's ontology is resolved while rewriting records: this must not itself compute drift against the stale record, emit drift warnings, or leave a cached entry carrying drift.
- Recreate followed by a later ontology change: drift must be reported again as normal, since the new records reflect the ontology at Recreate time.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: When `knowledge_clear_all` is called with `preserve_wal: false` and a workspace root is configured, after the database has been recreated, the workspace-level ontology drift record MUST be rewritten to reflect the current workspace ontology.
- **FR-002**: In the same case, the in-memory workspace drift state MUST be reset to its default (no drift).
- **FR-003**: In the same case, every existing per-group ontology drift record MUST be rewritten to reflect that group's current resolved ontology, rather than deleted.
- **FR-004**: Resolving each group's ontology for FR-003 MUST NOT compute or warn about drift against the stale record, and MUST NOT leave a cached resolved entry that carries drift.
- **FR-005**: After Recreate with no episode ingested, `knowledge_status` MUST report `ontology.drifted` false and an empty `group_ontology_drift`.
- **FR-006**: That no-drift status MUST persist after reopening the service state from the same workspace.
- **FR-007**: That no-drift status MUST persist after a subsequent `knowledge_assert_entity` call (and, by the same reasoning, `knowledge_assert_relationship`).
- **FR-008**: Failures while rewriting drift records MUST be non-fatal: the clear still succeeds, and each failure logs a warning in the same form as other drift-record write failures.
- **FR-009**: With `preserve_wal: true`, behaviour MUST be unchanged: drift that was reported before the clear is still reported after it.
- **FR-010**: The change MUST NOT alter how drift is computed, nor the episode-ingest or WAL-replay paths.
- **FR-011**: The behaviour MUST be covered by tests in `crates/core/tests/it/tier1c_deletion.rs` for the scenarios in the acceptance criteria (no drift immediately, after a simulated restart, after one entity assertion; drift retained for `preserve_wal: true`).
- **FR-012**: A changelog fragment categorised as Fixed MUST be added. No storage migration and no feature string are required.

### Key Entities *(if applicable)*

- **Workspace drift record**: On-disk record of the ontology the workspace data was built under, compared against the current ontology to decide whether drift is reported.
- **Per-group drift record**: The same, kept per group.
- **In-memory drift state**: The service's cached view of workspace-level drift, surfaced through `knowledge_status`.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: After Recreate on a workspace that reported drift, `knowledge_status` shows zero drift (workspace flag false, no per-group entries) in 100% of the tested cases: immediately, after restart, and after a direct entity assertion.
- **SC-002**: After `preserve_wal: true` clear, drift reporting is identical to before the call in the tested case.
- **SC-003**: A forced failure when writing a drift record does not change the clear's success result.
- **SC-004**: The existing test suite passes with no behavioural regressions.

## Assumptions

- "Current ontology" for a group means whatever the group would resolve to at the moment of Recreate, using the same non-drift-computing lookup that WAL replay uses.
- Only groups that already have a per-group drift record are rewritten; groups without one need no action.
- When no workspace root is configured, there is nothing on disk to correct and the call behaves as before.
- Matching the warning format of existing drift-record writes is sufficient for observability; no new status field is needed.

## Out of Scope *(optional)*

- Any change to how drift is computed.
- Changes to the episode-ingest or WAL-replay paths, including making assertions refresh drift records.
- Host or app changes.

## Source References *(optional)*

- Community report #948.
- `handle_clear_all` and drift-record handling in `crates/core/src/handlers.rs`; ingest-time rewrite in `crates/core/src/episode.rs`.
