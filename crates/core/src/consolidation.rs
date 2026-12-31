//! Concurrent summary consolidation within one unit's Phase B (issue #1012, ADR-1012).
//!
//! Phase B first makes every merge decision (pass 1, then the judged pass 2) and records each merge
//! as a [`MergeStep`]; [`run_consolidations`] then produces the summaries. Consolidations into
//! *different* entities run concurrently, up to a limit, because none reads another's result: the
//! running summary (issue #651) is per uuid, and the judge's pairs are built from pre-unit rows.
//! Consolidations into the *same* entity form a chain that stays serial, in exactly the order the
//! steps were recorded, each starting from the previous result.
//!
//! Every `consolidate_summary` request is therefore byte-identical to the one the serial code made,
//! and so is every resulting summary, whatever the limit or the timing. At a limit of 1 the calls
//! start in the serial code's order too.
//!
//! The scheduler polls its calls inside the calling task (no `spawn`), so dropping it stops them.

use std::collections::{HashMap, HashSet, VecDeque};

use futures::stream::{FuturesUnordered, StreamExt};
use tokio_util::sync::CancellationToken;

use crate::error::Error;
use crate::extractor::Extractor;
use crate::summary_merge::{
    decide_consolidation, fallback_merge, finalize_consolidation, ConsolidationPlan,
};
use crate::types::EntityRow;

/// One merge decision whose summary still has to be consolidated: the target entity, the decision's
/// position in the unit, and the incoming (extracted) summary.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MergeStep<'a> {
    /// Index of the merge's decision in the unit's entity order.
    pub decision_idx: usize,
    /// The existing entity's uuid — the chain key.
    pub uuid: &'a str,
    /// The existing entity's name, as sent to the extractor.
    pub name: &'a str,
    /// The existing entity's stored (pre-unit) summary. Only the chain's first step's is used.
    pub stored_summary: &'a str,
    /// The extracted entity's summary to consolidate in.
    pub incoming: &'a str,
}

impl<'a> MergeStep<'a> {
    pub(crate) fn new(decision_idx: usize, existing: &'a EntityRow, incoming: &'a str) -> Self {
        Self {
            decision_idx,
            uuid: &existing.uuid,
            name: &existing.name,
            stored_summary: &existing.summary,
            incoming,
        }
    }
}

/// Per-uuid outcome: `(summary before this unit, final running summary, latest decision index)`.
pub(crate) type MergeState = HashMap<String, (String, String, usize)>;

/// What [`run_consolidations`] produced.
#[derive(Debug)]
pub(crate) struct ConsolidationOutcome {
    /// The entity's running summary after each step, indexed like the input steps.
    pub after_step: Vec<String>,
    /// The per-uuid outcome, for the post-loop re-embedding batch.
    pub merge_state: MergeState,
}

/// Turns one consolidation reply into the summary the merge leaves behind (issue #651). Any
/// failure — `Unconfigured` (silent), a transport/parse error, an empty reply — degrades to the
/// deterministic `fallback_merge`; a failed consolidation never fails the unit.
pub(crate) fn finish_consolidation(
    entity_name: &str,
    current: &str,
    incoming: &str,
    reply: Result<String, Error>,
) -> String {
    match reply {
        Ok(text) => {
            finalize_consolidation(&text).unwrap_or_else(|| fallback_merge(current, incoming))
        }
        Err(Error::Config(_)) => fallback_merge(current, incoming),
        Err(e) => {
            eprintln!(
                "liminis-context-graph: summary consolidation failed for '{entity_name}', \
                 using bounded fallback: {e}"
            );
            fallback_merge(current, incoming)
        }
    }
}

