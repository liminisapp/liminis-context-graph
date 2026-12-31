//! Detached ingest jobs (issue #1039, ADR-1039): the in-memory registry behind
//! `knowledge_process_batch` with `detach: true`, `knowledge_job_status` and
//! `knowledge_job_cancel`.
//!
//! A job is one background run of the same batch body a connected call runs
//! (`handlers::batch::run_batch`). It writes each list-ordered entry into its record as the entry is
//! released, so a poller sees outcomes grow in list order. Records are **not** persisted: a service
//! restart loses them, and the host resubmits the same batch (committed units are adopted,
//! ADR-0998; unchanged documents are no-ops, #858).
//!
//! Limits: at most one *running* job per service; finished records are kept for
//! [`FINISHED_JOB_TTL`] and at most [`FINISHED_JOB_MAX`] of them. There is no timer, so pruning
//! runs whenever a job is registered, read or cancelled.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::error::Error;

/// Tallies of entries by status.
#[derive(Debug, Clone, Copy, Default)]
pub struct BatchCounts {
    pub total: usize,
    pub ok: usize,
    pub error: usize,
    pub blocked: usize,
    pub not_run: usize,
}

impl BatchCounts {
    pub fn add(&mut self, entry: &Value) {
        match entry["status"].as_str() {
            Some("ok") => self.ok += 1,
            Some("error") => self.error += 1,
            Some("blocked") => self.blocked += 1,
            Some("not_run") => self.not_run += 1,
            _ => {}
        }
    }

    pub fn success(&self) -> bool {
        self.error == 0 && self.blocked == 0 && self.not_run == 0
    }

    pub fn to_json(self) -> Value {
        json!({
            "total": self.total, "ok": self.ok, "error": self.error,
            "blocked": self.blocked, "not_run": self.not_run,
        })
    }
}

/// How long a finished job record is kept.
pub const FINISHED_JOB_TTL: Duration = Duration::from_secs(60 * 60);
/// How many finished job records are kept (the most recently finished).
pub const FINISHED_JOB_MAX: usize = 16;

/// A job's lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Running,
    Completed,
    Cancelled,
    Failed,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            JobState::Running => "running",
            JobState::Completed => "completed",
            JobState::Cancelled => "cancelled",
            JobState::Failed => "failed",
        }
    }
}

struct IngestJob {
    job_id: String,
    total: usize,
    extraction_concurrency: usize,
    state: JobState,
    /// Entries in list order, appended once and never changed. `Arc`, so a status poll copies
    /// pointers under the registry lock and the bodies outside it.
    items: Vec<Arc<Value>>,
    counts: BatchCounts,
    /// Entries whose item was cut short (never started, or interrupted by a cancel), as reported
    /// by the batch body from the item's outcome.
    stopped: usize,
    started: Instant,
    started_at: chrono::DateTime<chrono::Utc>,
    finished: Option<Instant>,
    /// `success`, `duration_seconds` and (when set) `deadline_exceeded` of the final result.
    final_fields: Option<Value>,
    error: Option<String>,
    cancel_requested: bool,
    cancel: CancellationToken,
    handle: Option<JoinHandle<()>>,
}

impl IngestJob {
    fn elapsed_seconds(&self) -> f64 {
        self.finished
            .unwrap_or_else(Instant::now)
            .duration_since(self.started)
            .as_secs_f64()
    }
}

/// A running job's progress, for `health_check` and `knowledge_status`.
#[derive(Debug, Clone)]
pub struct RunningSummary {
    pub job_id: String,
    pub done: usize,
    pub total: usize,
    pub elapsed_seconds: f64,
    /// Wall-clock start, to order against a running rebuild (earliest start wins).
    pub started_at: chrono::DateTime<chrono::Utc>,
}

/// A consistent copy of a job's record for `knowledge_job_status`.
#[derive(Debug, Clone)]
pub struct JobSnapshot {
    pub job_id: String,
    pub state: JobState,
    pub total: usize,
    pub extraction_concurrency: usize,
    pub counts: BatchCounts,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub elapsed_seconds: f64,
    /// Number of entries released so far.
    pub released: usize,
    /// The requested slice of entries (`start..`, at most `limit`).
    pub entries: Vec<Arc<Value>>,
    pub final_fields: Option<Value>,
    pub error: Option<String>,
    pub cancel_requested: bool,
}

