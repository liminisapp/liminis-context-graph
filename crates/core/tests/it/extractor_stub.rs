//! Scripted stub server and call-type matrix for the extractor retry tests (#1015, ADR-1015).
//!
//! Shared by `tests/extractor_retry.rs` (standalone: needs tokio's paused clock, see ADR-1021)
//! and `extractor_retry_graph` in the consolidated `it` binary, which uses only the stub server
//! and no paused time.

#![allow(dead_code, unused_imports)]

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

pub(crate) type Handler = Box<dyn Fn(usize, &str) -> Act + Send + Sync>;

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

pub(crate) async fn serve_conn<S: AsyncRead + AsyncWrite + Unpin>(stream: S, stub: Arc<Stub>) {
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
pub(crate) async fn spawn_uds(stub: Arc<Stub>, path: &std::path::Path) {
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
pub(crate) enum Call {
    Entities,
    Edges,
    Consolidate,
    Judge,
    ClassifyEntities,
    ClassifyRelations,
}

pub(crate) const CALLS: [Call; 6] = [
    Call::Entities,
    Call::Edges,
    Call::Consolidate,
    Call::Judge,
    Call::ClassifyEntities,
    Call::ClassifyRelations,
];

impl Call {
    pub(crate) fn telemetry_name(self) -> &'static str {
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
    pub(crate) fn error_label(self) -> &'static str {
        match self {
            Call::Entities => "entity extraction",
            Call::Edges => "edge extraction",
            _ => "chat completion",
        }
    }
}

pub(crate) enum Kind {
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

pub(crate) fn body_for(backend: Backend, kind: &Kind) -> String {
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

pub(crate) fn ok_for(backend: Backend, call: Call) -> String {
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
pub(crate) fn script_for(backend: Backend, call: Call, faults: Vec<Act>) -> Vec<Act> {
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
pub(crate) fn failed_requests(call: Call, faulted_attempts: usize) -> usize {
    faulted_attempts + usize::from(call == Call::Edges)
}

/// How many requests a *successful* run of `call` makes with `n_faults` faulted attempts.
pub(crate) fn expected_requests(call: Call, n_faults: usize) -> usize {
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
pub(crate) fn drops_per_attempt(backend: Backend) -> usize {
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

pub(crate) fn opts() -> ExtractOptions<'static> {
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

pub(crate) async fn invoke(ex: &dyn Extractor, call: Call) -> Result<String, Error> {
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

pub(crate) fn throttle(code: u16, retry_after: Option<&'static str>) -> Act {
    Act::Status(code, retry_after, r#"{"error":"slow down"}"#.to_string())
}

pub(crate) fn retry_events(sink: &CaptureSink) -> Vec<Value> {
    sink.events()
        .into_iter()
        .filter(|e| matches!(e, TelemetryEvent::LlmRetry { .. }))
        .map(|e| serde_json::to_value(e).unwrap())
        .collect()
}
