//! Issue #1015 / ADR-1015, end to end: a throttling OpenAI-compatible endpoint must not change
//! the graph. `knowledge_process_batch` runs through a real `OaiExtractor` against a stub that
//! answers the first arrival of every distinct request with 429 (alternately with and without
//! `Retry-After`), and the resulting graph equals the one built against an unthrottled endpoint,
//! at extraction concurrency 1 and 8.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use lcg_core::extractor::OaiExtractor;
use lcg_core::telemetry::{CaptureSink, TelemetryEvent, TelemetrySink};
use serde_json::{json, Value};

use super::extractor_retry::{spawn_tcp, text_response, Act, Backend, Stub};
use super::ordered_equivalence::{
    batch_params, chunk_params, corpus, make_state, ok, script, snapshot,
};

/// What the "model" answers for `req`, by content only (the same answers at any concurrency).
fn answer(req: &Value) -> Option<String> {
    let system = req["messages"][0]["content"].as_str()?;
    let user = req["messages"][1]["content"].as_str()?;
    let content = if system.contains("maintain entity summaries") {
        let existing = user
            .split("Current summary:\n")
            .nth(1)?
            .split("\n\nNew description:\n")
            .next()?;
        let incoming = user
            .split("New description:\n")
            .nth(1)?
            .split("\n\nRespond with")
            .next()?;
        json!({"summary": format!("{existing} | {incoming}")})
    } else if system.contains(r#"{"entities": [{"name""#) {
        let entities: Vec<Value> = script(user)
            .entities
            .iter()
            .map(|e| json!({"name": e.name, "entity_type": e.entity_type, "summary": e.summary}))
            .collect();
        json!({ "entities": entities })
    } else if system.contains(r#"{"edges": [{"source_name""#) {
        let edges: Vec<Value> = script(user)
            .edges
            .iter()
            .map(|e| {
                json!({
                    "source_name": e.source_name, "target_name": e.target_name,
                    "fact": e.fact, "relation_type": e.relation_type,
                    "valid_at": null, "invalid_at": null
                })
            })
            .collect();
        json!({ "edges": edges })
    } else {
        return None;
    };
    Some(text_response(Backend::OaiHttp, &content.to_string()))
}

/// A stub answering via [`answer`]; when `throttled`, the first arrival of each distinct body
/// gets a 429 first. Returns the stub and the count of 429s it issued.
fn model_stub(throttled: bool) -> (Arc<Stub>, Arc<Mutex<usize>>) {
    let seen = Mutex::new(HashSet::<String>::new());
    let throttles = Arc::new(Mutex::new(0usize));
    let counter = Arc::clone(&throttles);
    let stub = Stub::new(Box::new(move |_, body| {
        if throttled && seen.lock().unwrap().insert(body.to_string()) {
            *counter.lock().unwrap() += 1;
            let ra = (body.len() % 2 == 0).then_some("1");
            return Act::Status(429, ra, r#"{"error":"rate limited"}"#.to_string());
        }
        let req: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        match answer(&req) {
            Some(text) => Act::Status(200, None, text),
            None => Act::Status(500, None, "unexpected request".to_string()),
        }
    }));
    (stub, throttles)
}

async fn run(
    throttled: bool,
    n: usize,
) -> (lcg_core::graph_fingerprint::GraphSnapshot, usize, usize) {
    let (stub, throttles) = model_stub(throttled);
    let base = spawn_tcp(Arc::clone(&stub)).await;
    let sink = Arc::new(CaptureSink::new());
    let dyn_sink: Arc<dyn TelemetrySink> = sink.clone();
    let ex = OaiExtractor::new_http(format!("{base}/v1/chat/completions"), "m", dyn_sink);
    let (state, _dir) = make_state(Arc::new(ex));
    let items: Vec<Value> = corpus().iter().take(3).map(chunk_params).collect();
    let result = ok(&state, "knowledge_process_batch", batch_params(&items, n)).await;
    assert_eq!(result["success"], true, "{result}");
    let snap = snapshot(&state).await;
    let gave_up = sink
        .events()
        .iter()
        .filter(|e| matches!(e, TelemetryEvent::LlmRetry { outcome, .. } if outcome == "give_up"))
        .count();
    let n429 = *throttles.lock().unwrap();
    (snap, n429, gave_up)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_throttling_endpoint_builds_the_same_graph_at_concurrency_1_and_8() {
    let (baseline, none, _) = run(false, 1).await;
    assert_eq!(none, 0);
    assert!(
        baseline.entities.len() >= 3,
        "the fixture must build a real graph: {:#?}",
        baseline.entities
    );

    let (one, eight) = tokio::join!(run(true, 1), run(true, 8));
    for (label, (snap, throttles, gave_up)) in [("N=1", one), ("N=8", eight)] {
        assert!(
            throttles > 0,
            "{label}: the endpoint must actually have throttled"
        );
        assert_eq!(
            gave_up, 0,
            "{label}: every throttled call must have been absorbed"
        );
        assert_eq!(
            snap, baseline,
            "{label}: a throttled run builds the unthrottled graph"
        );
    }
}