/// Result of `knowledge_job_cancel`.
#[derive(Debug, Clone, Copy)]
pub struct CancelOutcome {
    pub state: JobState,
    /// True while the job is still running and cancellation has been requested.
    pub cancel_requested: bool,
}

struct Inner {
    jobs: HashMap<String, IngestJob>,
}

/// The registry. One per [`crate::app_state::AppState`].
pub struct IngestJobs {
    instance: String,
    started_at: chrono::DateTime<chrono::Utc>,
    inner: Mutex<Inner>,
}

impl Default for IngestJobs {
    fn default() -> Self {
        Self {
            // A per-process nonce, so ids from an earlier process are recognisably foreign.
            instance: uuid::Uuid::new_v4().simple().to_string()[..8].to_string(),
            started_at: chrono::Utc::now(),
            inner: Mutex::new(Inner {
                jobs: HashMap::new(),
            }),
        }
    }
}

impl std::fmt::Debug for IngestJobs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IngestJobs")
            .field("instance", &self.instance)
            .finish_non_exhaustive()
    }
}

impl IngestJobs {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// When this service process started (reported with `job_not_found`).
    pub fn service_started_at(&self) -> String {
        self.started_at.to_rfc3339()
    }

    fn new_id(&self) -> String {
        format!(
            "ij-{}-{}",
            self.instance,
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        )
    }

    /// The error for a `job_id` that is not in the registry: invalid-params when the id is
    /// malformed or was issued by this process (so it has expired), `job_not_found` with the
    /// service start time when another process issued it (so the job was lost to a restart).
    fn missing(&self, job_id: &str) -> Error {
        let mut parts = job_id.splitn(3, '-');
        match (parts.next(), parts.next(), parts.next()) {
            (Some("ij"), Some(inst), Some(rand))
                if inst.len() == 8
                    && rand.len() == 12
                    && inst.chars().all(|c| c.is_ascii_hexdigit())
                    && rand.chars().all(|c| c.is_ascii_hexdigit()) =>
            {
                if inst == self.instance {
                    Error::InvalidArgument(format!(
                        "unknown or expired job_id {job_id:?}: finished jobs are kept for {} \
                         minutes and the last {FINISHED_JOB_MAX}",
                        FINISHED_JOB_TTL.as_secs() / 60
                    ))
                } else {
                    Error::JobNotFound {
                        job_id: job_id.to_string(),
                        service_started_at: self.service_started_at(),
                    }
                }
            }
            _ => Error::InvalidArgument(format!("unknown job_id {job_id:?}")),
        }
    }

    /// Drops finished records past their TTL, then the oldest finished ones past the count bound.
    /// A running record is never pruned.
    fn prune(inner: &mut Inner) {
        let now = Instant::now();
        inner.jobs.retain(|_, j| {
            j.state == JobState::Running
                || j.finished
                    .is_none_or(|f| now.duration_since(f) < FINISHED_JOB_TTL)
        });
        let mut finished: Vec<(Instant, String)> = inner
            .jobs
            .values()
            .filter(|j| j.state != JobState::Running)
            .map(|j| (j.finished.unwrap_or(j.started), j.job_id.clone()))
            .collect();
        if finished.len() > FINISHED_JOB_MAX {
            finished.sort();
            let excess = finished.len() - FINISHED_JOB_MAX;
            for (_, id) in finished.into_iter().take(excess) {
                inner.jobs.remove(&id);
            }
        }
    }

    /// Registers a new running job, or refuses when one is already running. The check and the
    /// registration happen under one lock, so two concurrent detached calls cannot both win.
    /// Returns the new id and the job's cancellation token (a child of `parent`, so shutdown
    /// cascades to it).
    pub fn start(
        &self,
        total: usize,
        extraction_concurrency: usize,
        parent: &CancellationToken,
    ) -> Result<(String, CancellationToken), Error> {
        let mut inner = self.lock();
        Self::prune(&mut inner);
        if let Some(running) = inner.jobs.values().find(|j| j.state == JobState::Running) {
            return Err(Error::IngestJobRunning {
                job_id: running.job_id.clone(),
            });
        }
        let job_id = self.new_id();
        let cancel = parent.child_token();
        inner.jobs.insert(
            job_id.clone(),
            IngestJob {
                job_id: job_id.clone(),
                total,
                extraction_concurrency,
                state: JobState::Running,
                items: Vec::with_capacity(total),
                counts: BatchCounts {
                    total,
                    ..Default::default()
                },
                stopped: 0,
                started: Instant::now(),
                started_at: chrono::Utc::now(),
                finished: None,
                final_fields: None,
                error: None,
                cancel_requested: false,
                cancel: cancel.clone(),
                handle: None,
            },
        );
        Ok((job_id, cancel))
    }

