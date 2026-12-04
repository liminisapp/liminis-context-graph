//! Issue #1015 / ADR-1015: the shared transient-failure retry of every extractor backend.
//!
//! Each case drives a real extractor (Anthropic, OpenAI-compatible HTTP, OpenAI-compatible UDS)
//! against a scripted stub server that answers each request in turn with a status (optionally
//! with `Retry-After`), a dropped connection, or silence, and counts the requests it received.
//! The matrix covers all three transports × all six call types. Backoff sleeps run on a paused
//! clock (`start_paused`), so the suite does not wait out real seconds.
//!
//! `LCG_EXTRACTION_RETRIES` / `LCG_EXTRACTION_RETRY_MAX_BACKOFF_MS` are never set here (the
//! environment is process-global): the defaults (3 retries, 30 s) apply. The env knobs are
//! covered by the standalone `llm_retry_env` binary.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lcg_core::dedup_judge::{DedupSide, DuplicatePair};
use lcg_core::extractor::{AnthropicExtractor, ExtractOptions, Extractor, OaiExtractor};
use lcg_core::telemetry::{CaptureSink, TelemetryEvent, TelemetrySink};
use lcg_core::types::SourceType;
use lcg_core::Error;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

// ── Scripted stub server ────────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub(crate) enum Act {
    /// Answer with this status, optional `Retry-After`, and body.
    Status(u16, Option<&'static str>, String),
    /// Read the request, then close the connection without answering.
    Drop,
    /// Read the request, then never answer.
    Hang,
}

pub(crate) fn ok_act(body: String) -> Act {
    Act::Status(200, None, body)
}

type Handler = Box<dyn Fn(usize, &str) -> Act + Send + Sync>;

pub(crate) struct Stub {
    handler: Handler,
    pub(crate) requests: AtomicUsize,
}

impl Stub {
    pub(crate) fn new(handler: Handler) -> Arc<Self> {
        Arc::new(Self {
            handler,
            requests: AtomicUsize::new(0),
        })
    }

    pub(crate) fn scripted(script: Vec<Act>) -> Arc<Self> {
        let queue = Mutex::new(VecDeque::from(script));
        Self::new(Box::new(move |_, _| {
            queue.lock().unwrap().pop_front().unwrap_or(Act::Status(
                500,
                None,
                "script exhausted".to_string(),
            ))
        }))
    }

    pub(crate) fn count(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

async fn serve_conn<S: AsyncRead + AsyncWrite + Unpin>(stream: S, stub: Arc<Stub>) {
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    loop {
        let mut content_length = 0usize;
        let mut got_head = false;
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await.unwrap_or(0);
            if n == 0 {
                return;
            }
            if line == "\r\n" || line == "\n" {
                break;
            }
            got_head = true;
            if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                content_length = v.trim().parse().unwrap_or(0);
            }
        }
        if !got_head {
            return;
        }
        let mut buf = vec![0u8; content_length];
        if reader.read_exact(&mut buf).await.is_err() {
            return;
        }
        let idx = stub.requests.fetch_add(1, Ordering::SeqCst);
        match (stub.handler)(idx, &String::from_utf8_lossy(&buf)) {
            Act::Drop => return,
            Act::Hang => std::future::pending::<()>().await,
            Act::Status(code, retry_after, body) => {
                let ra = retry_after
                    .map(|v| format!("Retry-After: {v}\r\n"))
                    .unwrap_or_default();
                let resp = format!(
                    "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\n{ra}Content-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                if write_half.write_all(resp.as_bytes()).await.is_err() {
                    return;
                }
            }
        }
    }
}

pub(crate) async fn spawn_tcp(stub: Arc<Stub>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(serve_conn(stream, Arc::clone(&stub)));
        }
    });
    format!("http://{addr}")
}

#[cfg(unix)]
async fn spawn_uds(stub: Arc<Stub>, path: &std::path::Path) {
    let listener = tokio::net::UnixListener::bind(path).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(serve_conn(stream, Arc::clone(&stub)));
        }
    });
}

// ── Backends, call types, bodies ────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Backend {
    Anthropic,
    OaiHttp,
    #[cfg(unix)]
    OaiUds,
}

