//! The ordered-commit ingest engine (issue #1006, ADR-1006).
//!
//! Runs the extraction half of several ingest units at once ([`crate::episode::extract_episode`]
//! reads no committed graph state) while resolving and committing them one at a time, in
//! submission order. The graph is then the one a serial (N = 1) run of the same list builds.
//!
//! A *job* is one ingest request — a document or a chunk. It has a plan step (reads the baseline
//! it will diff against), a list of units (the extractions), a per-unit commit and a finish (the
//! document's revision commit). The engine:
//!
//! * plans jobs strictly in list order, never further than `N` jobs ahead of the oldest unfinished
//!   one, and never before every earlier job it conflicts with (same document / `chunk_id`) has
//!   finished — so a conflicting job's plan reads what its predecessor committed;
//! * starts extractions strictly in (job, unit) order, at most `N` started-but-uncommitted at a
//!   time. A slot is taken when an extraction starts and released when that unit's commit ends, so
//!   N = 1 is exactly serial and the oldest uncommitted unit can always get a slot (no deadlock);
//! * commits strictly in (job, unit) order, one at a time, running a job's finish after its last
//!   unit and before the next job's first;
//! * fails a job at its earliest failing unit in order, cancels its remaining extractions, and
//!   blocks later jobs that conflict with it — transitively — while unrelated jobs continue.
//!
//! One task, no `spawn`: dropping the engine future stops every in-flight extraction (FR-006).
//! A commit already in flight is awaited to completion on cancellation, never dropped half-done.

use std::any::Any;
use std::sync::Arc;

use futures::future::BoxFuture;
use futures::stream::{FuturesUnordered, StreamExt};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::error::Error;

/// Opaque output of one extraction, handed back to the job's `commit`.
pub type Extracted = Box<dyn Any + Send>;

/// Default extractions in flight: the sidecar pool size (ADR-0039/0042).
pub const DEFAULT_EXTRACTION_CONCURRENCY: usize = 4;
/// Upper bound on the concurrency (a typo must not open hundreds of provider connections).
pub const MAX_EXTRACTION_CONCURRENCY: usize = 32;

/// Parses `LCG_EXTRACTION_CONCURRENCY`: absent or unparseable falls back to the default (the
/// latter with a stderr line); a value below 1 is 1; above the maximum is the maximum.
pub fn parse_concurrency_env(raw: Option<&str>) -> usize {
    parse_concurrency_var(
        "LCG_EXTRACTION_CONCURRENCY",
        raw,
        DEFAULT_EXTRACTION_CONCURRENCY,
        MAX_EXTRACTION_CONCURRENCY,
    )
}

/// Parses a concurrency environment variable named `var_name` (issue #1012 shares this with
/// `LCG_CONSOLIDATION_CONCURRENCY`): absent is `default`; unparseable is `default` with a stderr
/// line naming the variable; otherwise the value clamped to `1..=max`.
pub fn parse_concurrency_var(
    var_name: &str,
    raw: Option<&str>,
    default: usize,
    max: usize,
) -> usize {
    match raw {
        None => default,
        Some(v) => match v.trim().parse::<i64>() {
            Ok(n) => n.clamp(1, max as i64) as usize,
            Err(_) => {
                eprintln!(
                    "liminis-context-graph: {var_name}={v:?} is not an integer; \
                     using default {default}"
                );
                default
            }
        },
    }
}

/// The effective concurrency: the request's value, else `LCG_EXTRACTION_CONCURRENCY`, else the
/// default; never below 1 or above the maximum.
pub fn resolve_concurrency(requested: Option<usize>) -> usize {
    match requested {
        Some(n) => n.clamp(1, MAX_EXTRACTION_CONCURRENCY),
        None => parse_concurrency_env(std::env::var("LCG_EXTRACTION_CONCURRENCY").ok().as_deref()),
    }
}