    /// Stores the task handle so shutdown can await it ([`IngestJobs::drain`]).
    pub fn set_handle(&self, job_id: &str, handle: JoinHandle<()>) {
        match self.lock().jobs.get_mut(job_id) {
            Some(j) if j.state == JobState::Running => j.handle = Some(handle),
            // Already finished (a very short run): nothing left to await.
            _ => {}
        }
    }

    /// Appends the next entry (list order). Called by the job task as entries are released.
    /// `stopped` says the item was cut short (never started, or interrupted by a cancel); it comes
    /// from the item's outcome, so the state does not depend on the entry's error text.
    pub fn push_entry(&self, job_id: &str, entry: &Value, stopped: bool) {
        // Cloned before the lock is taken: it is held only for pointer-sized work.
        let entry = Arc::new(entry.clone());
        if let Some(j) = self.lock().jobs.get_mut(job_id) {
            j.counts.add(&entry);
            j.stopped += usize::from(stopped);
            j.items.push(entry);
        }
    }

    /// Ends a job with the batch's final result body. `completed` unless cancellation was
    /// requested (or shutdown fired) and at least one item was stopped (`not_run`, or interrupted by
    /// the cancel): an item that errored or was blocked for its own reason still ran, so a cancel
    /// that lands after the last item does not change the state from `completed`.
    pub fn finish(&self, job_id: &str, body: &Value) {
        let mut inner = self.lock();
        let Some(j) = inner.jobs.get_mut(job_id) else {
            return;
        };
        if j.state != JobState::Running {
            return;
        }
        let success = body["success"].as_bool().unwrap_or(false);
        let mut fields = json!({
            "success": success,
            "duration_seconds": body["duration_seconds"],
        });
        if body["deadline_exceeded"].as_bool() == Some(true) {
            fields["deadline_exceeded"] = json!(true);
        }
        j.final_fields = Some(fields);
        // Stopped means an item never started (`not_run`) or was interrupted mid-extraction. An
        // item that errored or was blocked for its own reason still ran, so it does not make a
        // late cancel `cancelled`.
        let stopped = j.stopped > 0 || body["counts"]["not_run"].as_u64().unwrap_or(0) > 0;
        j.state = if j.cancel.is_cancelled() && stopped {
            JobState::Cancelled
        } else {
            JobState::Completed
        };
        j.finished = Some(Instant::now());
        j.handle = None;
        Self::prune(&mut inner);
    }

    /// Marks a still-running job `failed` (the task panicked or was aborted). Entries completed
    /// so far stay readable.
    pub fn fail(&self, job_id: &str, error: &str) {
        let mut inner = self.lock();
        let Some(j) = inner.jobs.get_mut(job_id) else {
            return;
        };
        if j.state != JobState::Running {
            return;
        }
        j.state = JobState::Failed;
        j.error = Some(error.to_string());
        j.finished = Some(Instant::now());
        j.handle = None;
    }

    /// Requests cancellation of a running job. Idempotent: on a finished job it reports the final
    /// state with `cancel_requested: false`. The check and the flag are set under the lock.
    pub fn cancel(&self, job_id: &str) -> Result<CancelOutcome, Error> {
        let mut inner = self.lock();
        Self::prune(&mut inner);
        let Some(j) = inner.jobs.get_mut(job_id) else {
            return Err(self.missing(job_id));
        };
        if j.state == JobState::Running {
            j.cancel_requested = true;
            j.cancel.cancel();
            return Ok(CancelOutcome {
                state: JobState::Running,
                cancel_requested: true,
            });
        }
        Ok(CancelOutcome {
            state: j.state,
            cancel_requested: false,
        })
    }