pub(crate) fn backends() -> Vec<Backend> {
    #[cfg_attr(not(unix), allow(unused_mut))] // only the unix-only UDS backend is pushed
    let mut v = vec![Backend::Anthropic, Backend::OaiHttp];
    #[cfg(unix)]
    v.push(Backend::OaiUds);
    v
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Call {
    Entities,
    Edges,
    Consolidate,
    Judge,
    ClassifyEntities,
    ClassifyRelations,
}

const CALLS: [Call; 6] = [
    Call::Entities,
    Call::Edges,
    Call::Consolidate,
    Call::Judge,
    Call::ClassifyEntities,
    Call::ClassifyRelations,
];

impl Call {
    fn telemetry_name(self) -> &'static str {
        match self {
            Call::Entities => "extract_entities",
            Call::Edges => "extract_edges",
            Call::Consolidate => "consolidate_summary",
            Call::Judge => "judge_duplicates",
            Call::ClassifyEntities => "classify_entities",
            Call::ClassifyRelations => "classify_relations",
        }
    }

    /// Extraction errors read `entity extraction HTTP n`; the rest `chat completion HTTP n`.
    fn error_label(self) -> &'static str {
        match self {
            Call::Entities => "entity extraction",
            Call::Edges => "edge extraction",
            _ => "chat completion",
        }
    }
}

enum Kind {
    Entities,
    Edges,
    Text(String),
}

pub(crate) fn text_response(backend: Backend, text: &str) -> String {
    match backend {
        Backend::Anthropic => json!({
            "stop_reason": "end_turn",
            "content": [{"type": "text", "text": text}],
            "usage": {"input_tokens": 3, "output_tokens": 2}
        })
        .to_string(),
        _ => json!({
            "choices": [{"finish_reason": "stop", "message": {"content": text}}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2}
        })
        .to_string(),
    }
}

fn body_for(backend: Backend, kind: &Kind) -> String {
    let entities =
        json!({"entities": [{"name": "Alice", "entity_type": "Person", "summary": "s"}]});
    let edges = json!({"edges": []});
    match (backend, kind) {
        (Backend::Anthropic, Kind::Entities) => json!({
            "stop_reason": "tool_use",
            "content": [{"type": "tool_use", "id": "t", "name": "extract_entities", "input": entities}],
            "usage": {"input_tokens": 3, "output_tokens": 2}
        })
        .to_string(),
        (Backend::Anthropic, Kind::Edges) => json!({
            "stop_reason": "tool_use",
            "content": [{"type": "tool_use", "id": "t", "name": "extract_edges", "input": edges}],
            "usage": {"input_tokens": 3, "output_tokens": 2}
        })
        .to_string(),
        (b, Kind::Entities) => text_response(b, &entities.to_string()),
        (b, Kind::Edges) => text_response(b, &edges.to_string()),
        (b, Kind::Text(t)) => text_response(b, t),
    }
}