/// What a job conflicts on. Two jobs conflict when committing one must happen-before planning the
/// other for the result to equal a serial run.
#[derive(Debug, Clone, Default)]
pub struct JobKeys {
    /// `(group, doc_id)` of a document job.
    pub document: Option<(String, String)>,
    /// `(group, chunk_id)` of a chunk job.
    pub chunk: Option<(String, String)>,
    /// `(group, doc_id)` a chunk job is attributed to.
    pub chunk_doc: Option<(String, String)>,
}

impl JobKeys {
    /// Chunks that share a `doc_id` but differ in `chunk_id` do not conflict; a chunk and a
    /// document of the same `doc_id` do (they meet in `origins_for_doc` and supersession).
    pub fn conflicts(&self, other: &JobKeys) -> bool {
        fn eq(a: &Option<(String, String)>, b: &Option<(String, String)>) -> bool {
            matches!((a, b), (Some(x), Some(y)) if x == y)
        }
        eq(&self.chunk, &other.chunk)
            || eq(&self.document, &other.document)
            || eq(&self.document, &other.chunk_doc)
            || eq(&self.chunk_doc, &other.document)
    }
}

/// A job's plan: which units need an extraction, or a result that needs none.
pub struct JobPlan {
    /// One entry per unit, in order: `true` when the unit is extracted (takes a slot), `false`
    /// when it is a pass-through step (adopted unit) that is only committed.
    pub units: Vec<bool>,
    /// A complete result needing no units, no commit and no finish (an unchanged resubmission).
    pub immediate: Option<Value>,
}

/// One ingest request, as the engine drives it.
pub trait OrderedJob: Send + Sync + 'static {
    fn keys(&self) -> JobKeys;
    /// Reads the baseline and decides the units. Runs after every earlier conflicting job ended.
    fn plan(self: Arc<Self>) -> BoxFuture<'static, Result<JobPlan, Error>>;
    /// Extracts unit `unit` (graph-free). `idle` is true when every earlier unit has committed,
    /// so a graph pre-check may run now exactly as in a serial run.
    fn extract(
        self: Arc<Self>,
        unit: usize,
        idle: bool,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<Extracted, Error>>;
    /// Resolves and commits unit `unit`; `None` for a pass-through unit.
    fn commit(
        self: Arc<Self>,
        unit: usize,
        extracted: Option<Extracted>,
    ) -> BoxFuture<'static, Result<(), Error>>;
    /// Runs after the last unit committed; returns the job's result.
    fn finish(self: Arc<Self>) -> BoxFuture<'static, Result<Value, Error>>;
    /// True when `finish` writes nothing (it only returns what the unit commits stored), so a job
    /// whose units all committed is still finished after a cancel or deadline and reported `Ok`:
    /// its writes are in the graph. A document's finish is its revision commit, so it is not.
    fn finish_is_read_only(&self) -> bool {
        false
    }
}

/// How one job ended.
#[derive(Debug)]
pub enum ItemOutcome {
    Ok(Value),
    Err(Error),
    /// Not committed: an earlier job it conflicts with (`by`, a list index) failed.
    Blocked {
        by: usize,
    },
    /// Never started (the run was cancelled first).
    NotRun,
}

