# ADR-1039: Detached Ingest Jobs

**Status**: Accepted
**Date**: 2026-12-07
**Issue**: #1039 (implements the part of community request #925 that `knowledge_process_batch` did not cover)
**Extends**: [ADR-1006](1006-ordered-extraction-pipeline.md) (the batch), [ADR-0861](0861-process-chunk-progress-and-cancel-on-disconnect.md) (cancel on disconnect), [ADR-0914](0914-process-deadline-and-inflight-join.md) (the deadline), [ADR-0667](0667-read-path-paging-cursor-and-status-label.md) and [ADR-1034](1034-read-paging-and-response-size-guard.md) (cursors, the reply-size cut), [ADR-0628](0628-health-check-busy-state.md) / [ADR-0855](0855-health-check-ready-for-reads.md) (the `busy` contract)

## Context

`knowledge_process_batch` (ADR-1006) already gave #925 one call for up to 1,000 items, a per-item
outcome, per-item progress, parallel extraction and safe resubmission. What it lacks is a life
beyond its connection: a disconnect cancels it before commit (ADR-0861), so a host syncing about
6,300 pages must hold one socket open for hours, and a host that sleeps or restarts its UI mid-sync
has to notice and resubmit.

## Decision

### Detach is the same batch on a background task

`knowledge_process_batch` accepts `detach: true`. The request is validated exactly as a connected
one (items, `--writable-groups`, the 1,000-item limit, `deadline_ms`), then the call returns
`{job_id, total}` and the batch runs on a spawned task. Without `detach` nothing changes.

The batch body is one function, `run_batch`, used by both paths, and the per-item entry and the
result body are built by the same code. A detached run therefore builds the graph and the result a
connected run of the same list builds; the integration test compares both under a deterministic
extractor. Ingest, ordering and commit are untouched.

