### Upgrade notes

- **`health_check` is `busy` for the whole of a detached ingest job (#1039).** Not **BREAKING**, but
  observable: while a job started with `knowledge_process_batch` `detach: true` runs (possibly hours),
  `health_check` answers `ok: true, healthy: false, state: "busy", ready_for_reads: true,
  activity: "ingesting"` with `job_id` and `progress {done, total, elapsed_seconds}`, even while the
  job is only extracting and the write lock is free. `knowledge_status` carries the same `activity`,
  `job_id` and `progress` while a rebuild or ingest job runs. Raw-socket clients, the liminis Electron
  app (`graphiti_service.py`) and supervisors that gate on `healthy` before sending writes keep
  waiting, as for a rebuild; probes that gate on `ok` or `ready_for_reads` are unaffected. Nothing
  changes unless a client opts in with `detach`. Do not restart the service for `busy`: a restart
  loses the job. `activity` gains the value `ingesting`; clients that switch on it should tolerate it.

### Added

- **Detached `knowledge_process_batch`: a job id, status and cancel that survive a disconnect (#1039,
  implements #925).** With `detach: true` the call validates the request as before, returns
  `{job_id, total}` at once and runs the batch in the background; a disconnect does not cancel it.
  Without `detach` nothing changes. A detached run builds the same graph and result as a connected
  run of the same list. Feature string `detached_batch`.
  - `knowledge_job_status` (read) returns `state` (`running`, `completed`, `cancelled`, `failed`),
    `counts`, `extraction_concurrency`, the entries completed so far in list order (paged with
    `cursor` / `next_cursor`) and, once finished, `success`, `duration_seconds` and
    `deadline_exceeded`.
  - `knowledge_job_cancel` (write) stops a running job as a disconnect stops a connected batch: a
    commit in flight finishes, unstarted items are `not_run`. The job keeps the one-job slot until
    that commit ends, so poll `knowledge_job_status` until `state` leaves `running` before
    resubmitting.
  - One detached job runs per service; a second is refused (`-32000`, `reason: "ingest_job_running"`,
    the running `job_id`). Finished records are kept 1 hour, the last 16.
  - Jobs live in memory. After a restart the old id gives `job_not_found` with `service_started_at`;
    resubmit the same batch (committed units are adopted, unchanged documents are no-ops).
  - Over `--connect` `detach` is forwarded to the daemon; a standalone `--mcp-stdio` process refuses
    it (`-32602`) because it exits with its client.
  - New MCP tools `knowledge_job_status` and `knowledge_job_cancel` (64 in total); published params
    and result schemas for both, and `knowledge_process_batch`'s result schema becomes a union with
    the `{job_id, total}` reply. See [ADR-1039](docs/adr/1039-detached-ingest-jobs.md).
