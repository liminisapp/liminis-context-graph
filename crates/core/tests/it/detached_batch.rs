//! Issue #1039 / ADR-1039: `knowledge_process_batch` with `detach: true`, `knowledge_job_status`
//! and `knowledge_job_cancel`.
//!
//! A detached batch builds exactly the graph a connected batch of the same list builds, survives
//! the disconnect of the client that started it, reports list-ordered entries through paged
//! status reads, can be cancelled and resubmitted, and is lost (with a distinct error) to a
//! restart. The extractor is content-deterministic with a per-body latency, so a later item can
//! finish before an earlier one.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use lcg_core::{
    extractor::{ExtractOptions, Extractor},
    handlers,
    ipc::IpcRequest,
    types::ExtractionOutcome,
    write_policy::WritableGroups,
    Error,
};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::ordered_equivalence::{
    batch_params, chunk_params, corpus, make_state, ok, script, snapshot,
};

const ORDER: [&str; 6] = [
    "founded Acme",
    "met Bob",
    "hired Eve",
    "works with Zed",
    "Zed also knows",
    "Acme grew",
];

/// Content-deterministic extractor. Items earlier in `ORDER` take longer by `step_ms`; while
/// `stall` is set, every item but the first sleeps for a very long time (so a run can be held
/// mid-way). `calls` counts extractions per body fragment.
struct Stub {
    step_ms: u64,
    stall: Arc<AtomicBool>,
    calls: Arc<Mutex<Vec<String>>>,
    total_calls: Arc<AtomicUsize>,
}

impl Stub {
    fn new(step_ms: u64) -> Self {
        Self {
            step_ms,
            stall: Arc::new(AtomicBool::new(false)),
            calls: Default::default(),
            total_calls: Default::default(),
        }
    }
}

impl Extractor for Stub {
    fn extract<'a>(
        &'a self,
        opts: ExtractOptions<'a>,
    ) -> BoxFuture<'a, Result<ExtractionOutcome, Error>> {
        let body = opts.episode_body.to_string();
        Box::pin(async move {
            self.total_calls.fetch_add(1, Ordering::SeqCst);
            self.calls.lock().unwrap().push(body.clone());
            let pos = ORDER.iter().position(|k| body.contains(k));
            if self.stall.load(Ordering::SeqCst) && pos != Some(0) {
                tokio::time::sleep(Duration::from_secs(3600)).await;
            }
            let ms = pos.map_or(0, |i| self.step_ms * (ORDER.len() - i) as u64);
            tokio::time::sleep(Duration::from_millis(ms)).await;
            Ok(script(&body).into())
        })
    }
    fn classify_entities<'a>(
        &'a self,
        entities: &'a [(&'a str, &'a str)],
        _a: Option<&'a [String]>,
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        Box::pin(async move { Ok(vec![String::new(); entities.len()]) })
    }
    fn classify_relations<'a>(
        &'a self,
        edges: &'a [(&'a str, &'a str)],
        _a: &'a [(String, Option<String>)],
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        Box::pin(async move { Ok(vec![String::new(); edges.len()]) })
    }
    fn consolidate_summary<'a>(
        &'a self,
        _n: &'a str,
        existing: &'a str,
        incoming: &'a str,
    ) -> BoxFuture<'a, Result<String, Error>> {
        Box::pin(async move { Ok(format!("{existing} | {incoming}")) })
    }
}

fn items() -> Vec<Value> {
    corpus().iter().map(chunk_params).collect()
}

async fn call(state: &Arc<lcg_core::app_state::AppState>, method: &str, params: Value) -> Value {
    let req = IpcRequest {
        jsonrpc: "2.0".to_string(),
        id: json!(1),
        method: method.to_string(),
        params,
    };
    serde_json::to_value(handlers::dispatch(req, Arc::clone(state), None).await).unwrap()
}