    /// A copy of the job's record with the entries from `start` (at most `limit` of them).
    pub fn snapshot(
        &self,
        job_id: &str,
        start: usize,
        limit: Option<usize>,
    ) -> Result<JobSnapshot, Error> {
        let mut inner = self.lock();
        Self::prune(&mut inner);
        let Some(j) = inner.jobs.get(job_id) else {
            return Err(self.missing(job_id));
        };
        let released = j.items.len();
        let from = start.min(released);
        let to = limit.map_or(released, |l| from.saturating_add(l).min(released));
        Ok(JobSnapshot {
            job_id: j.job_id.clone(),
            state: j.state,
            total: j.total,
            extraction_concurrency: j.extraction_concurrency,
            counts: j.counts,
            started_at: j.started_at,
            elapsed_seconds: j.elapsed_seconds(),
            released,
            entries: j.items[from..to].to_vec(), // Arc clones: pointer copies
            final_fields: j.final_fields.clone(),
            error: j.error.clone(),
            cancel_requested: j.cancel_requested,
        })
    }

    /// The running job's progress, if any.
    ///
    /// Takes the registry lock rather than `try_lock`: every holder does pointer-sized work only
    /// (entries are `Arc`s, cloned outside the lock), so the wait is microseconds, and a
    /// `try_lock` miss would make `health_check` report a running job as absent, and so
    /// `healthy`, for that call (ADR-0628/0855).
    pub fn running_summary(&self) -> Option<RunningSummary> {
        let inner = self.lock();
        inner
            .jobs
            .values()
            .find(|j| j.state == JobState::Running)
            .map(|j| RunningSummary {
                job_id: j.job_id.clone(),
                done: j.items.len(),
                total: j.total,
                elapsed_seconds: j.elapsed_seconds(),
                started_at: j.started_at,
            })
    }

    /// Shutdown: awaits running job tasks so an in-flight commit finishes (their tokens are
    /// children of the service's shutdown token, already cancelled), then aborts any that outlast
    /// `timeout`, so the database is released before its checkpoint destructor (ADR-0003/0017).
    pub async fn drain(&self, timeout: Duration) {
        let handles: Vec<JoinHandle<()>> = {
            let mut inner = self.lock();
            inner
                .jobs
                .values_mut()
                .filter_map(|j| j.handle.take())
                .collect()
        };
        for mut h in handles {
            if tokio::time::timeout(timeout, &mut h).await.is_err() {
                h.abort();
                let _ = h.await;
            }
        }
    }
}

/// Held by a job task: when dropped without [`JobGuard::disarm`] (a panic, or the task aborted),
/// it marks the job `failed` so an orphaned `running` record can never block later jobs.
pub struct JobGuard<'a> {
    jobs: &'a IngestJobs,
    job_id: String,
    armed: bool,
}

impl<'a> JobGuard<'a> {
    pub fn new(jobs: &'a IngestJobs, job_id: String) -> Self {
        Self {
            jobs,
            job_id,
            armed: true,
        }
    }

    pub fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for JobGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.jobs.fail(
                &self.job_id,
                "the job task ended unexpectedly (panic or abort)",
            );
        }
    }
}

#[cfg(test)]
mod tests {
    // #1021 / ADR-1021: the paused-clock test below needs tokio's `test-util`, a cargo feature
    // (`paused-time-tests`) rather than a dev-dependency. Without it, it compiles out.
    #[cfg(not(feature = "paused-time-tests"))]
    #[test]
    #[ignore = "paused-time tests need --features paused-time-tests (scripts/cargo-test-all.sh)"]
    fn paused_time_tests_need_the_feature() {}

    use super::*;

    fn entry(i: usize, status: &str) -> Value {
        json!({"index": i, "kind": "chunk", "status": status})
    }

    /// Paused-clock tests (#1021 / ADR-1021, #1058): selected by CI with the `::paused_time::`
    /// filter, so every `start_paused` test lives in this module.
    #[cfg(feature = "paused-time-tests")]
    mod paused_time {
        use super::*;

        #[tokio::test(start_paused = true)]
        async fn finished_jobs_expire_after_the_ttl() {
            let jobs = IngestJobs::default();
            let root = CancellationToken::new();
            let (id, _) = jobs.start(1, 1, &root).unwrap();
            jobs.finish(&id, &json!({"success": true, "duration_seconds": 0.0}));
            tokio::time::advance(FINISHED_JOB_TTL + Duration::from_secs(1)).await;
            assert!(matches!(
                jobs.snapshot(&id, 0, None),
                Err(Error::InvalidArgument(_))
            ));
        }
    }