The job's cancellation token is a child of the service's shutdown token, **not** of the request's,
so a disconnect (which cancels the request's token) does not touch it. `knowledge_job_cancel`
cancels it with the semantics of a disconnect today: the engine already awaits a commit in flight,
and unstarted items are `not_run`.

### The job record is in memory and is not recovered

A job is a record in `AppState.ingest_jobs`: `job_id`, `total`, `state`, the list-ordered entries
released so far, counts, `extraction_concurrency`, and the final fields. It is not written to the
WAL and does not survive a restart. This is cheap because resubmission is cheap: committed document
units are adopted (ADR-0998) and unchanged documents are no-ops (#858), so the host resubmits the
same list and only the unfinished work is redone. Persisting jobs would need a recovery protocol
(who resumes a job nobody is connected to, with which extractor configuration) for a saving that
resubmission already provides. Revisit only if resubmission proves too costly.

Entries are released in list order (item `i` once items `0..=i` have an outcome, the rule the
progress frames already use), appended once and never changed, so an index is a stable cursor.
An error entry is classified for the deadline (`-32006`) when it is built, so what a poller sees
mid-run is what the final result holds.

### Ids tell a lost job from an expired one without tombstones

An id is `ij-<instance>-<random>`, where `<instance>` is a per-process nonce. A well-formed id from
another process means the job was lost to a restart: `job_not_found` (`-32000`) with
`service_started_at`, so the host resubmits. A well-formed id from this process that is not in the
registry has expired (retention): invalid-params. A malformed id is invalid-params. The registry
keeps no record of ids it dropped.

### One running job per service, not per group

At most one detached job runs; a second call is refused with `ingest_job_running` and the running
`job_id`. The limit is per service because commits serialise on one write lock and one embedded
database whatever the group, the extractor pool is shared, and one batch can span groups, so a
per-group limit has no clean key and would only add parallelism the single-writer store cannot use.

This adds no refusal against other writers. A connected batch can run beside a detached one (its
commits queue on the write lock, and the N = 1 graph guarantee already assumes no other writer
commits meanwhile). A running job makes `knowledge_rebuild_from_wal` refuse with "write operations
in progress", as a connected batch does, because the run holds the active-write guard.

Finished records are kept for 1 hour and the last 16, as constants (no env variable). There is no
timer, so pruning runs when a job is registered, read or cancelled. A running record is never
pruned.

### Status, cancel and states

`knowledge_job_status` is a separate method, not a generalised `knowledge_rebuild_status`: that
method answers an unknown id with `Ok({"status":"not_found"})` (changing it would break consumers),
its record and `result` blob are rebuild-shaped, and it has no `cancelled` state or paging. The two
share only the `activity`/`job_id`/`progress` helper used by health and status.

`state` is `running`; `completed` (the run ended, even if items errored or the deadline fired:
`deadline_exceeded` and `success` carry that); `cancelled` (cancel or shutdown, and not every item
finished); or `failed` (the task panicked or was aborted: a drop guard marks it, because an
orphaned `running` record would block every later job). Entries stay readable in every state.
Entries page with a cursor whose position is the next index and whose shape hash includes the
`job_id`; a page is cut at an entry boundary at the reply-size ceiling (ADR-1034). `next_cursor` is
present while more entries exist or the job runs, so a poller keeps its place.

`knowledge_job_cancel` is idempotent: on a finished job it returns the final state with
`cancel_requested: false`. Cancelling a running job does not free the one-job slot at once: the
record stays `running` until `run_batch` returns, which waits for a commit in flight. A resubmit
sent in that window gets `ingest_job_running` naming the cancelled job, so a client polls
`knowledge_job_status` until the state leaves `running`. (Admitting a new job while a cancelled one
is still committing would put two batches on the write path, which the one-job rule exists to
prevent.) A cancel that races a run which then finishes every item leaves the job
`completed`. It is classified `Exempt` for `--writable-groups` (it stops work whose groups were
checked at submission and writes nothing); `knowledge_job_status` is `ReadOnly`. Both are allowed
while the service is degraded (they do not touch the database).

### Health: a detached job is `busy`

A detached job spends most of its time extracting, which does not hold the write lock, so
`health_check` consults the registry before the lock: `ok: true, healthy: false, state: "busy",
ready_for_reads: true, activity: "ingesting"`, with `job_id` and
`progress {done, total, elapsed_seconds}`. When a rebuild and an ingest job both run, the earlier
start is reported. `knowledge_status` gains the same three keys while any job runs.

The cost is that pollers gating on `healthy` see `busy` for the whole job. That follows ADR-0628
(`healthy` is "ready for writes", and a job is a writer) and ADR-0855 (`ok` and `ready_for_reads`
stay true), but it is observable, so it is called out in the changelog and operations guide.
Supervisors must not restart the service for it: a restart loses the job.

### Where detach is meaningful

`--connect` forwards `detach` to the daemon unchanged (the attached backend forwards params
verbatim, and the daemon owns the job, which is the point). A standalone `--mcp-stdio` process is
the session: it exits with its client, taking a job with it, so it refuses `detach: true` with
`-32602` (`detach_needs_socket_service`) rather than advertise a job that cannot outlive a
disconnect. The `knowledge_job_*` tools stay registered there.

### Shutdown

The job task holds `Arc<AppState>` and so the database. Its token cascades from the shutdown token,
and both shutdown tails call `ingest_jobs.drain(timeout)` after connections drain and before the
rebuild-job abort: the task is awaited (an in-flight commit finishes) and aborted only after the
timeout, so the database reaches refcount zero before its checkpoint destructor (ADR-0003/0017).

## Consequences

- A host starts a multi-hour sync, disconnects, and polls or resubmits; no client-side keep-alive.
- No storage, WAL or migration change. New surface: the `detach` param, two methods and MCP tools,
  the `detached_batch` feature, the `ingesting` activity, and two error reasons.
- There is no `IpcCall` telemetry event for a job's own duration (only for the start request).
  Known gap.
- Job records are memory: up to 16 finished jobs of 1,000 entries each, bounded by the retention
  above.