impl ItemOutcome {
    pub fn is_ok(&self) -> bool {
        matches!(self, ItemOutcome::Ok(_))
    }
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
enum St {
    Waiting,
    Planning,
    Active,
    Done,
}

struct Slot {
    /// Dropped when the job ends, so what it holds (the document lock) is released.
    job: Option<Arc<dyn OrderedJob>>,
    keys: JobKeys,
    st: St,
    token: CancellationToken,
    needs: Vec<bool>,
    started: Vec<bool>,
    results: Vec<Option<Result<Extracted, Error>>>,
    next_commit: usize,
    /// First unit whose extraction failed: later units start nothing more.
    stop_after: Option<usize>,
    outcome: Option<ItemOutcome>,
    /// For a failed/blocked job: the list index of the root failure.
    root: Option<usize>,
}

enum Event {
    Planned(usize, Result<JobPlan, Error>),
    Extracted(usize, usize, Result<Extracted, Error>),
}

enum Commit {
    Unit(usize, usize),
    Finish(usize),
}

type CommitFut = BoxFuture<'static, (Commit, Result<Value, Error>)>;

/// Runs `jobs` and returns one outcome per job, in list order. `on_done` is called as each job
/// reaches its outcome (in finalisation order, which is list order for successes).
pub async fn run(
    jobs: Vec<Arc<dyn OrderedJob>>,
    concurrency: usize,
    cancel: CancellationToken,
    mut on_done: impl FnMut(usize, &ItemOutcome),
) -> Vec<ItemOutcome> {
    let n = concurrency.max(1);
    let mut slots: Vec<Slot> = jobs
        .into_iter()
        .map(|job| Slot {
            keys: job.keys(),
            job: Some(job),
            st: St::Waiting,
            token: cancel.child_token(),
            needs: Vec::new(),
            started: Vec::new(),
            results: Vec::new(),
            next_commit: 0,
            stop_after: None,
            outcome: None,
            root: None,
        })
        .collect();
    let total = slots.len();
    let mut events: FuturesUnordered<BoxFuture<'static, Event>> = FuturesUnordered::new();
    let mut commit_fut: Option<CommitFut> = None;
    let mut planning = false;
    let mut slots_used = 0usize;
    let mut cursor = 0usize; // first job without an outcome

    // Records `outcome` for job `j`, releasing what it held.
    fn finalize(
        slots: &mut [Slot],
        j: usize,
        outcome: ItemOutcome,
        root: Option<usize>,
        slots_used: &mut usize,
        on_done: &mut impl FnMut(usize, &ItemOutcome),
    ) {
        let s = &mut slots[j];
        if s.outcome.is_some() {
            return;
        }
        // Units started but not committed give their slots back.
        let held = (s.next_commit..s.needs.len())
            .filter(|&u| s.needs[u] && s.started[u])
            .count();
        *slots_used = slots_used.saturating_sub(held);
        s.token.cancel();
        s.job = None;
        s.st = St::Done;
        s.results.clear();
        s.root = root;
        on_done(j, &outcome);
        s.outcome = Some(outcome);
    }

    loop {
        while cursor < total && slots[cursor].outcome.is_some() {
            cursor += 1;
        }
        if cursor >= total && commit_fut.is_none() {
            break;
        }
        if cancel.is_cancelled() {
            break;
        }

        // ── Admission: plan the next job in list order ───────────────────────────────────────
        // Only the first Waiting job is eligible, and only within N jobs of the oldest
        // unfinished one.
        if !planning {
            if let Some(j) = (cursor..total).find(|&k| slots[k].st == St::Waiting) {
                if j < cursor + n {
                    // Earlier conflicting jobs: wait for them, or be blocked by a failure.
                    let mut wait = false;
                    let mut blocked_by = None;
                    for i in 0..j {
                        if slots[i].keys.conflicts(&slots[j].keys) {
                            match &slots[i].outcome {
                                None => wait = true,
                                Some(ItemOutcome::Ok(_)) => {}
                                Some(_) => {
                                    blocked_by = Some(slots[i].root.unwrap_or(i));
                                    break;
                                }
                            }
                        }
                    }
                    if let Some(by) = blocked_by {
                        finalize(
                            &mut slots,
                            j,
                            ItemOutcome::Blocked { by },
                            Some(by),
                            &mut slots_used,
                            &mut on_done,
                        );
                        continue;
                    }
                    if !wait {
                        slots[j].st = St::Planning;
                        planning = true;
                        let job = Arc::clone(slots[j].job.as_ref().expect("live job"));
                        events.push(Box::pin(async move { Event::Planned(j, job.plan().await) }));
                    }
                }
            }
        }

        // ── Start extractions strictly in (job, unit) order ──────────────────────────────────
        #[allow(clippy::needless_range_loop)]
        'start: for j in cursor..total {
            match slots[j].st {
                St::Done => continue,
                St::Active => {}
                _ => break 'start,
            }
            for u in 0..slots[j].needs.len() {
                if !slots[j].needs[u] || slots[j].started[u] {
                    continue;
                }
                if slots[j].stop_after.is_some_and(|s| u > s) {
                    break;
                }
                if slots_used >= n {
                    break 'start;
                }
                slots_used += 1;
                slots[j].started[u] = true;
                let idle = j == cursor && slots[j].next_commit == u && commit_fut.is_none();
                let job = Arc::clone(slots[j].job.as_ref().expect("live job"));
                let tok = slots[j].token.clone();
                events.push(Box::pin(async move {
                    let r = tokio::select! {
                        r = job.extract(u, idle, tok.clone()) => r,
                        _ = tok.cancelled() => Err(Error::Cancelled),
                    };
                    Event::Extracted(j, u, r)
                }));
            }
        }

        // ── Commit the next unit (or finish) of the oldest unfinished job ───────────────────
        if commit_fut.is_none() && cursor < total && slots[cursor].st == St::Active {
            let j = cursor;
            let u = slots[j].next_commit;
            if u >= slots[j].needs.len() {
                let job = Arc::clone(slots[j].job.as_ref().expect("live job"));
                commit_fut = Some(Box::pin(
                    async move { (Commit::Finish(j), job.finish().await) },
                ));
            } else if !slots[j].needs[u] {
                let job = Arc::clone(slots[j].job.as_ref().expect("live job"));
                commit_fut = Some(Box::pin(async move {
                    (
                        Commit::Unit(j, u),
                        job.commit(u, None).await.map(|_| Value::Null),
                    )
                }));
            } else if let Some(r) = slots[j].results[u].take() {
                match r {
                    Ok(x) => {
                        let job = Arc::clone(slots[j].job.as_ref().expect("live job"));
                        commit_fut = Some(Box::pin(async move {
                            (
                                Commit::Unit(j, u),
                                job.commit(u, Some(x)).await.map(|_| Value::Null),
                            )
                        }));
                    }
                    Err(e) => {
                        finalize(
                            &mut slots,
                            j,
                            ItemOutcome::Err(e),
                            Some(j),
                            &mut slots_used,
                            &mut on_done,
                        );
                        continue;
                    }
                }
            }
        }

        if events.is_empty() && commit_fut.is_none() {
            // Nothing in flight and nothing startable: only unreachable states get here.
            break;
        }

        // ── Wait for the next thing to happen ────────────────────────────────────────────────
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            (c, res) = async {
                match commit_fut.as_mut() {
                    Some(f) => f.await,
                    None => std::future::pending().await,
                }
            } => {
                commit_fut = None;
                match c {
                    Commit::Unit(j, u) => match res {
                        Ok(_) => {
                            if slots[j].needs[u] {
                                slots_used = slots_used.saturating_sub(1);
                            }
                            slots[j].next_commit = u + 1;
                        }
                        Err(e) => finalize(
                            &mut slots, j, ItemOutcome::Err(e), Some(j), &mut slots_used, &mut on_done,
                        ),
                    },
                    Commit::Finish(j) => match res {
                        Ok(v) => finalize(
                            &mut slots, j, ItemOutcome::Ok(v), None, &mut slots_used, &mut on_done,
                        ),
                        Err(e) => finalize(
                            &mut slots, j, ItemOutcome::Err(e), Some(j), &mut slots_used, &mut on_done,
                        ),
                    },
                }
            }
            Some(ev) = events.next(), if !events.is_empty() => match ev {
                Event::Planned(j, res) => {
                    planning = false;
                    match res {
                        Ok(plan) => {
                            if let Some(v) = plan.immediate {
                                finalize(&mut slots, j, ItemOutcome::Ok(v), None, &mut slots_used, &mut on_done);
                            } else {
                                let k = plan.units.len();
                                let s = &mut slots[j];
                                s.needs = plan.units;
                                s.started = vec![false; k];
                                s.results = (0..k).map(|_| None).collect();
                                s.st = St::Active;
                            }
                        }
                        Err(e) => finalize(
                            &mut slots, j, ItemOutcome::Err(e), Some(j), &mut slots_used, &mut on_done,
                        ),
                    }
                }
                Event::Extracted(j, u, res) => {
                    let s = &mut slots[j];
                    if s.st == St::Active && s.next_commit <= u {
                        if res.is_err() {
                            s.stop_after = Some(s.stop_after.map_or(u, |x| x.min(u)));
                        }
                        s.results[u] = Some(res);
                    }
                }
            },
        }
    }

    // Cancelled (or stuck): let a commit already in flight finish — it is never dropped
    // half-done — then close out everything that has no outcome.
    if let Some(f) = commit_fut.take() {
        let (c, res) = f.await;
        match c {
            Commit::Unit(j, u) => match res {
                Ok(_) => {
                    if slots[j].needs[u] {
                        slots_used = slots_used.saturating_sub(1);
                    }
                    slots[j].next_commit = u + 1;
                }
                Err(e) => finalize(
                    &mut slots,
                    j,
                    ItemOutcome::Err(e),
                    Some(j),
                    &mut slots_used,
                    &mut on_done,
                ),
            },
            Commit::Finish(j) => match res {
                Ok(v) => finalize(
                    &mut slots,
                    j,
                    ItemOutcome::Ok(v),
                    None,
                    &mut slots_used,
                    &mut on_done,
                ),
                Err(e) => finalize(
                    &mut slots,
                    j,
                    ItemOutcome::Err(e),
                    Some(j),
                    &mut slots_used,
                    &mut on_done,
                ),
            },
        }
    }
    drop(events);
    let cancelled = cancel.is_cancelled();
    // A job whose units all committed and whose finish only reads back their result is complete:
    // report it as the success it is, not as cancelled (its writes are already in the graph).
    for j in 0..total {
        let s = &slots[j];
        if s.outcome.is_some() || s.st != St::Active || s.next_commit < s.needs.len() {
            continue;
        }
        let Some(job) = s.job.as_ref().map(Arc::clone) else {
            continue;
        };
        if !job.finish_is_read_only() {
            continue;
        }
        let o = match job.finish().await {
            Ok(v) => ItemOutcome::Ok(v),
            Err(e) => ItemOutcome::Err(e),
        };
        let root = (!o.is_ok()).then_some(j);
        finalize(&mut slots, j, o, root, &mut slots_used, &mut on_done);
    }
    for j in 0..total {
        if slots[j].outcome.is_none() {
            let o = match (cancelled, slots[j].st) {
                (true, St::Waiting) => ItemOutcome::NotRun,
                (true, _) => ItemOutcome::Err(Error::Cancelled),
                (false, _) => ItemOutcome::Err(Error::Ipc(
                    "ordered ingest stalled: no job could make progress".to_string(),
                )),
            };
            finalize(&mut slots, j, o, Some(j), &mut slots_used, &mut on_done);
        }
    }
    slots
        .into_iter()
        .map(|s| s.outcome.unwrap_or(ItemOutcome::NotRun))
        .collect()
}