    #[test]
    fn second_start_is_refused_naming_the_running_job() {
        let jobs = IngestJobs::default();
        let root = CancellationToken::new();
        let (id, _) = jobs.start(3, 4, &root).unwrap();
        match jobs.start(1, 1, &root) {
            Err(Error::IngestJobRunning { job_id }) => assert_eq!(job_id, id),
            other => panic!("expected IngestJobRunning, got {other:?}"),
        }
        jobs.finish(&id, &json!({"success": true, "duration_seconds": 1.0}));
        assert!(
            jobs.start(1, 1, &root).is_ok(),
            "a finished job frees the slot"
        );
    }

    #[test]
    fn entries_append_in_order_and_page() {
        let jobs = IngestJobs::default();
        let (id, _) = jobs.start(3, 4, &CancellationToken::new()).unwrap();
        jobs.push_entry(&id, &entry(0, "ok"), false);
        jobs.push_entry(&id, &entry(1, "error"), false);
        let s = jobs.snapshot(&id, 0, None).unwrap();
        assert_eq!(s.state, JobState::Running);
        assert_eq!(s.released, 2);
        assert_eq!((s.counts.ok, s.counts.error), (1, 1));
        let s = jobs.snapshot(&id, 1, Some(1)).unwrap();
        assert_eq!(s.entries.len(), 1);
        assert_eq!(s.entries[0]["index"], 1);
        let s = jobs.snapshot(&id, 9, None).unwrap();
        assert!(s.entries.is_empty());
    }

    #[test]
    fn id_classification() {
        let jobs = IngestJobs::default();
        let other = IngestJobs::default();
        let (foreign, _) = other.start(1, 1, &CancellationToken::new()).unwrap();
        assert!(matches!(
            jobs.snapshot(&foreign, 0, None),
            Err(Error::JobNotFound { .. })
        ));
        let (mine, _) = jobs.start(1, 1, &CancellationToken::new()).unwrap();
        jobs.finish(&mine, &json!({"success": true, "duration_seconds": 0.0}));
        // Same instance, absent from the map: expired.
        let expired = format!("ij-{}-{}", jobs.instance, "0".repeat(12));
        assert!(matches!(
            jobs.snapshot(&expired, 0, None),
            Err(Error::InvalidArgument(_))
        ));
        for bad in ["", "nope", "ij-xx-yy", "ij-1234-5678"] {
            assert!(matches!(
                jobs.snapshot(bad, 0, None),
                Err(Error::InvalidArgument(_))
            ));
        }
    }

    #[test]
    fn finished_jobs_are_bounded_by_count() {
        let jobs = IngestJobs::default();
        let root = CancellationToken::new();
        let mut ids = Vec::new();
        for _ in 0..(FINISHED_JOB_MAX + 3) {
            let (id, _) = jobs.start(1, 1, &root).unwrap();
            jobs.finish(&id, &json!({"success": true, "duration_seconds": 0.0}));
            ids.push(id);
        }
        assert!(jobs.snapshot(&ids[0], 0, None).is_err(), "oldest pruned");
        assert!(jobs.snapshot(ids.last().unwrap(), 0, None).is_ok());
    }

    #[test]
    fn running_job_is_never_pruned() {
        let jobs = IngestJobs::default();
        let (id, _) = jobs.start(1, 1, &CancellationToken::new()).unwrap();
        assert!(jobs.running_summary().is_some());
        assert!(jobs.snapshot(&id, 0, None).is_ok());
    }

    #[test]
    fn cancel_is_idempotent_and_reports_final_state() {
        let jobs = IngestJobs::default();
        let (id, token) = jobs.start(2, 1, &CancellationToken::new()).unwrap();
        let c = jobs.cancel(&id).unwrap();
        assert!(c.cancel_requested);
        assert_eq!(c.state, JobState::Running);
        assert!(token.is_cancelled());
        assert!(jobs.cancel(&id).unwrap().cancel_requested, "twice is fine");
        jobs.finish(&id, &unfinished_body());
        let c = jobs.cancel(&id).unwrap();
        assert!(!c.cancel_requested);
        assert_eq!(c.state, JobState::Cancelled);
        assert!(jobs.cancel("nope").is_err());
    }