fn ok_for(backend: Backend, call: Call) -> String {
    let kind = match call {
        Call::Entities => Kind::Entities,
        Call::Edges => Kind::Edges,
        Call::Consolidate => Kind::Text(r#"{"summary": "merged"}"#.to_string()),
        Call::Judge => Kind::Text(r#"{"verdicts": [{"id": 0, "duplicate": true}]}"#.to_string()),
        Call::ClassifyEntities | Call::ClassifyRelations => Kind::Text(
            if backend == Backend::Anthropic {
                r#"["Person"]"#
            } else {
                r#"{"types": ["Person"]}"#
            }
            .to_string(),
        ),
    };
    body_for(backend, &kind)
}

/// The full response sequence a successful run of `call` consumes, with `faults` injected in
/// front of the request under test. `extract` sends entities first, then edges.
fn script_for(backend: Backend, call: Call, faults: Vec<Act>) -> Vec<Act> {
    match call {
        Call::Entities => {
            let mut s = faults;
            s.push(ok_act(body_for(backend, &Kind::Entities)));
            s.push(ok_act(body_for(backend, &Kind::Edges)));
            s
        }
        Call::Edges => {
            let mut s = vec![ok_act(body_for(backend, &Kind::Entities))];
            s.extend(faults);
            s.push(ok_act(body_for(backend, &Kind::Edges)));
            s
        }
        _ => {
            let mut s = faults;
            s.push(ok_act(ok_for(backend, call)));
            s
        }
    }
}

/// Requests sent when the faulted request fails for good: `extract` sends entities first, so
/// a failing edge request comes second.
fn failed_requests(call: Call, faulted_attempts: usize) -> usize {
    faulted_attempts + usize::from(call == Call::Edges)
}

/// How many requests a *successful* run of `call` makes with `n_faults` faulted attempts.
fn expected_requests(call: Call, n_faults: usize) -> usize {
    n_faults
        + if matches!(call, Call::Entities | Call::Edges) {
            2
        } else {
            1
        }
}

/// How many faulted attempts the harness absorbs on this backend per `fault`: a UDS dropped
/// connection is first re-dialed (one extra request, not a shared retry), so it takes two
/// drops to fail one shared attempt.
fn drops_per_attempt(backend: Backend) -> usize {
    match backend {
        #[cfg(unix)]
        Backend::OaiUds => 2,
        _ => 1,
    }
}

pub(crate) struct Fixture {
    pub(crate) ex: Box<dyn Extractor>,
    pub(crate) sink: Arc<CaptureSink>,
    pub(crate) stub: Arc<Stub>,
    _dir: Option<TempDir>,
}

pub(crate) async fn fixture(
    backend: Backend,
    stub: Arc<Stub>,
    timeout: Option<Duration>,
) -> Fixture {
    let sink = Arc::new(CaptureSink::new());
    let dyn_sink: Arc<dyn TelemetrySink> = sink.clone();
    #[cfg_attr(not(unix), allow(unused_mut))] // assigned only by the unix-only UDS arm
    let mut dir = None;
    let ex: Box<dyn Extractor> = match backend {
        Backend::Anthropic => {
            let base = spawn_tcp(Arc::clone(&stub)).await;
            let mut a = AnthropicExtractor::with_url(
                "claude-haiku-4-5-20251001".to_string(),
                "k".to_string(),
                format!("{base}/v1/messages"),
                dyn_sink,
            );
            if let Some(t) = timeout {
                a = a.with_request_timeout(t);
            }
            Box::new(a)
        }
        Backend::OaiHttp => {
            let base = spawn_tcp(Arc::clone(&stub)).await;
            let mut o =
                OaiExtractor::new_http(format!("{base}/v1/chat/completions"), "m", dyn_sink);
            if let Some(t) = timeout {
                o = o.with_request_timeout(t);
            }
            Box::new(o)
        }
        #[cfg(unix)]
        Backend::OaiUds => {
            let d = TempDir::new().unwrap();
            let path = d.path().join("s.sock");
            spawn_uds(Arc::clone(&stub), &path).await;
            dir = Some(d);
            Box::new(OaiExtractor::new_uds(path.to_str().unwrap(), "m", dyn_sink))
        }
    };
    Fixture {
        ex,
        sink,
        stub,
        _dir: dir,
    }
}

fn opts() -> ExtractOptions<'static> {
    ExtractOptions {
        episode_body: "Alice met Bob.",
        group_id: "g",
        source_type: SourceType::Text,
        custom_instructions: None,
        reference_time: "2026-01-01T00:00:00Z",
        ontology: None,
        chunk_key: None,
        document_context: None,
    }
}

async fn invoke(ex: &dyn Extractor, call: Call) -> Result<String, Error> {
    match call {
        Call::Entities | Call::Edges => ex.extract(opts()).await.map(|o| {
            format!(
                "{:?}",
                o.result
                    .entities
                    .iter()
                    .map(|e| &e.name)
                    .collect::<Vec<_>>()
            )
        }),
        Call::Consolidate => ex.consolidate_summary("Alice", "old", "new").await,
        Call::Judge => {
            let side = |n: &str| DedupSide {
                name: n.to_string(),
                entity_type: String::new(),
                summary: String::new(),
            };
            ex.judge_duplicates(&[DuplicatePair {
                existing: side("A"),
                incoming: side("B"),
            }])
            .await
            .map(|v| format!("{v:?}"))
        }
        Call::ClassifyEntities => ex
            .classify_entities(&[("Alice", "x")], None)
            .await
            .map(|v| format!("{v:?}")),
        Call::ClassifyRelations => ex
            .classify_relations(&[("Alice knows Bob", "")], &[("KNOWS".to_string(), None)])
            .await
            .map(|v| format!("{v:?}")),
    }
}

fn throttle(code: u16, retry_after: Option<&'static str>) -> Act {
    Act::Status(code, retry_after, r#"{"error":"slow down"}"#.to_string())
}

fn retry_events(sink: &CaptureSink) -> Vec<Value> {
    sink.events()
        .into_iter()
        .filter(|e| matches!(e, TelemetryEvent::LlmRetry { .. }))
        .map(|e| serde_json::to_value(e).unwrap())
        .collect()
}

// ── Rate limiting: retried on every backend and call type ───────────────────

#[tokio::test(start_paused = true)]
async fn status_then_success_is_retried_on_every_backend_and_call() {
    // (status, Retry-After, retried on the OpenAI-compatible backends?)
    let cases = [
        (429, None, true),
        (429, Some("1"), true),
        (503, None, true),
        (503, Some("2"), true),
        (529, None, false),
    ];
    for backend in backends() {
        for call in CALLS {
            for (status, ra, oai_retries) in cases {
                let retried = backend == Backend::Anthropic || oai_retries;
                let stub = Stub::scripted(script_for(backend, call, vec![throttle(status, ra)]));
                let fx = fixture(backend, stub, None).await;
                let r = invoke(fx.ex.as_ref(), call).await;
                let label = format!("{backend:?} {call:?} {status} ra={ra:?}");
                if retried {
                    r.unwrap_or_else(|e| panic!("{label}: {e}"));
                    assert_eq!(fx.stub.count(), expected_requests(call, 1), "{label}");
                    let ev = retry_events(&fx.sink);
                    assert_eq!(ev.len(), 1, "{label}: {ev:?}");
                    assert_eq!(ev[0]["call"], call.telemetry_name(), "{label}");
                    assert_eq!(ev[0]["reason"], "rate_limited", "{label}");
                    assert_eq!(ev[0]["status"], status, "{label}");
                    assert_eq!(ev[0]["outcome"], "retry", "{label}");
                } else {
                    // 529 is Anthropic-only: elsewhere it fails at once, with no retry.
                    let e = r.expect_err(&label);
                    assert!(e.to_string().contains("529"), "{label}: {e}");
                    assert_eq!(fx.stub.count(), failed_requests(call, 1), "{label}");
                }
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn non_retryable_status_fails_at_once_with_one_request() {
    for backend in backends() {
        for call in CALLS {
            for status in [400, 401, 403, 404, 422, 500, 502, 504] {
                let stub = Stub::scripted(script_for(backend, call, vec![throttle(status, None)]));
                let fx = fixture(backend, stub, None).await;
                let label = format!("{backend:?} {call:?} {status}");
                let e = invoke(fx.ex.as_ref(), call).await.expect_err(&label);
                assert!(e.to_string().contains(&status.to_string()), "{label}: {e}");
                assert!(!e.to_string().contains("retries"), "{label}: {e}");
                assert_eq!(fx.stub.count(), failed_requests(call, 1), "{label}");
                assert!(retry_events(&fx.sink).is_empty(), "{label}");
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn persistent_429_gives_up_after_three_retries_naming_the_status() {
    for backend in backends() {
        for call in CALLS {
            // The faulted request is retried 3 times (4 requests) and then fails.
            let faults: Vec<Act> = (0..4).map(|_| throttle(429, None)).collect();
            let stub = Stub::scripted(script_for(backend, call, faults));
            let fx = fixture(backend, stub, None).await;
            let label = format!("{backend:?} {call:?}");
            let e = invoke(fx.ex.as_ref(), call).await.expect_err(&label);
            let want = format!("{} HTTP 429 (after 3 retries)", call.error_label());
            assert!(e.to_string().contains(&want), "{label}: {e}");
            assert_eq!(fx.stub.count(), failed_requests(call, 4), "{label}");
            let ev = retry_events(&fx.sink);
            assert_eq!(ev.len(), 4, "{label}: 3 retries + 1 give-up");
            let last = ev.last().unwrap();
            assert_eq!(last["outcome"], "give_up", "{label}");
            assert_eq!(last["status"], 429, "{label}");
            assert_eq!(last["call"], call.telemetry_name(), "{label}");
        }
    }
}

// ── Transport failures ──────────────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn dropped_connection_then_success_is_retried_on_every_backend_and_call() {
    for backend in backends() {
        for call in CALLS {
            // On UDS the first drop is absorbed by the existing one-shot re-dial, so it takes
            // a second drop to reach the shared policy: exactly one shared retry either way.
            let faults = vec![Act::Drop; drops_per_attempt(backend)];
            let n_faults = faults.len();
            let stub = Stub::scripted(script_for(backend, call, faults));
            let fx = fixture(backend, stub, None).await;
            let label = format!("{backend:?} {call:?}");
            invoke(fx.ex.as_ref(), call)
                .await
                .unwrap_or_else(|e| panic!("{label}: {e}"));
            assert_eq!(
                fx.stub.count(),
                expected_requests(call, n_faults),
                "{label}"
            );
            let ev = retry_events(&fx.sink);
            assert_eq!(ev.len(), 1, "{label}: {ev:?}");
            assert_eq!(ev[0]["reason"], "transport", "{label}");
            assert!(ev[0]["status"].is_null(), "{label}");
            assert_eq!(ev[0]["call"], call.telemetry_name(), "{label}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn persistent_transport_failure_says_it_was_retried_and_names_the_cause() {
    for backend in backends() {
        for call in CALLS {
            // Four shared attempts, each `drops_per_attempt` requests (UDS re-dials once each).
            let faults = vec![Act::Drop; 4 * drops_per_attempt(backend)];
            let n = faults.len();
            let stub = Stub::scripted(script_for(backend, call, faults));
            let fx = fixture(backend, stub, None).await;
            let label = format!("{backend:?} {call:?}");
            let e = invoke(fx.ex.as_ref(), call).await.expect_err(&label);
            let msg = e.to_string();
            assert!(msg.contains("failed after 3 retries"), "{label}: {msg}");
            assert!(msg.contains("transport error"), "{label}: {msg}");
            assert!(
                !msg.contains("127.0.0.1"),
                "{label}: the endpoint URL must not leak: {msg}"
            );
            let sent = failed_requests(call, n);
            // The UDS re-dial is independent of the shared budget: it neither consumes a shared
            // retry nor is consumed by one.
            assert_eq!(fx.stub.count(), sent, "{label}");
            let ev = retry_events(&fx.sink);
            let last = ev.last().unwrap();
            assert_eq!(last["outcome"], "give_up", "{label}");
            assert_eq!(last["reason"], "transport", "{label}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn mixed_failures_share_one_attempt_budget() {
    for backend in backends() {
        let faults = vec![
            Act::Drop,
            throttle(429, None),
            Act::Drop,
            throttle(503, None),
        ];
        let faults = if drops_per_attempt(backend) == 2 {
            // Keep it to the shared policy: double each drop for the UDS re-dial.
            vec![
                Act::Drop,
                Act::Drop,
                throttle(429, None),
                Act::Drop,
                Act::Drop,
                throttle(503, None),
            ]
        } else {
            faults
        };
        let stub = Stub::scripted(script_for(backend, Call::Consolidate, faults));
        let fx = fixture(backend, stub, None).await;
        let e = invoke(fx.ex.as_ref(), Call::Consolidate)
            .await
            .expect_err(&format!("{backend:?}"));
        // 4 faulted attempts used the budget of 3 retries; the 5th request is never sent.
        assert!(
            e.to_string().contains("after 3 retries"),
            "{backend:?}: {e}"
        );
    }
}

// ── Timeouts are never retried (ADR-0040) ───────────────────────────────────

#[tokio::test]
async fn client_timeout_is_not_retried() {
    for backend in [Backend::Anthropic, Backend::OaiHttp] {
        let stub = Stub::scripted(vec![Act::Hang, ok_act(ok_for(backend, Call::Consolidate))]);
        let fx = fixture(backend, stub, Some(Duration::from_millis(300))).await;
        let e = invoke(fx.ex.as_ref(), Call::Consolidate)
            .await
            .expect_err(&format!("{backend:?}"));
        assert!(!e.to_string().contains("retries"), "{backend:?}: {e}");
        assert_eq!(fx.stub.count(), 1, "{backend:?}: exactly one request");
        assert!(retry_events(&fx.sink).is_empty(), "{backend:?}");
    }
}

// ── Consolidation ───────────────────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn consolidation_throttled_once_gives_the_consolidated_summary() {
    for backend in backends() {
        let plain = Stub::scripted(script_for(backend, Call::Consolidate, vec![]));
        let throttled = Stub::scripted(script_for(
            backend,
            Call::Consolidate,
            vec![throttle(429, Some("1"))],
        ));
        let a = invoke(
            fixture(backend, plain, None).await.ex.as_ref(),
            Call::Consolidate,
        )
        .await;
        let b = invoke(
            fixture(backend, throttled, None).await.ex.as_ref(),
            Call::Consolidate,
        )
        .await;
        assert_eq!(a.unwrap(), "merged");
        assert_eq!(b.unwrap(), "merged", "{backend:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn consolidation_that_keeps_failing_errors_so_the_caller_falls_back() {
    for backend in backends() {
        let faults = vec![throttle(429, None); 4];
        let stub = Stub::scripted(script_for(backend, Call::Consolidate, faults));
        let fx = fixture(backend, stub, None).await;
        assert!(invoke(fx.ex.as_ref(), Call::Consolidate).await.is_err());
        assert_eq!(retry_events(&fx.sink).last().unwrap()["outcome"], "give_up");
    }
}

// ── Token usage is counted once per completion ──────────────────────────────

#[tokio::test(start_paused = true)]
async fn retried_attempts_do_not_double_count_token_usage() {
    for backend in backends() {
        let stub = Stub::scripted(script_for(
            backend,
            Call::Consolidate,
            vec![throttle(429, None), Act::Drop, throttle(503, None)],
        ));
        let fx = fixture(backend, stub, None).await;
        // The scripted Drop is absorbed (twice on UDS only if a second Drop follows; here one
        // Drop is re-dialed on UDS, which resends into the 503 — still retried, still one usage).
        invoke(fx.ex.as_ref(), Call::Consolidate).await.unwrap();
        let usage = fx
            .sink
            .events()
            .iter()
            .filter(|e| matches!(e, TelemetryEvent::TokenUsage { .. }))
            .count();
        assert_eq!(
            usage, 1,
            "{backend:?}: only the successful completion is counted"
        );
    }
}

// ── Independence from the one-shot output-token-cap retry (Anthropic) ───────

#[tokio::test(start_paused = true)]
async fn rate_limit_retry_and_token_cap_retry_do_not_consume_each_other() {
    // 429, then a reply with no text block that stopped on max_tokens (cap retry), then 429
    // again, then success: both retries happen, neither starves the other.
    let capped = json!({
        "stop_reason": "max_tokens",
        "content": [{"type": "thinking", "thinking": "..."}],
        "usage": {"input_tokens": 3, "output_tokens": 2}
    })
    .to_string();
    let stub = Stub::scripted(vec![
        throttle(429, None),
        ok_act(capped),
        throttle(429, None),
        throttle(503, None),
        ok_act(text_response(
            Backend::Anthropic,
            r#"{"summary": "merged"}"#,
        )),
    ]);
    let fx = fixture(Backend::Anthropic, stub, None).await;
    let r = invoke(fx.ex.as_ref(), Call::Consolidate).await;
    assert_eq!(r.unwrap(), "merged");
    assert_eq!(fx.stub.count(), 5);
}

// ── Deadline / cancel: no request after the caller gave up ──────────────────

// Real time on purpose: with a paused clock the runtime would advance past the caller's
// deadline while the stub's reply was still in flight.
#[tokio::test]
async fn a_cancelled_call_stops_waiting_and_sends_nothing_further() {
    for backend in backends() {
        let stub = Stub::scripted(script_for(
            backend,
            Call::Consolidate,
            vec![throttle(429, Some("900"))],
        ));
        let fx = fixture(backend, stub, None).await;
        // The caller's deadline fires while the call sleeps on a long Retry-After.
        let r = tokio::time::timeout(
            Duration::from_millis(700),
            invoke(fx.ex.as_ref(), Call::Consolidate),
        )
        .await;
        assert!(
            r.is_err(),
            "{backend:?}: still waiting when the deadline fired"
        );
        assert_eq!(
            fx.stub.count(),
            1,
            "{backend:?}: the throttled attempt was sent"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            fx.stub.count(),
            1,
            "{backend:?}: no request after the deadline"
        );
    }
}