/// Runs the consolidations for `steps`, which are in decision order (pass-1 order, then pass-2
/// order). Each uuid's steps run serially in that order, each deciding (`decide_consolidation`) on
/// the running summary the previous step left; at most `limit` extractor calls are in flight.
/// Steps that need no call (`Keep`, `UseIncoming`) complete immediately and take no slot.
///
/// Calls start in global step order: a step starts only once it heads its uuid's chain, and when
/// the limit is reached no later step starts until a slot frees, so at `limit == 1` the call order
/// is exactly the serial one.
///
/// On cancellation, every in-flight call is dropped, `on_cancel` runs exactly once and the result
/// is `Err(Error::Cancelled)`. Cancellation is checked before each scheduling round and while
/// waiting, so a cancel between two steps of one chain is caught too. No other error is returned.
pub(crate) async fn run_consolidations(
    extractor: &dyn Extractor,
    cancel: &CancellationToken,
    on_cancel: impl Fn(),
    steps: &[MergeStep<'_>],
    limit: usize,
) -> Result<ConsolidationOutcome, Error> {
    let limit = limit.max(1);
    let mut merge_state: MergeState = HashMap::new();
    let mut queues: HashMap<&str, VecDeque<usize>> = HashMap::new();
    for (s, step) in steps.iter().enumerate() {
        let entry = merge_state.entry(step.uuid.to_string()).or_insert_with(|| {
            (
                step.stored_summary.to_string(),
                step.stored_summary.to_string(),
                step.decision_idx,
            )
        });
        // Pass 2 (#652) merges after pass 1, so indices arrive out of order; the *highest* index
        // is the last Phase C write for this uuid.
        entry.2 = entry.2.max(step.decision_idx);
        queues.entry(step.uuid).or_default().push_back(s);
    }
    let mut after_step: Vec<Option<String>> = vec![None; steps.len()];
    if steps.is_empty() {
        return Ok(ConsolidationOutcome {
            after_step: Vec::new(),
            merge_state,
        });
    }

    let mut busy: HashSet<&str> = HashSet::new();
    let mut inflight = FuturesUnordered::new();
    let mut remaining = steps.len();
    while remaining > 0 {
        if cancel.is_cancelled() {
            on_cancel();
            return Err(Error::Cancelled);
        }
        // One pass in global order. A step completed here can only unblock a later step of its
        // own chain, which this same pass still reaches.
        for (s, step) in steps.iter().enumerate() {
            if after_step[s].is_some()
                || busy.contains(step.uuid)
                || queues[step.uuid].front() != Some(&s)
            {
                continue;
            }
            let running = &mut merge_state
                .get_mut(step.uuid)
                .expect("seeded for every step")
                .1;
            match decide_consolidation(running, step.incoming) {
                ConsolidationPlan::Keep => {}
                ConsolidationPlan::UseIncoming(text) => *running = text,
                ConsolidationPlan::Consolidate => {
                    if inflight.len() >= limit {
                        break;
                    }
                    let current = running.clone();
                    busy.insert(step.uuid);
                    inflight.push(async move {
                        let reply = extractor
                            .consolidate_summary(step.name, &current, step.incoming)
                            .await;
                        (s, current, reply)
                    });
                    continue;
                }
            }
            after_step[s] = Some(running.clone());
            queues.get_mut(step.uuid).expect("queued").pop_front();
            remaining -= 1;
        }
        if inflight.is_empty() {
            // Nothing in flight means the pass reached every chain head without needing a slot;
            // a head that needs one would have started. So all steps are done.
            debug_assert_eq!(remaining, 0, "a runnable step was left unstarted");
            break;
        }
        let (s, current, reply) = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                on_cancel();
                return Err(Error::Cancelled);
            }
            Some(done) = inflight.next() => done,
        };
        let step = &steps[s];
        let merged = finish_consolidation(step.name, &current, step.incoming, reply);
        let running = &mut merge_state
            .get_mut(step.uuid)
            .expect("seeded for every step")
            .1;
        *running = merged;
        after_step[s] = Some(running.clone());
        busy.remove(step.uuid);
        queues.get_mut(step.uuid).expect("queued").pop_front();
        remaining -= 1;
    }
    Ok(ConsolidationOutcome {
        after_step: after_step
            .into_iter()
            .map(|s| s.expect("every step consolidated"))
            .collect(),
        merge_state,
    })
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
    use crate::types::ExtractionOutcome;
    use futures::future::BoxFuture;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;

    /// Delays each consolidation, records `(name, existing, incoming)` in start order and the peak
    /// number of calls in flight, and replies `existing | incoming` (order-sensitive). A name in
    /// `fail` makes that entity's calls error; `hold` makes every call wait for a cancel instead.
    #[derive(Default)]
    struct Stub {
        delay_ms: u64,
        started: Mutex<Vec<(String, String, String)>>,
        inflight: AtomicUsize,
        peak: AtomicUsize,
        fail: Option<(String, usize)>,
        calls_for_fail: AtomicUsize,
    }

    impl Extractor for Stub {
        fn extract<'a>(
            &'a self,
            _: crate::extractor::ExtractOptions<'a>,
        ) -> BoxFuture<'a, Result<ExtractionOutcome, Error>> {
            unreachable!()
        }
        fn classify_entities<'a>(
            &'a self,
            _: &'a [(&'a str, &'a str)],
            _: Option<&'a [String]>,
        ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
            unreachable!()
        }
        fn classify_relations<'a>(
            &'a self,
            _: &'a [(&'a str, &'a str)],
            _: &'a [(String, Option<String>)],
        ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
            unreachable!()
        }
        fn consolidate_summary<'a>(
            &'a self,
            entity_name: &'a str,
            existing: &'a str,
            incoming: &'a str,
        ) -> BoxFuture<'a, Result<String, Error>> {
            Box::pin(async move {
                self.started.lock().unwrap().push((
                    entity_name.to_string(),
                    existing.to_string(),
                    incoming.to_string(),
                ));
                let now = self.inflight.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
                self.inflight.fetch_sub(1, Ordering::SeqCst);
                if let Some((name, nth)) = &self.fail {
                    if name == entity_name
                        && self.calls_for_fail.fetch_add(1, Ordering::SeqCst) + 1 == *nth
                    {
                        return Err(Error::Ipc("boom".into()));
                    }
                }
                Ok(format!("{existing} | {incoming}"))
            })
        }
    }

    fn step<'a>(idx: usize, uuid: &'a str, stored: &'a str, incoming: &'a str) -> MergeStep<'a> {
        MergeStep {
            decision_idx: idx,
            uuid,
            name: uuid,
            stored_summary: stored,
            incoming,
        }
    }

    async fn run(stub: &Stub, steps: &[MergeStep<'_>], limit: usize) -> ConsolidationOutcome {
        run_consolidations(stub, &CancellationToken::new(), || {}, steps, limit)
            .await
            .unwrap()
    }

    fn stub(delay_ms: u64) -> Stub {
        Stub {
            delay_ms,
            ..Default::default()
        }
    }

    /// A then B interleaved with more A steps: `A0 B1 A2 A3(judged) …`.
    fn mixed_steps() -> Vec<MergeStep<'static>> {
        vec![
            step(0, "A", "a0", "a-one"),
            step(1, "B", "b0", "b-one"),
            step(4, "A", "a0", "a-two"),
            step(2, "A", "a0", "a-judged"),
        ]
    }

    #[tokio::test]
    async fn a_cancel_before_the_first_round_makes_no_call() {
        let steps = [step(0, "A", "a0", "a1")];
        let s = stub(0);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let res = run_consolidations(&s, &cancel, || {}, &steps, 4).await;
        assert!(matches!(res, Err(Error::Cancelled)));
        assert!(s.started.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn no_steps_is_a_no_op() {
        let s = stub(0);
        let out = run(&s, &[], 4).await;
        assert!(out.after_step.is_empty() && out.merge_state.is_empty());
    }

    /// Tests that need tokio's paused clock (`start_paused`), grouped so `scripts/cargo-test-all.sh
    /// --only=paused` selects exactly them with the `::paused_time::` filter (#1058).
    #[cfg(feature = "paused-time-tests")]
    mod paused_time {
        use super::*;

        #[tokio::test(start_paused = true)]
        async fn limit_one_reproduces_the_serial_call_order() {
            let s = stub(10);
            let out = run(&s, &mixed_steps(), 1).await;
            let started = s.started.lock().unwrap().clone();
            let names: Vec<&str> = started.iter().map(|(n, _, _)| n.as_str()).collect();
            assert_eq!(names, ["A", "B", "A", "A"]);
            assert_eq!(s.peak.load(Ordering::SeqCst), 1);
            assert_eq!(out.after_step[3], "a0 | a-one | a-two | a-judged");
        }

        #[tokio::test(start_paused = true)]
        async fn same_uuid_chain_is_serial_and_builds_on_each_result() {
            for limit in [1, 4, 8] {
                let s = stub(10);
                let out = run(&s, &mixed_steps(), limit).await;
                let started = s.started.lock().unwrap().clone();
                let a: Vec<(String, String)> = started
                    .iter()
                    .filter(|(n, _, _)| n == "A")
                    .map(|(_, e, i)| (e.clone(), i.clone()))
                    .collect();
                assert_eq!(
                    a,
                    [
                        ("a0".to_string(), "a-one".to_string()),
                        ("a0 | a-one".to_string(), "a-two".to_string()),
                        ("a0 | a-one | a-two".to_string(), "a-judged".to_string()),
                    ],
                    "limit {limit}"
                );
                assert_eq!(
                    out.after_step,
                    [
                        "a0 | a-one",
                        "b0 | b-one",
                        "a0 | a-one | a-two",
                        "a0 | a-one | a-two | a-judged"
                    ]
                );
                let a_state = &out.merge_state["A"];
                assert_eq!(a_state.0, "a0");
                assert_eq!(a_state.1, "a0 | a-one | a-two | a-judged");
                assert_eq!(
                    a_state.2, 4,
                    "latest index is the maximum, not the last step's"
                );
                assert_eq!(out.merge_state["B"].2, 1);
            }
        }

        #[tokio::test(start_paused = true)]
        async fn peak_in_flight_is_bounded_by_the_limit() {
            let uuids = ["e0", "e1", "e2", "e3", "e4", "e5", "e6", "e7"];
            let steps: Vec<MergeStep> = uuids
                .iter()
                .enumerate()
                .map(|(i, u)| step(i, u, "old", "new"))
                .collect();
            for (limit, want_peak, want_ms) in [(1, 1, 80), (4, 4, 20), (8, 8, 10), (32, 8, 10)] {
                let s = stub(10);
                let t0 = tokio::time::Instant::now();
                let out = run(&s, &steps, limit).await;
                assert_eq!(s.peak.load(Ordering::SeqCst), want_peak, "limit {limit}");
                assert_eq!(
                    t0.elapsed(),
                    Duration::from_millis(want_ms),
                    "limit {limit}"
                );
                assert!(out.after_step.iter().all(|x| x == "old | new"));
            }
            // Two entities at limit 4: the peak is 2.
            let s = stub(10);
            run(&s, &steps[..2], 4).await;
            assert_eq!(s.peak.load(Ordering::SeqCst), 2);
        }

        #[tokio::test(start_paused = true)]
        async fn keep_and_use_incoming_make_no_call_and_take_no_slot() {
            let steps = vec![
                step(0, "A", "", "fresh"),            // UseIncoming
                step(1, "B", "b already", "already"), // Keep (contained)
                step(2, "C", "c0", ""),               // Keep (empty incoming)
                step(3, "A", "", "fresh"),            // Keep: running now contains "fresh"
                step(4, "A", "", "more"),             // Consolidate on "fresh"
            ];
            let s = stub(10);
            let out = run(&s, &steps, 1).await;
            let started = s.started.lock().unwrap().clone();
            assert_eq!(
                started,
                [("A".to_string(), "fresh".to_string(), "more".to_string())]
            );
            assert_eq!(out.after_step[0], "fresh");
            assert_eq!(out.after_step[1], "b already");
            assert_eq!(out.after_step[4], "fresh | more");
            assert_eq!(out.merge_state["A"].0, "");
            assert_eq!(out.merge_state["B"].0, out.merge_state["B"].1);
        }

        #[tokio::test(start_paused = true)]
        async fn a_failure_mid_chain_falls_back_and_the_chain_continues() {
            let steps = vec![
                step(0, "A", "a0", "a-one"),
                step(1, "B", "b0", "b-one"),
                step(2, "A", "a0", "a-two"),
                step(3, "A", "a0", "a-three"),
            ];
            let mut results = Vec::new();
            for limit in [1, 4] {
                let s = Stub {
                    delay_ms: 10,
                    fail: Some(("A".to_string(), 2)),
                    ..Default::default()
                };
                let out = run(&s, &steps, limit).await;
                let fallback = fallback_merge("a0 | a-one", "a-two");
                assert_eq!(out.after_step[2], fallback);
                assert_eq!(out.after_step[3], format!("{fallback} | a-three"));
                assert_eq!(out.after_step[1], "b0 | b-one");
                results.push(out.after_step);
            }
            assert_eq!(results[0], results[1]);
        }

        #[tokio::test(start_paused = true)]
        async fn cancel_drops_in_flight_calls_and_reports_once() {
            let uuids = ["e0", "e1", "e2", "e3", "e4", "e5"];
            let steps: Vec<MergeStep> = uuids
                .iter()
                .enumerate()
                .map(|(i, u)| step(i, u, "old", "new"))
                .collect();
            let s = stub(1_000);
            let cancel = CancellationToken::new();
            let cancels = AtomicUsize::new(0);
            let trigger = {
                let cancel = cancel.clone();
                async move {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    cancel.cancel();
                }
            };
            let (res, ()) = tokio::join!(
                run_consolidations(
                    &s,
                    &cancel,
                    || {
                        cancels.fetch_add(1, Ordering::SeqCst);
                    },
                    &steps,
                    4
                ),
                trigger
            );
            assert!(matches!(res, Err(Error::Cancelled)));
            assert_eq!(cancels.load(Ordering::SeqCst), 1);
            assert_eq!(s.started.lock().unwrap().len(), 4);
            assert_eq!(s.inflight.load(Ordering::SeqCst), 4, "dropped mid-call");
        }
    }
}