    #[test]
    fn cancel_racing_a_fully_successful_run_stays_completed() {
        let jobs = IngestJobs::default();
        let (id, _) = jobs.start(1, 1, &CancellationToken::new()).unwrap();
        jobs.cancel(&id).unwrap();
        jobs.finish(&id, &json!({"success": true, "duration_seconds": 0.1}));
        assert_eq!(
            jobs.snapshot(&id, 0, None).unwrap().state,
            JobState::Completed
        );
    }

    #[test]
    fn cancel_after_the_last_item_with_an_earlier_failure_stays_completed() {
        // Every item ran (one of them errored), so nothing is left to resubmit: not `cancelled`.
        let jobs = IngestJobs::default();
        let (id, _) = jobs.start(2, 1, &CancellationToken::new()).unwrap();
        jobs.cancel(&id).unwrap();
        jobs.finish(
            &id,
            &json!({
                "success": false, "duration_seconds": 0.1,
                "counts": {"total": 2, "ok": 1, "error": 1, "blocked": 0, "not_run": 0},
            }),
        );
        assert_eq!(
            jobs.snapshot(&id, 0, None).unwrap().state,
            JobState::Completed
        );
    }

    #[test]
    fn cancel_that_interrupted_an_item_is_cancelled() {
        let jobs = IngestJobs::default();
        let (id, _) = jobs.start(1, 1, &CancellationToken::new()).unwrap();
        // The entry's text is irrelevant: the batch body says the item was cut short.
        jobs.push_entry(
            &id,
            &json!({"index": 0, "kind": "document", "status": "error",
                    "error": {"code": -32000, "message": "anything"}}),
            true,
        );
        jobs.cancel(&id).unwrap();
        jobs.finish(
            &id,
            &json!({
                "success": false, "duration_seconds": 0.1,
                "counts": {"total": 1, "ok": 0, "error": 1, "blocked": 0, "not_run": 0},
            }),
        );
        assert_eq!(
            jobs.snapshot(&id, 0, None).unwrap().state,
            JobState::Cancelled
        );
    }

    /// A final body whose run was stopped before every item started.
    fn unfinished_body() -> Value {
        json!({
            "success": false, "duration_seconds": 0.1,
            "counts": {"total": 2, "ok": 1, "error": 0, "blocked": 0, "not_run": 1},
        })
    }

    #[test]
    fn shutdown_token_cascades_to_the_job() {
        let jobs = IngestJobs::default();
        let root = CancellationToken::new();
        let (id, token) = jobs.start(2, 1, &root).unwrap();
        root.cancel();
        assert!(token.is_cancelled());
        jobs.finish(&id, &unfinished_body());
        assert_eq!(
            jobs.snapshot(&id, 0, None).unwrap().state,
            JobState::Cancelled
        );
    }

    #[test]
    fn dropped_guard_fails_the_job_and_frees_the_slot() {
        let jobs = IngestJobs::default();
        let root = CancellationToken::new();
        let (id, _) = jobs.start(2, 1, &root).unwrap();
        jobs.push_entry(&id, &entry(0, "ok"), false);
        drop(JobGuard::new(&jobs, id.clone()));
        let s = jobs.snapshot(&id, 0, None).unwrap();
        assert_eq!(s.state, JobState::Failed);
        assert!(s.error.is_some());
        assert_eq!(s.entries.len(), 1, "entries so far stay readable");
        assert!(jobs.start(1, 1, &root).is_ok());
    }

    #[test]
    fn disarmed_guard_leaves_the_state_alone() {
        let jobs = IngestJobs::default();
        let (id, _) = jobs.start(1, 1, &CancellationToken::new()).unwrap();
        let g = JobGuard::new(&jobs, id.clone());
        jobs.finish(&id, &json!({"success": true, "duration_seconds": 0.0}));
        g.disarm();
        assert_eq!(
            jobs.snapshot(&id, 0, None).unwrap().state,
            JobState::Completed
        );
    }

    #[tokio::test]
    async fn drain_awaits_then_aborts() {
        let jobs = IngestJobs::default();
        let (id, _) = jobs.start(1, 1, &CancellationToken::new()).unwrap();
        let h = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        });
        jobs.set_handle(&id, h);
        jobs.drain(Duration::from_millis(50)).await;
        // Handle was taken and aborted; draining again is a no-op.
        jobs.drain(Duration::from_millis(50)).await;
    }
}