/// Waits (bounded) until the job leaves `running`.
async fn wait_finished(state: &Arc<lcg_core::app_state::AppState>, job_id: &str) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let s = ok(state, "knowledge_job_status", json!({"job_id": job_id})).await;
        if s["state"] != "running" {
            return s;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "job did not finish: {s}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Waits (bounded) until at least `n` entries have been released.
async fn wait_released(state: &Arc<lcg_core::app_state::AppState>, job_id: &str, n: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let s = ok(state, "knowledge_job_status", json!({"job_id": job_id})).await;
        let done = s["items"].as_array().unwrap().len();
        if done >= n {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "only {done} entries: {s}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Drops every `duration_seconds` and `episode_uuid` (wall-clock and random ids differ run to run).
fn strip_durations(v: &mut Value) {
    match v {
        Value::Object(m) => {
            m.remove("duration_seconds");
            m.remove("episode_uuid");
            for x in m.values_mut() {
                strip_durations(x);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(strip_durations),
        _ => {}
    }
}

fn detached(n: usize) -> Value {
    let mut p = batch_params(&items(), n);
    p["detach"] = json!(true);
    p
}

/// AC1: the client goes away straight after `job_id`; the job runs to completion and its result
/// and graph equal a connected run's.
#[tokio::test]
async fn detached_run_survives_disconnect_and_equals_connected_run() {
    let (conn_state, _d1) = make_state(Arc::new(Stub::new(40)));
    let mut connected = ok(
        &conn_state,
        "knowledge_process_batch",
        batch_params(&items(), 4),
    )
    .await;
    let conn_graph = snapshot(&conn_state).await;

    let (state, _d2) = make_state(Arc::new(Stub::new(40)));
    // The request's own token, cancelled as soon as the reply is in hand: a disconnect.
    let request_cancel = CancellationToken::new();
    let req = IpcRequest {
        jsonrpc: "2.0".to_string(),
        id: json!(1),
        method: "knowledge_process_batch".to_string(),
        params: detached(4),
    };
    let resp = serde_json::to_value(
        handlers::dispatch_cancellable(req, Arc::clone(&state), None, request_cancel.clone()).await,
    )
    .unwrap();
    request_cancel.cancel();
    let job_id = resp["result"]["job_id"]
        .as_str()
        .expect("job_id")
        .to_string();
    assert_eq!(resp["result"]["total"], 6);

    let status = wait_finished(&state, &job_id).await;
    assert_eq!(status["state"], "completed", "{status}");
    assert_eq!(status["success"], true);
    assert!(
        status.get("next_cursor").is_none(),
        "finished job, last page"
    );

    let mut got = status.clone();
    strip_durations(&mut got);
    strip_durations(&mut connected);
    assert_eq!(got["items"], connected["items"]);
    assert_eq!(got["counts"], connected["counts"]);
    assert_eq!(
        got["extraction_concurrency"],
        connected["extraction_concurrency"]
    );
    assert_eq!(got["success"], connected["success"]);
    assert!(status["duration_seconds"].as_f64().is_some());
    assert_eq!(snapshot(&state).await, conn_graph, "same graph");
}

/// AC2: entries grow in list order and page correctly; a cursor of another job is refused.
#[tokio::test]
async fn polling_shows_entries_in_list_order_and_pages_without_gaps() {
    let (state, _d) = make_state(Arc::new(Stub::new(30)));
    let r = ok(&state, "knowledge_process_batch", detached(4)).await;
    let job_id = r["job_id"].as_str().unwrap().to_string();

    // Poll with a cursor, two entries at a time, while the job runs.
    let mut seen: Vec<u64> = Vec::new();
    let mut cursor: Option<String> = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let mut p = json!({"job_id": job_id, "num_results": 2});
        p["cursor"] = cursor.clone().map_or(Value::Null, Value::String);
        let s = ok(&state, "knowledge_job_status", p).await;
        for e in s["items"].as_array().unwrap() {
            seen.push(e["index"].as_u64().unwrap());
        }
        match s["next_cursor"].as_str() {
            Some(c) => cursor = Some(c.to_string()),
            None => break,
        }
        assert!(tokio::time::Instant::now() < deadline, "paging did not end");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        seen,
        vec![0, 1, 2, 3, 4, 5],
        "every entry once, in list order"
    );

    // A cursor minted for another job (another shape) is refused.
    let foreign =
        lcg_core::read_page::encode_cursor("job_status", "not-this-shape", json!({"i": 0}));
    let v = call(
        &state,
        "knowledge_job_status",
        json!({"job_id": job_id, "cursor": foreign}),
    )
    .await;
    assert_eq!(v["error"]["code"], -32602, "{v}");
    assert_eq!(v["error"]["data"]["reason"], "invalid_cursor");
}

/// AC3: cancel mid-run keeps what committed; resubmitting finishes without re-extracting it.
#[tokio::test]
async fn cancel_mid_run_then_resubmit_does_not_reextract_committed_units() {
    let stub = Stub::new(0);
    let stall = Arc::clone(&stub.stall);
    let calls = Arc::clone(&stub.calls);
    stall.store(true, Ordering::SeqCst);
    let (state, _d) = make_state(Arc::new(stub));

    let r = ok(&state, "knowledge_process_batch", detached(1)).await;
    let job_id = r["job_id"].as_str().unwrap().to_string();
    wait_released(&state, &job_id, 1).await;

    let c = ok(&state, "knowledge_job_cancel", json!({"job_id": job_id})).await;
    assert_eq!(c["cancel_requested"], true);
    // Twice is well-defined.
    let c2 = ok(&state, "knowledge_job_cancel", json!({"job_id": job_id})).await;
    assert!(c2["state"].is_string());

    let s = wait_finished(&state, &job_id).await;
    assert_eq!(s["state"], "cancelled", "{s}");
    assert_eq!(s["success"], false);
    let entries = s["items"].as_array().unwrap();
    assert_eq!(entries.len(), 6, "every item is reported: {s}");
    assert_eq!(entries[0]["status"], "ok", "the committed item stays ok");
    assert!(entries[1..].iter().all(|e| e["status"] != "ok"), "{s}");
    // Finished: cancel is idempotent and reports the final state.
    let c3 = ok(&state, "knowledge_job_cancel", json!({"job_id": job_id})).await;
    assert_eq!(c3["state"], "cancelled");
    assert_eq!(c3["cancel_requested"], false);

    // Resubmit without the stall: completes, and note-0#0 (committed) is not extracted again.
    stall.store(false, Ordering::SeqCst);
    let before = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|b| b.contains("founded Acme"))
        .count();
    let r = ok(&state, "knowledge_process_batch", detached(1)).await;
    let s = wait_finished(&state, r["job_id"].as_str().unwrap()).await;
    assert_eq!(s["state"], "completed", "{s}");
    assert_eq!(s["success"], true, "{s}");
    let after = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|b| b.contains("founded Acme"))
        .count();
    assert_eq!(before, after, "the committed unit was not extracted again");
}

/// AC4: after a restart the old id is `job_not_found` (with the service start time), and the same
/// batch resubmitted completes.
#[tokio::test]
async fn job_lost_to_a_restart_is_job_not_found_and_resubmission_completes() {
    let (old, _d1) = make_state(Arc::new(Stub::new(0)));
    let r = ok(&old, "knowledge_process_batch", detached(2)).await;
    let old_id = r["job_id"].as_str().unwrap().to_string();
    wait_finished(&old, &old_id).await;

    // A new process: a fresh state (and so a fresh registry).
    let (new, _d2) = make_state(Arc::new(Stub::new(0)));
    let v = call(&new, "knowledge_job_status", json!({"job_id": old_id})).await;
    assert_eq!(v["error"]["code"], -32000, "{v}");
    assert_eq!(v["error"]["data"]["reason"], "job_not_found");
    assert!(v["error"]["data"]["service_started_at"].is_string());
    let c = call(&new, "knowledge_job_cancel", json!({"job_id": old_id})).await;
    assert_eq!(c["error"]["data"]["reason"], "job_not_found");

    let r = ok(&new, "knowledge_process_batch", detached(2)).await;
    let s = wait_finished(&new, r["job_id"].as_str().unwrap()).await;
    assert_eq!(s["state"], "completed");

    // Malformed ids are plain invalid-params.
    let v = call(&new, "knowledge_job_status", json!({"job_id": "nope"})).await;
    assert_eq!(v["error"]["code"], -32602, "{v}");
    let v = call(&new, "knowledge_job_status", json!({})).await;
    assert_eq!(v["error"]["code"], -32602, "{v}");
}

/// AC5: one running job per service; validation and group errors issue no `job_id`.
#[tokio::test]
async fn second_detached_job_is_refused_and_validation_errors_issue_no_job_id() {
    let stub = Stub::new(0);
    let stall = Arc::clone(&stub.stall);
    stall.store(true, Ordering::SeqCst);
    let (state, _d) = make_state(Arc::new(stub));

    let r = ok(&state, "knowledge_process_batch", detached(1)).await;
    let running = r["job_id"].as_str().unwrap().to_string();
    let v = call(&state, "knowledge_process_batch", detached(1)).await;
    assert_eq!(v["error"]["code"], -32000, "{v}");
    assert_eq!(v["error"]["data"]["reason"], "ingest_job_running");
    assert_eq!(v["error"]["data"]["job_id"], running.as_str());

    // Validation: nothing is registered, so the refusal above stays about `running`.
    for bad in [
        json!({"detach": true, "items": []}),
        json!({"detach": true}),
        json!({"detach": "yes", "items": [{"kind": "chunk", "params": {}}]}),
        json!({"detach": true, "items": [{"kind": "chunk", "params": {}}], "deadline_ms": 0}),
        json!({"detach": true, "items": vec![json!({"kind": "chunk", "params": {}}); 1001]}),
    ] {
        let v = call(&state, "knowledge_process_batch", bad).await;
        assert!(v.get("error").is_some(), "{v}");
        assert!(
            v["error"]["data"]["reason"] != "ingest_job_running",
            "validation comes before the busy check: {v}"
        );
    }

    ok(&state, "knowledge_job_cancel", json!({"job_id": running})).await;
    wait_finished(&state, &running).await;
    // The slot is free again.
    stall.store(false, Ordering::SeqCst);
    let r = ok(&state, "knowledge_process_batch", detached(2)).await;
    wait_finished(&state, r["job_id"].as_str().unwrap()).await;
}

#[tokio::test]
async fn group_policy_refusal_happens_before_a_job_id_exists() {
    let (state, _d) = make_state(Arc::new(Stub::new(0)));
    let policy = WritableGroups::parse("not-grp").unwrap();
    let req = IpcRequest {
        jsonrpc: "2.0".to_string(),
        id: json!(1),
        method: "knowledge_process_batch".to_string(),
        params: detached(1),
    };
    let v = serde_json::to_value(
        handlers::dispatch_with_policy(req, Arc::clone(&state), None, Some(&policy)).await,
    )
    .unwrap();
    assert_eq!(v["error"]["code"], -32004, "{v}");
    assert!(state.ingest_jobs.running_summary().is_none());
}

/// A deadline that expires mid-run ends the job `completed` with `deadline_exceeded`.
#[tokio::test]
async fn deadline_expiry_is_reported_in_the_final_fields() {
    let stub = Stub::new(0);
    stub.stall.store(true, Ordering::SeqCst);
    let (state, _d) = make_state(Arc::new(stub));
    let mut p = detached(1);
    p["deadline_ms"] = json!(300);
    let r = ok(&state, "knowledge_process_batch", p).await;
    let s = wait_finished(&state, r["job_id"].as_str().unwrap()).await;
    assert_eq!(s["state"], "completed", "{s}");
    assert_eq!(s["deadline_exceeded"], true);
    assert_eq!(s["success"], false);
    let e = &s["items"].as_array().unwrap()[1];
    assert_eq!(
        e["error"]["code"], -32006,
        "live entries are classified too: {e}"
    );
}

/// `health_check` and `knowledge_status` report a running job; nothing once it is done.
#[tokio::test]
async fn health_and_status_report_a_running_ingest_job() {
    let stub = Stub::new(0);
    let stall = Arc::clone(&stub.stall);
    stall.store(true, Ordering::SeqCst);
    let (state, _d) = make_state(Arc::new(stub));

    let h = ok(&state, "health_check", json!({})).await;
    assert_eq!(h["state"], "healthy");
    assert!(h.get("activity").is_none());

    let r = ok(&state, "knowledge_process_batch", detached(1)).await;
    let job_id = r["job_id"].as_str().unwrap().to_string();
    wait_released(&state, &job_id, 1).await;

    // The write lock is free (the job is extracting), yet health says busy.
    let h = ok(&state, "health_check", json!({})).await;
    assert_eq!(h["ok"], true);
    assert_eq!(h["healthy"], false);
    assert_eq!(h["state"], "busy");
    assert_eq!(h["ready_for_reads"], true);
    assert_eq!(h["activity"], "ingesting");
    assert_eq!(h["job_id"], job_id.as_str());
    assert_eq!(h["progress"]["total"], 6);
    assert!(h["progress"]["done"].as_u64().unwrap() >= 1);
    let st = ok(&state, "knowledge_status", json!({})).await;
    assert_eq!(st["activity"], "ingesting");
    assert_eq!(st["job_id"], job_id.as_str());

    ok(&state, "knowledge_job_cancel", json!({"job_id": job_id})).await;
    wait_finished(&state, &job_id).await;
    let h = ok(&state, "health_check", json!({})).await;
    assert_eq!(h["state"], "healthy");
    assert!(h.get("job_id").is_none());
    let st = ok(&state, "knowledge_status", json!({})).await;
    assert!(st.get("activity").is_none());
}

/// Shutdown: the job token is a child of the shutdown token, so cancelling it stops the job, and
/// `drain` waits for the task (an in-flight commit finishes first).
#[tokio::test]
async fn shutdown_cancels_the_job_and_drain_waits_for_it() {
    let stub = Stub::new(0);
    stub.stall.store(true, Ordering::SeqCst);
    let (state, _d) = make_state(Arc::new(stub));
    let r = ok(&state, "knowledge_process_batch", detached(1)).await;
    let job_id = r["job_id"].as_str().unwrap().to_string();
    wait_released(&state, &job_id, 1).await;

    state.cancel_token.cancel();
    state.ingest_jobs.drain(Duration::from_secs(30)).await;
    let s = ok(&state, "knowledge_job_status", json!({"job_id": job_id})).await;
    assert_eq!(s["state"], "cancelled", "{s}");
    assert_eq!(s["items"].as_array().unwrap()[0]["status"], "ok");
}

/// A request without `detach` is unchanged: it answers with the full result.
#[tokio::test]
async fn connected_batch_is_unchanged_and_detach_false_is_connected() {
    let (state, _d) = make_state(Arc::new(Stub::new(0)));
    let mut p = batch_params(&items(), 4);
    p["detach"] = json!(false);
    let r = ok(&state, "knowledge_process_batch", p).await;
    assert_eq!(r["success"], true);
    assert_eq!(r["counts"]["ok"], 6);
    assert!(r.get("job_id").is_none());
}