#[cfg(test)]
mod tests {
    // #1021 / ADR-1021: the paused-time tests below need tokio's `test-util`, which is a cargo
    // feature (`paused-time-tests`) rather than a dev-dependency so it cannot change the test
    // build's feature set. Without it they compile out and helpers used only by them are unused.
    #![cfg_attr(not(feature = "paused-time-tests"), allow(dead_code, unused_imports))]

    #[cfg(not(feature = "paused-time-tests"))]
    #[test]
    #[ignore = "paused-time tests need --features paused-time-tests (scripts/cargo-test-all.sh)"]
    fn paused_time_tests_need_the_feature() {}

    use super::*;

    #[test]
    fn concurrency_env_parsing() {
        assert_eq!(parse_concurrency_env(None), 4);
        assert_eq!(parse_concurrency_env(Some("8")), 8);
        assert_eq!(parse_concurrency_env(Some(" 2 ")), 2);
        assert_eq!(parse_concurrency_env(Some("0")), 1);
        assert_eq!(parse_concurrency_env(Some("-3")), 1);
        assert_eq!(
            parse_concurrency_env(Some("9999")),
            MAX_EXTRACTION_CONCURRENCY
        );
        assert_eq!(parse_concurrency_env(Some("lots")), 4);
        assert_eq!(resolve_concurrency(Some(0)), 1);
        assert_eq!(resolve_concurrency(Some(6)), 6);
    }

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;

    /// A job whose per-unit extraction delay and failures are scripted.
    struct Fake {
        id: usize,
        keys: JobKeys,
        delays: Vec<u64>,
        fail_extract: Option<usize>,
        fail_commit: Option<usize>,
        log: Arc<Mutex<Vec<String>>>,
        inflight: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
    }

    impl OrderedJob for Fake {
        fn keys(&self) -> JobKeys {
            self.keys.clone()
        }
        fn plan(self: Arc<Self>) -> BoxFuture<'static, Result<JobPlan, Error>> {
            Box::pin(async move {
                self.log.lock().unwrap().push(format!("plan{}", self.id));
                Ok(JobPlan {
                    units: vec![true; self.delays.len()],
                    immediate: None,
                })
            })
        }
        fn extract(
            self: Arc<Self>,
            unit: usize,
            _idle: bool,
            _c: CancellationToken,
        ) -> BoxFuture<'static, Result<Extracted, Error>> {
            Box::pin(async move {
                let now = self.inflight.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(self.delays[unit])).await;
                self.inflight.fetch_sub(1, Ordering::SeqCst);
                if self.fail_extract == Some(unit) {
                    return Err(Error::Ipc(format!("extract {}.{unit}", self.id)));
                }
                Ok(Box::new(()) as Extracted)
            })
        }
        fn commit(
            self: Arc<Self>,
            unit: usize,
            _x: Option<Extracted>,
        ) -> BoxFuture<'static, Result<(), Error>> {
            Box::pin(async move {
                if self.fail_commit == Some(unit) {
                    return Err(Error::Ipc(format!("commit {}.{unit}", self.id)));
                }
                self.log
                    .lock()
                    .unwrap()
                    .push(format!("commit{}.{unit}", self.id));
                Ok(())
            })
        }
        fn finish(self: Arc<Self>) -> BoxFuture<'static, Result<Value, Error>> {
            Box::pin(async move {
                self.log.lock().unwrap().push(format!("finish{}", self.id));
                Ok(serde_json::json!({"id": self.id}))
            })
        }
    }

    struct Rig {
        log: Arc<Mutex<Vec<String>>>,
        peak: Arc<AtomicUsize>,
        inflight: Arc<AtomicUsize>,
    }

    impl Rig {
        fn new() -> Self {
            Rig {
                log: Default::default(),
                peak: Default::default(),
                inflight: Default::default(),
            }
        }
        fn job(&self, id: usize, delays: &[u64], keys: JobKeys) -> Fake {
            Fake {
                id,
                keys,
                delays: delays.to_vec(),
                fail_extract: None,
                fail_commit: None,
                log: Arc::clone(&self.log),
                inflight: Arc::clone(&self.inflight),
                peak: Arc::clone(&self.peak),
            }
        }
    }

    fn doc(d: &str) -> JobKeys {
        JobKeys {
            document: Some(("g".into(), d.into())),
            ..Default::default()
        }
    }

    fn arcs(v: Vec<Fake>) -> Vec<Arc<dyn OrderedJob>> {
        v.into_iter().map(|j| Arc::new(j) as _).collect()
    }

    fn commits(rig: &Rig) -> Vec<String> {
        rig.log
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.starts_with("commit") || l.starts_with("finish"))
            .cloned()
            .collect()
    }

    /// One unit whose commit cancels the run (as a deadline firing mid-commit would) and then
    /// completes: the write is in, only the finish is left.
    struct CancelledDuringCommit {
        run: CancellationToken,
        read_only_finish: bool,
    }

    impl OrderedJob for CancelledDuringCommit {
        fn keys(&self) -> JobKeys {
            JobKeys::default()
        }
        fn plan(self: Arc<Self>) -> BoxFuture<'static, Result<JobPlan, Error>> {
            Box::pin(async {
                Ok(JobPlan {
                    units: vec![true],
                    immediate: None,
                })
            })
        }
        fn extract(
            self: Arc<Self>,
            _: usize,
            _: bool,
            _: CancellationToken,
        ) -> BoxFuture<'static, Result<Extracted, Error>> {
            Box::pin(async { Ok(Box::new(()) as Extracted) })
        }
        fn commit(
            self: Arc<Self>,
            _: usize,
            _: Option<Extracted>,
        ) -> BoxFuture<'static, Result<(), Error>> {
            Box::pin(async move {
                self.run.cancel();
                tokio::time::sleep(Duration::from_millis(20)).await;
                Ok(())
            })
        }
        fn finish(self: Arc<Self>) -> BoxFuture<'static, Result<Value, Error>> {
            Box::pin(async { Ok(serde_json::json!({"done": true})) })
        }
        fn finish_is_read_only(&self) -> bool {
            self.read_only_finish
        }
    }

    #[tokio::test]
    async fn a_committed_job_with_a_read_only_finish_is_ok_after_a_cancel() {
        for read_only_finish in [true, false] {
            let cancel = CancellationToken::new();
            let job: Arc<dyn OrderedJob> = Arc::new(CancelledDuringCommit {
                run: cancel.clone(),
                read_only_finish,
            });
            let mut out = run(vec![job], 2, cancel, |_, _| {}).await;
            match (read_only_finish, out.pop().unwrap()) {
                // A chunk: its write landed, so it is reported as the success it is.
                (true, ItemOutcome::Ok(v)) => assert_eq!(v["done"], true),
                // A document: its finish is the revision commit, which a cancel still stops.
                (false, ItemOutcome::Err(Error::Cancelled)) => {}
                (r, o) => panic!("read_only_finish={r}: unexpected outcome {o:?}"),
            }
        }
    }

    /// Tests that need tokio's paused clock (`start_paused`), grouped so `scripts/cargo-test-all.sh
    /// --only=paused` selects exactly them with the `::paused_time::` filter (#1058).
    #[cfg(feature = "paused-time-tests")]
    mod paused_time {
        use super::*;

        #[tokio::test(start_paused = true)]
        async fn commits_in_list_order_regardless_of_completion_order() {
            let rig = Rig::new();
            // Later units finish first.
            let jobs = arcs(vec![
                rig.job(0, &[400, 300], doc("a")),
                rig.job(1, &[200, 100], doc("b")),
            ]);
            let out = run(jobs, 4, CancellationToken::new(), |_, _| {}).await;
            assert!(out.iter().all(ItemOutcome::is_ok));
            assert_eq!(
                commits(&rig),
                [
                    "commit0.0",
                    "commit0.1",
                    "finish0",
                    "commit1.0",
                    "commit1.1",
                    "finish1"
                ]
            );
            assert_eq!(rig.peak.load(Ordering::SeqCst), 4);
        }

        #[tokio::test(start_paused = true)]
        async fn n1_is_strictly_serial() {
            let rig = Rig::new();
            let jobs = arcs(vec![
                rig.job(0, &[10, 10], doc("a")),
                rig.job(1, &[10], doc("b")),
            ]);
            let out = run(jobs, 1, CancellationToken::new(), |_, _| {}).await;
            assert!(out.iter().all(ItemOutcome::is_ok));
            assert_eq!(rig.peak.load(Ordering::SeqCst), 1);
            // job 1 is planned only after job 0 finished
            let log = rig.log.lock().unwrap().clone();
            let p1 = log.iter().position(|l| l == "plan1").unwrap();
            let f0 = log.iter().position(|l| l == "finish0").unwrap();
            assert!(p1 > f0, "{log:?}");
        }

        #[tokio::test(start_paused = true)]
        async fn slots_bound_the_window() {
            let rig = Rig::new();
            let jobs = arcs(vec![rig.job(0, &[50; 8], doc("a"))]);
            let out = run(jobs, 3, CancellationToken::new(), |_, _| {}).await;
            assert!(out[0].is_ok());
            assert_eq!(rig.peak.load(Ordering::SeqCst), 3);
        }

        #[tokio::test(start_paused = true)]
        async fn earliest_unit_error_wins_and_later_same_doc_job_is_blocked() {
            let rig = Rig::new();
            let mut j0 = rig.job(0, &[300, 10, 10], doc("a"));
            j0.fail_extract = Some(0); // unit 0 fails late; unit 1 (earlier finish) also fails
            let mut j0b = j0;
            j0b.fail_extract = Some(0);
            let j1 = rig.job(1, &[10], doc("a")); // same doc → blocked
            let j2 = rig.job(2, &[10], doc("b")); // unrelated → runs
            let j3 = rig.job(3, &[10], doc("a")); // transitively blocked
            let out = run(
                arcs(vec![j0b, j1, j2, j3]),
                4,
                CancellationToken::new(),
                |_, _| {},
            )
            .await;
            assert!(
                matches!(&out[0], ItemOutcome::Err(e) if e.to_string().contains("extract 0.0"))
            );
            assert!(matches!(out[1], ItemOutcome::Blocked { by: 0 }));
            assert!(out[2].is_ok());
            assert!(matches!(out[3], ItemOutcome::Blocked { by: 0 }));
            let c = commits(&rig);
            assert!(!c
                .iter()
                .any(|l| l.starts_with("commit0.") || l == "commit1.0"));
            assert!(c.contains(&"finish2".to_string()));
        }

        #[tokio::test(start_paused = true)]
        async fn commit_failure_fails_job_and_keeps_earlier_commits() {
            let rig = Rig::new();
            let mut j0 = rig.job(0, &[10, 10, 10], doc("a"));
            j0.fail_commit = Some(1);
            let j1 = rig.job(1, &[10], doc("b"));
            let out = run(arcs(vec![j0, j1]), 2, CancellationToken::new(), |_, _| {}).await;
            assert!(matches!(&out[0], ItemOutcome::Err(e) if e.to_string().contains("commit 0.1")));
            assert!(out[1].is_ok());
            let c = commits(&rig);
            assert!(c.contains(&"commit0.0".to_string()));
            assert!(!c.contains(&"commit0.2".to_string()));
        }

        #[tokio::test(start_paused = true)]
        async fn chunks_with_distinct_ids_do_not_conflict() {
            let a = JobKeys {
                chunk: Some(("g".into(), "n#0".into())),
                chunk_doc: Some(("g".into(), "n".into())),
                ..Default::default()
            };
            let b = JobKeys {
                chunk: Some(("g".into(), "n#1".into())),
                chunk_doc: Some(("g".into(), "n".into())),
                ..Default::default()
            };
            assert!(!a.conflicts(&b));
            assert!(a.conflicts(&a.clone()));
            assert!(a.conflicts(&doc("n")));
            assert!(!a.conflicts(&doc("m")));
        }

        #[tokio::test(start_paused = true)]
        async fn cancel_stops_extractions_and_commits_nothing_more() {
            let rig = Rig::new();
            let jobs = arcs(vec![rig.job(0, &[1000, 1000, 1000], doc("a"))]);
            let cancel = CancellationToken::new();
            let c2 = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                c2.cancel();
            });
            let out = run(jobs, 3, cancel, |_, _| {}).await;
            assert!(matches!(out[0], ItemOutcome::Err(Error::Cancelled)));
            assert!(commits(&rig).is_empty());
        }
    }
}
