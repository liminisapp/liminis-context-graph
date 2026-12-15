//! Per-connection request loop (issue #861, ADR-0861).
//!
//! One task per connection, strictly one request at a time. For the two *cooperative* ingest
//! methods ([`COOPERATIVE_CANCEL_METHODS`]) the loop additionally watches the socket while the
//! request runs, so a client that disconnects (a timeout followed by a retry on a new connection)
//! cancels the abandoned request at its next pre-commit cancellation point instead of leaving the
//! service to finish — and bill for — work nobody is waiting for.
//!
//! The loop is generic over the stream and over a dispatch closure so it can be driven in tests
//! with `tokio::io::duplex` and a fake dispatcher (the service crate has no lib target).

use std::collections::VecDeque;
use std::future::Future;

use lcg_core::{ipc::IpcRequest, IpcResponse};
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{mpsc::UnboundedReceiver, mpsc::UnboundedSender, Notify},
};
use tokio_util::sync::CancellationToken;

/// The loopback TCP listener's token (issue #1042): the HMAC key of the challenge-response
/// handshake ([`crate::tcp_auth`]).
///
/// The handshake needs the raw key, so the server holds the token bytes in memory for its
/// lifetime. It never sends them, logs them or writes them anywhere but the token file. `Debug`
/// is redacted, so the value can never be printed by accident.
#[cfg_attr(windows, allow(dead_code))]
pub struct ExpectedToken(Vec<u8>);

#[cfg_attr(windows, allow(dead_code))]
impl ExpectedToken {
    pub fn from_token(token: &str) -> Self {
        Self(token.as_bytes().to_vec())
    }

    /// Whether `proof` is the client proof for this port and these nonces. `port` is the
    /// listener's own bound port, never the peer's. Constant time: the expected proof is always
    /// computed in full and compared without an early exit.
    pub fn verify_client(
        &self,
        port: u16,
        server_nonce: &crate::tcp_auth::Nonce,
        client_nonce: &crate::tcp_auth::Nonce,
        proof: &crate::tcp_auth::Proof,
    ) -> bool {
        let want = crate::tcp_auth::client_proof(&self.0, port, server_nonce, client_nonce);
        crate::tcp_auth::ct_eq(&want, proof)
    }

    /// Whether this is exactly `token` (tests only; production compares proofs, never tokens).
    #[cfg(test)]
    pub fn matches(&self, token: &str) -> bool {
        self.0 == token.as_bytes()
    }

    /// The server proof for this port and these nonces; `port` as for [`Self::verify_client`].
    pub fn server_proof(
        &self,
        port: u16,
        client_nonce: &crate::tcp_auth::Nonce,
        server_nonce: &crate::tcp_auth::Nonce,
    ) -> crate::tcp_auth::Proof {
        crate::tcp_auth::server_proof(&self.0, port, client_nonce, server_nonce)
    }
}

impl std::fmt::Debug for ExpectedToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ExpectedToken(..)")
    }
}

/// The method name of the authentication request every TCP connection must send first.
pub const AUTH_METHOD: &str = "auth";

/// Largest first line a TCP connection may send before it has authenticated (FR-014). A
/// well-formed `auth` request (two 64-character hex values) fits many times over.
pub const PREAUTH_MAX_LINE_BYTES: usize = 4096;

/// How long a TCP connection may take to send its complete first line (FR-014).
pub const PREAUTH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How many TCP connections may be awaiting authentication at once; further connections are
/// closed at accept (`auth_backlog`) until one finishes authenticating or is refused.
#[cfg_attr(windows, allow(dead_code))]
pub const PREAUTH_MAX_CONNECTIONS: usize = 64;

/// JSON-RPC error code: the first line on a TCP connection was not an `auth` request.
pub const AUTH_REQUIRED_CODE: i32 = -32008;
/// JSON-RPC error code: an `auth` request carried a wrong, malformed or missing proof or client
/// nonce.
pub const AUTH_FAILED_CODE: i32 = -32009;

/// Pre-authentication state for one TCP connection (issue #1042). `None` for the Unix socket and
/// the Windows named pipe, which need no authentication.
#[cfg_attr(windows, allow(dead_code))]
pub struct AuthGate {
    pub expected: std::sync::Arc<ExpectedToken>,
    /// Held while the connection is unauthenticated; dropped as soon as pre-auth ends. Never
    /// read: holding it is the point.
    #[allow(dead_code)]
    pub permit: Option<tokio::sync::OwnedSemaphorePermit>,
    /// The peer address, for the refusal log line.
    pub peer: String,
    /// This connection's fresh random nonce, sent in the `auth_challenge` greeting.
    pub server_nonce: crate::tcp_auth::Nonce,
    /// The listener's own bound port (the accepted stream's local port, never the peer's),
    /// bound into both handshake proofs so a relay on another port fails them.
    pub local_port: u16,
    /// [`PREAUTH_TIMEOUT`] in production; tests use a short one.
    pub timeout: std::time::Duration,
}

/// Why a TCP connection was refused before authenticating. Logged, never the token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(windows, allow(dead_code))]
enum Refusal {
    AuthRequired,
    AuthFailed,
    AuthTimeout,
    /// The client closed before sending a first line.
    ClosedBeforeAuth,
}

impl Refusal {
    #[cfg_attr(windows, allow(dead_code))]
    fn reason(self) -> &'static str {
        match self {
            Refusal::AuthRequired => "auth_required",
            Refusal::AuthFailed => "auth_failed",
            Refusal::AuthTimeout => "auth_timeout",
            Refusal::ClosedBeforeAuth => "closed_before_auth",
        }
    }
}

/// Refusal log lines written per [`REFUSAL_LOG_WINDOW`] before the rest are only counted.
pub const REFUSAL_LOG_BURST: u32 = 10;
/// The window over which [`REFUSAL_LOG_BURST`] applies.
pub const REFUSAL_LOG_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);

/// Rate limit for the TCP refusal log. Any local process can open and close connections in a
/// tight loop without the token, and each refusal would otherwise write one stderr line, so a
/// daemon whose stderr goes to a file could have its log grown without bound at the attacker's
/// connection rate. Each window logs the first [`REFUSAL_LOG_BURST`] refusals individually and
/// counts the rest by reason; the counts are logged as one summary line when the next refusal
/// arrives in a later window. Nothing flushes them otherwise: if a flood ends and no further
/// refusal arrives, its suppressed refusals are never logged, not even as counts.
#[cfg_attr(windows, allow(dead_code))]
struct RefusalLog {
    state: std::sync::Mutex<RefusalLogState>,
}

#[cfg_attr(windows, allow(dead_code))]
struct RefusalLogState {
    window_start: Option<std::time::Instant>,
    logged: u32,
    suppressed: std::collections::BTreeMap<&'static str, u64>,
}

/// What to write for one refusal.
#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(windows, allow(dead_code))]
struct RefusalLogDecision {
    /// Refusals suppressed in the previous window, by reason, to report before this one.
    report_suppressed: std::collections::BTreeMap<&'static str, u64>,
    /// Whether to write this refusal's own line.
    log_this: bool,
}

#[cfg_attr(windows, allow(dead_code))]
impl RefusalLog {
    const fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(RefusalLogState {
                window_start: None,
                logged: 0,
                suppressed: std::collections::BTreeMap::new(),
            }),
        }
    }

    fn admit(&self, now: std::time::Instant, reason: &'static str) -> RefusalLogDecision {
        let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut report_suppressed = std::collections::BTreeMap::new();
        if s.window_start
            .is_none_or(|w| now.saturating_duration_since(w) >= REFUSAL_LOG_WINDOW)
        {
            report_suppressed = std::mem::take(&mut s.suppressed);
            s.window_start = Some(now);
            s.logged = 0;
        }
        let log_this = s.logged < REFUSAL_LOG_BURST;
        if log_this {
            s.logged += 1;
        } else {
            *s.suppressed.entry(reason).or_insert(0) += 1;
        }
        RefusalLogDecision {
            report_suppressed,
            log_this,
        }
    }
}

#[cfg_attr(windows, allow(dead_code))]
static REFUSAL_LOG: RefusalLog = RefusalLog::new();

/// Logs a refused TCP connection (never the token), rate-limited by [`REFUSAL_LOG`]. `reason` is
/// the stable reason name (`auth_required`, `auth_backlog`, ...); `detail`, if any, follows it.
#[cfg_attr(windows, allow(dead_code))]
pub fn log_tcp_refusal(
    peer: &dyn std::fmt::Display,
    reason: &'static str,
    detail: Option<&dyn std::fmt::Display>,
) {
    let d = REFUSAL_LOG.admit(std::time::Instant::now(), reason);
    if !d.report_suppressed.is_empty() {
        let counts: Vec<String> = d
            .report_suppressed
            .iter()
            .map(|(r, n)| format!("{r}={n}"))
            .collect();
        eprintln!(
            "liminis-context-graph: further tcp connection refusals not logged individually in \
             the previous {}s window (rate limit {REFUSAL_LOG_BURST} per window): {}",
            REFUSAL_LOG_WINDOW.as_secs(),
            counts.join(" ")
        );
    }
    if d.log_this {
        match detail {
            Some(detail) => eprintln!(
                "liminis-context-graph: tcp connection from {peer} refused: {reason} ({detail})"
            ),
            None => {
                eprintln!("liminis-context-graph: tcp connection from {peer} refused: {reason}")
            }
        }
    }
}

/// Writes one response line and flushes it. Errors are ignored: the connection is about to close
/// or the next read will notice.
async fn write_value<W: AsyncWrite + Unpin>(writer: &mut W, value: &Value) {
    let json = serde_json::to_string(value).unwrap_or_default();
    let _ = writer.write_all(format!("{json}\n").as_bytes()).await;
    let _ = writer.flush().await;
}

/// The success response to an `auth` request (also the no-op answer after authentication and on
/// the socket or pipe).
fn auth_ok(id: Value) -> Value {
    serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {"authenticated": true}})
}

/// A pre-auth refusal. Fixed messages only: nothing from the client's line is echoed but its id.
#[cfg_attr(windows, allow(dead_code))]
fn auth_refusal(id: Value, refusal: Refusal) -> Value {
    let (code, message) = match refusal {
        Refusal::AuthFailed => (
            AUTH_FAILED_CODE,
            "authentication failed: params.proof is wrong, or params.client_nonce or \
             params.proof is missing or not 64 hex characters; compute the proof with the token \
             from the token file named in the endpoint file",
        ),
        _ => (
            AUTH_REQUIRED_CODE,
            "authentication required: answer the auth_challenge greeting with \
             {\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"auth\",\"params\":{\"client_nonce\":\
             \"<64 hex>\",\"proof\":\"<64 hex>\"}} as the first line",
        ),
    };
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message, "data": {"reason": refusal.reason()}}
    })
}

/// Reads and checks the first line of a gated connection on the connection's own reader, so bytes
/// pipelined after the `auth` line stay buffered for the request loop. On refusal the response (if
/// any) has been written; the caller logs and closes.
#[cfg_attr(windows, allow(dead_code))]
async fn preauth<R, W>(
    lines: &mut BoundedLines<R>,
    writer: &mut W,
    gate: &AuthGate,
) -> Result<(), Refusal>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    // The greeting and the client's first line share one time bound (FR-014): a peer that never
    // reads its socket cannot hold the connection by stalling the greeting write.
    let deadline = tokio::time::Instant::now() + gate.timeout;
    let greeting = crate::tcp_auth::challenge(&gate.server_nonce);
    if tokio::time::timeout_at(deadline, write_value(writer, &greeting))
        .await
        .is_err()
    {
        return Err(Refusal::AuthTimeout);
    }
    let item = match tokio::time::timeout_at(deadline, lines.next_item()).await {
        Err(_) => return Err(Refusal::AuthTimeout),
        Ok(Ok(None)) => return Err(Refusal::ClosedBeforeAuth),
        // Not UTF-8, or a read error: nothing sensible to answer.
        Ok(Err(_)) => return Err(Refusal::AuthRequired),
        Ok(Ok(Some(item))) => item,
    };
    let Item::Line(line) = item else {
        // Over the pre-auth size bound.
        write_value(writer, &auth_refusal(Value::Null, Refusal::AuthRequired)).await;
        return Err(Refusal::AuthRequired);
    };
    // Parsed as a plain `Value`, never as `IpcRequest`, so no serde error text (which can quote
    // the input) is ever produced or echoed.
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line.trim()) else {
        write_value(writer, &auth_refusal(Value::Null, Refusal::AuthRequired)).await;
        return Err(Refusal::AuthRequired);
    };
    let id = match obj.get("id") {
        Some(v @ (Value::String(_) | Value::Number(_))) => v.clone(),
        _ => Value::Null,
    };
    if obj.get("method").and_then(Value::as_str) != Some(AUTH_METHOD) {
        write_value(writer, &auth_refusal(id, Refusal::AuthRequired)).await;
        return Err(Refusal::AuthRequired);
    }
    let hex_param = |name: &str| {
        obj.get("params")
            .and_then(|p| p.get(name))
            .and_then(Value::as_str)
            .and_then(crate::tcp_auth::from_hex_32)
    };
    let verified = match (hex_param("client_nonce"), hex_param("proof")) {
        (Some(client_nonce), Some(proof))
            if gate.expected.verify_client(
                gate.local_port,
                &gate.server_nonce,
                &client_nonce,
                &proof,
            ) =>
        {
            Some(client_nonce)
        }
        _ => None,
    };
    let Some(client_nonce) = verified else {
        write_value(writer, &auth_refusal(id, Refusal::AuthFailed)).await;
        return Err(Refusal::AuthFailed);
    };
    let proof = gate
        .expected
        .server_proof(gate.local_port, &client_nonce, &gate.server_nonce);
    write_value(
        writer,
        &serde_json::json!({
            "jsonrpc": "2.0", "id": id,
            "result": {"authenticated": true, "server_proof": crate::tcp_auth::to_hex(&proof)},
        }),
    )
    .await;
    Ok(())
}

/// Methods whose in-flight request is cancelled when the client disconnects. Everything else
/// keeps the pre-#861 behaviour: run to completion with no socket watching.
pub const COOPERATIVE_CANCEL_METHODS: &[&str] = &[
    "knowledge_process_chunk",
    "knowledge_process_document",
    "knowledge_process_batch",
];

/// Lines read off the socket while a cooperative request runs (pipelined requests). Once this
/// many are buffered the reader is no longer polled, which also pauses disconnect detection;
/// the cap bounds memory, and a well-behaved client sends one request at a time.
const MAX_PENDING_LINES: usize = 8;

/// How often a streaming cooperative request writes a `{"type":"progress","phase":"heartbeat"}`
/// frame while it is otherwise silent (e.g. the long LLM call between the `extract` and `commit`
/// frames). Clients that apply a per-line idle read timeout (the attached MCP backend, 30 s by
/// default) would otherwise drop the connection mid-extraction, which now cancels the ingest.
/// Only sent when the caller asked for progress; token-less requests never see a frame.
const HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

/// Upper bound on one progress/heartbeat frame write while a cooperative request runs. The
/// dispatch future is polled inline, so a client that stops reading its socket would otherwise
/// stall the request (even a commit holding the group write lock) once the socket buffer fills.
/// A write that cannot finish in this time is treated as a disconnect.
const FRAME_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Writes one frame, returning `false` if the write failed or did not finish within `limit`
/// (both mean the client is gone or not reading). A timed-out write may leave a partial line on
/// the socket, so the caller must not write to it again.
async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    bytes: &[u8],
    limit: std::time::Duration,
) -> bool {
    matches!(
        tokio::time::timeout(limit, writer.write_all(bytes)).await,
        Ok(Ok(()))
    )
}

/// Answers "has the peer fully closed its end (it can no longer receive)?" without consuming
/// any input or writing any byte. Consulted only after read EOF: EOF alone cannot tell a client
/// that hung up from one that merely half-closed its write side (`shutdown(SHUT_WR)`, `socat`,
/// `nc -N`) and is still waiting for the response.
pub type PeerGone = std::sync::Arc<dyn Fn() -> bool + Send + Sync>;

/// A connection stream that can report whether its peer has fully closed.
pub trait PeerProbe {
    /// Built before the stream is split; the returned probe is only used while the connection
    /// task still owns the stream, so a raw descriptor captured here stays valid.
    fn peer_gone_probe(&self) -> PeerGone;
}

/// How often a half-closed peer is re-checked for a later full close while a request runs.
const HALF_CLOSE_RECHECK: std::time::Duration = std::time::Duration::from_millis(100);

/// Unix sockets: a peer that closed fully raises `POLLHUP` on our end (Linux: both directions
/// shut down; macOS: `SS_CANTRCVMORE` and `SS_CANTSENDMORE`); a peer that only shut its write
/// side leaves us writable with no hang-up. `POLLOUT` is requested because macOS reports nothing
/// for an empty event mask.
#[cfg(unix)]
fn fd_fully_closed(fd: std::os::fd::RawFd) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: `pfd` is a valid, initialised pollfd and the count is 1.
    let ready = unsafe { libc::poll(&mut pfd, 1, 0) };
    ready > 0 && pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}

#[cfg(unix)]
impl PeerProbe for tokio::net::UnixStream {
    fn peer_gone_probe(&self) -> PeerGone {
        use std::os::fd::AsRawFd;
        let fd = self.as_raw_fd();
        std::sync::Arc::new(move || fd_fully_closed(fd))
    }
}

/// Loopback TCP (issue #1042): read EOF means the client is gone. A TCP peer that calls
/// `close()` sends only a FIN, which looks exactly like a half-close (`shutdown(SHUT_WR)`) until
/// something is written and the peer answers with a reset. Reusing the Unix probe would therefore
/// let a TCP client that timed out and closed keep its `process_chunk` running to commit, breaking
/// cancel-on-disconnect (FR-022). ADR-0861's half-close carve-out is Unix-socket-only; a TCP
/// client must not half-close while it waits for a response (ADR-1042).
impl PeerProbe for tokio::net::TcpStream {
    fn peer_gone_probe(&self) -> PeerGone {
        std::sync::Arc::new(|| true)
    }
}

/// Windows named pipes have no half-close: read EOF means the client closed.
#[cfg(windows)]
impl PeerProbe for tokio::net::windows::named_pipe::NamedPipeServer {
    fn peer_gone_probe(&self) -> PeerGone {
        std::sync::Arc::new(|| true)
    }
}

/// One unit read off the socket by [`BoundedLines`].
#[derive(Debug, PartialEq, Eq)]
enum Item {
    /// A complete line (terminator stripped), at most the limit in length.
    Line(String),
    /// A line crossed the limit. Its bytes were dropped without being kept; the reader is now
    /// skipping to the next newline.
    TooLarge,
    /// The oversized line kept going past the discard budget: stop reading and close.
    DiscardExhausted,
}

enum ReadState {
    Reading,
    /// Skipping the rest of an oversized line; `discarded` counts bytes dropped so far,
    /// including the ones seen before the limit was crossed.
    Discarding {
        discarded: usize,
    },
}

/// Chunk size of the buffered reader. Per-line memory is bounded by the limit plus this.
const READ_BUF_BYTES: usize = 64 * 1024;

/// How many multiples of the limit an oversized line may run on while being discarded before
/// the connection is closed instead of recovering.
const DISCARD_BUDGET_FACTOR: usize = 4;

/// Newline-delimited reader that never holds more than `limit` bytes of one line (issue #293,
/// ADR-0293). Replaces `BufReader::lines()`, which buffers without bound.
///
/// **Cancel safety.** [`BoundedLines::next_item`] is used as a `select!` branch while a
/// cooperative request runs, so dropping its future must not lose bytes. All state lives in the
/// struct (not in locals), and the only `.await` is `fill_buf`, which is cancel-safe; every
/// mutation after it is synchronous and ends with the matching `consume`.
///
/// **Boundary.** The limit applies to the bytes before `\n`, so the terminator does not count
/// (a trailing `\r` does). A line of exactly `limit` bytes is accepted; `limit + 1` is refused.
struct BoundedLines<R> {
    reader: BufReader<R>,
    limit: usize,
    buf: Vec<u8>,
    state: ReadState,
}

impl<R: AsyncRead + Unpin> BoundedLines<R> {
    fn new(reader: R, limit: usize) -> Self {
        Self {
            reader: BufReader::with_capacity(READ_BUF_BYTES, reader),
            limit,
            buf: Vec::new(),
            state: ReadState::Reading,
        }
    }

    /// Decode a completed line. Non-UTF-8 is `InvalidData`, as with `Lines` before #293.
    fn finish(&mut self) -> std::io::Result<Item> {
        let mut bytes = std::mem::take(&mut self.buf);
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
        String::from_utf8(bytes).map(Item::Line).map_err(|e| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, e.utf8_error().to_string())
        })
    }

    /// The next line, oversized-line marker, or `None` at EOF. Cancel-safe.
    async fn next_item(&mut self) -> std::io::Result<Option<Item>> {
        loop {
            let available = self.reader.fill_buf().await?;
            if available.is_empty() {
                // EOF. A final unterminated line is still a line (as `Lines` did); EOF in the
                // middle of an already-refused line just ends the connection.
                return match self.state {
                    ReadState::Discarding { .. } => {
                        self.state = ReadState::Reading;
                        Ok(None)
                    }
                    ReadState::Reading if self.buf.is_empty() => Ok(None),
                    ReadState::Reading => self.finish().map(Some),
                };
            }
            let newline = available.iter().position(|&b| b == b'\n');
            let n = available.len();
            match self.state {
                ReadState::Discarding { discarded } => match newline {
                    Some(i) => {
                        self.reader.consume(i + 1);
                        self.state = ReadState::Reading;
                    }
                    None => {
                        let discarded = discarded.saturating_add(n);
                        self.reader.consume(n);
                        if discarded > self.limit.saturating_mul(DISCARD_BUDGET_FACTOR) {
                            self.state = ReadState::Reading;
                            return Ok(Some(Item::DiscardExhausted));
                        }
                        self.state = ReadState::Discarding { discarded };
                    }
                },
                ReadState::Reading => {
                    let take = newline.unwrap_or(n);
                    let total = self.buf.len().saturating_add(take);
                    if total > self.limit {
                        // Over the limit: drop what is held and never decode it.
                        self.buf.clear();
                        self.buf.shrink_to_fit();
                        match newline {
                            // The whole line, terminator included, was already in this read.
                            Some(i) => self.reader.consume(i + 1),
                            None => {
                                self.reader.consume(n);
                                self.state = ReadState::Discarding { discarded: total };
                            }
                        }
                        return Ok(Some(Item::TooLarge));
                    }
                    self.buf.extend_from_slice(&available[..take]);
                    match newline {
                        Some(i) => {
                            self.reader.consume(i + 1);
                            return self.finish().map(Some);
                        }
                        None => self.reader.consume(n),
                    }
                }
            }
        }
    }
}

/// Bytes held in queued pipelined lines.
fn pending_bytes(pending: &VecDeque<Item>) -> usize {
    pending
        .iter()
        .map(|i| match i {
            Item::Line(l) => l.len(),
            _ => 0,
        })
        .sum()
}

/// How a cooperative request ended.
#[allow(clippy::large_enum_variant)]
enum Served {
    /// Ran to completion; write the response (and any frames still queued) to the client.
    /// `reader_failed` means a pipelined line was unreadable (not valid UTF-8): the request is
    /// still answered, then the connection closes, exactly as before #861.
    Done {
        resp: IpcResponse,
        reader_failed: bool,
    },
    /// The client went away. The request has already been cancelled and awaited; write nothing.
    Disconnected,
}

/// Serves one client connection. `parent` is the process-wide shutdown token: each cooperative
/// request gets a child of it, so shutdown still cascades while a disconnect cancels one request.
pub async fn handle_connection_with<S, F, Fut>(
    stream: S,
    parent: CancellationToken,
    dispatch: F,
    shutdown_notify: std::sync::Arc<Notify>,
    max_line_bytes: usize,
    gate: Option<AuthGate>,
) where
    S: AsyncRead + AsyncWrite + PeerProbe + Send + 'static,
    F: Fn(IpcRequest, CancellationToken, Option<UnboundedSender<Value>>) -> Fut,
    Fut: Future<Output = IpcResponse> + Send + 'static,
{
    let peer_gone = stream.peer_gone_probe();
    serve_connection(
        stream,
        parent,
        dispatch,
        shutdown_notify,
        HEARTBEAT_INTERVAL,
        FRAME_WRITE_TIMEOUT,
        peer_gone,
        max_line_bytes,
        gate,
    )
    .await;
}

/// [`handle_connection_with`] with an explicit heartbeat period (tests use a short one).
#[allow(clippy::too_many_arguments)]
async fn serve_connection<S, F, Fut>(
    stream: S,
    parent: CancellationToken,
    dispatch: F,
    shutdown_notify: std::sync::Arc<Notify>,
    heartbeat: std::time::Duration,
    write_timeout: std::time::Duration,
    peer_gone: PeerGone,
    max_line_bytes: usize,
    gate: Option<AuthGate>,
) where
    S: AsyncRead + AsyncWrite + Send + 'static,
    F: Fn(IpcRequest, CancellationToken, Option<UnboundedSender<Value>>) -> Fut,
    Fut: Future<Output = IpcResponse> + Send + 'static,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let mut lines = BoundedLines::new(reader, max_line_bytes);
    let mut pending: VecDeque<Item> = VecDeque::new();

    // Loopback TCP (issue #1042): the first line must authenticate. It is read on this same
    // reader under a much smaller limit, so a request pipelined behind the `auth` line is kept.
    if let Some(gate) = gate {
        lines.limit = PREAUTH_MAX_LINE_BYTES;
        let outcome = preauth(&mut lines, &mut writer, &gate).await;
        let peer = gate.peer.clone();
        drop(gate); // releases the pre-auth permit
        match outcome {
            Ok(()) => lines.limit = max_line_bytes,
            Err(refusal) => {
                log_tcp_refusal(&peer, refusal.reason(), None);
                let _ = writer.shutdown().await;
                return;
            }
        }
    }

    loop {
        let item = match pending.pop_front() {
            Some(i) => i,
            None => match lines.next_item().await {
                Ok(Some(i)) => i,
                _ => return,
            },
        };
        let line = match item {
            Item::Line(l) => l,
            Item::TooLarge => {
                // Refused before parsing or dispatch. The reader is already skipping the rest
                // of the line, so the next line on this connection is served normally.
                write_size_error(&mut writer, max_line_bytes).await;
                continue;
            }
            Item::DiscardExhausted => return,
        };
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }

        let req: IpcRequest = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                write_parse_error(&mut writer, e).await;
                continue;
            }
        };

        // `auth` (issue #1042) is answered here and never dispatched: on a TCP connection that
        // has already authenticated, and on the socket or pipe (which need no authentication),
        // it is a no-op success. Its params are never examined, logged or recorded, so a client
        // can use one code path for both transports and can never de-authenticate.
        if req.method == AUTH_METHOD {
            write_value(&mut writer, &auth_ok(req.id)).await;
            continue;
        }

        let is_close = req.method == "knowledge_close";
        let is_streaming = req
            .params
            .get("_progress_token")
            .map(|v| !v.is_null())
            .unwrap_or(false);
        let cooperative = COOPERATIVE_CANCEL_METHODS.contains(&req.method.as_str());

        let mut close_after = false;
        let resp = if cooperative {
            let method = req.method.clone();
            let cancel = parent.child_token();
            let (tx, rx) = if is_streaming {
                let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
                (Some(tx), Some(rx))
            } else {
                (None, None)
            };
            let fut = CatchPanic {
                req_id: req.id.clone(),
                fut: Box::pin(dispatch(req, cancel.clone(), tx)),
            };
            match serve_cooperative(
                &method,
                fut,
                &cancel,
                rx,
                &mut lines,
                &mut pending,
                &mut writer,
                heartbeat,
                write_timeout,
                &peer_gone,
                max_line_bytes,
            )
            .await
            {
                Served::Done {
                    resp,
                    reader_failed,
                } => {
                    close_after = reader_failed;
                    Some(resp)
                }
                // Queued pipelined requests never start: the client is gone.
                Served::Disconnected => return,
            }
        } else if is_streaming {
            handle_streaming_request(req, &parent, &dispatch, &mut writer).await
        } else {
            Some(dispatch(req, parent.clone(), None).await)
        };

        if let Some(resp) = resp {
            let json = serde_json::to_string(&resp).unwrap_or_default();
            let _ = writer.write_all(format!("{json}\n").as_bytes()).await;
        }

        if close_after {
            return;
        }

        if is_close {
            // Trigger graceful shutdown instead of std::process::exit(0) (R3).
            shutdown_notify.notify_one();
            return;
        }
    }
}

/// Polls a dispatch future inline but turns a panic into the same `Internal error` response the
/// spawned streaming path produced (a `JoinError`), so a panicking request answers the client
/// instead of killing the connection task. Never polled again after it returns `Ready`.
struct CatchPanic<Fut> {
    req_id: Value,
    fut: std::pin::Pin<Box<Fut>>,
}

impl<Fut: Future<Output = IpcResponse>> Future for CatchPanic<Fut> {
    type Output = IpcResponse;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<IpcResponse> {
        use std::task::Poll;
        let this = &mut *self;
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| this.fut.as_mut().poll(cx)))
        {
            Ok(poll) => poll,
            Err(_) => {
                eprintln!(
                    "liminis-context-graph: request handler panicked; returning Internal error"
                );
                Poll::Ready(IpcResponse::err(
                    this.req_id.clone(),
                    -32000,
                    "Internal error",
                ))
            }
        }
    }
}

/// Runs a cooperative request while watching the socket.
///
/// The dispatch future is polled inline (never spawned), so aborting the connection task at
/// shutdown still drops it exactly as before. A disconnect cancels `cancel` and then keeps
/// awaiting the future to completion: if Phase C has already started it must finish (never a
/// torn write), and if it hasn't, the next pre-commit cancellation point ends it.
///
/// A disconnect is a socket read error, a failed or stalled progress write, or read EOF *with the
/// peer fully closed* (`peer_gone`). A client that only half-closes its write side after sending
/// its request (`socat`, `nc -N`, `shutdown(SHUT_WR)`) can still receive, so its request keeps
/// running and is answered; if that peer later closes fully, a periodic re-check cancels the
/// request then. An unreadable, non-UTF-8 pipelined line is not a disconnect either: the request
/// still completes.
#[allow(clippy::too_many_arguments)]
async fn serve_cooperative<Fut, R, W>(
    method: &str,
    fut: Fut,
    cancel: &CancellationToken,
    mut rx: Option<UnboundedReceiver<Value>>,
    lines: &mut BoundedLines<R>,
    pending: &mut VecDeque<Item>,
    writer: &mut W,
    heartbeat: std::time::Duration,
    write_timeout: std::time::Duration,
    peer_gone: &PeerGone,
    max_line_bytes: usize,
) -> Served
where
    Fut: Future<Output = IpcResponse>,
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    tokio::pin!(fut);
    let mut disconnected = false;
    let mut reader_done = false;
    let mut reader_failed = false;
    let mut half_closed = false;
    let mut recheck = tokio::time::interval(HALF_CLOSE_RECHECK);
    recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Keep-alive for streaming callers only (see `HEARTBEAT_INTERVAL`).
    let mut beat = tokio::time::interval_at(tokio::time::Instant::now() + heartbeat, heartbeat);
    beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let resp = loop {
        tokio::select! {
            resp = &mut fut => break Some(resp),
            frame = async {
                match rx.as_mut() {
                    Some(r) => r.recv().await,
                    None => std::future::pending().await,
                }
            } => match frame {
                Some(val) => {
                    let json = serde_json::to_string(&val).unwrap_or_default();
                    if !write_frame(writer, format!("{json}\n").as_bytes(), write_timeout).await {
                        disconnected = true;
                    }
                }
                // Every sender dropped: no more frames, the future is about to finish.
                None => rx = None,
            },
            _ = beat.tick(), if rx.is_some() => {
                let frame = "{\"type\":\"progress\",\"phase\":\"heartbeat\"}\n";
                if !write_frame(writer, frame.as_bytes(), write_timeout).await {
                    disconnected = true;
                }
            }
            // `next_item` is cancel-safe: a line that arrives while the request runs is a
            // pipelined request and is kept for the loop to serve afterwards. Read-ahead is
            // bounded in bytes as well as lines (#293), so a connection holds about twice the
            // line limit, not nine times. An oversized line is queued as a marker so its
            // refusal is written after the in-flight response, keeping responses in order.
            line = lines.next_item(), if !reader_done
                && pending.len() < MAX_PENDING_LINES
                && pending_bytes(pending) < max_line_bytes => {
                match line {
                    Ok(Some(Item::DiscardExhausted)) => {
                        reader_done = true;
                        reader_failed = true;
                    }
                    Ok(Some(item)) => pending.push_back(item),
                    // A socket error is a disconnect, and so is EOF once the peer has fully
                    // closed; EOF from a peer that merely half-closed is not (it is still
                    // waiting for the response). A non-UTF-8 pipelined line is a malformed
                    // *request*, not a hang-up: finish the in-flight request, answer it, then
                    // close (the pre-#861 behaviour for an unreadable line).
                    Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                        reader_done = true;
                        reader_failed = true;
                    }
                    Ok(None) => {
                        reader_done = true;
                        if peer_gone() {
                            disconnected = true;
                        } else {
                            half_closed = true;
                        }
                    }
                    Err(_) => {
                        reader_done = true;
                        disconnected = true;
                    }
                }
            }
            // The peer half-closed earlier; notice if it later closes fully.
            _ = recheck.tick(), if half_closed => {
                if peer_gone() {
                    disconnected = true;
                }
            }
        }
        if disconnected {
            break None;
        }
    };

    match resp {
        Some(resp) => {
            // Frames queued between the last poll and completion go out before the response.
            if let Some(r) = rx.as_mut() {
                while let Ok(val) = r.try_recv() {
                    let json = serde_json::to_string(&val).unwrap_or_default();
                    if !write_frame(writer, format!("{json}\n").as_bytes(), write_timeout).await {
                        // The client stopped reading (or is gone). A timed-out write may have
                        // left half a line on the socket, so nothing more may be written to it:
                        // the request already ran to completion, so just end the connection.
                        eprintln!(
                            "liminis-context-graph: frame write failed after {method} finished; \
                             closing connection without a response"
                        );
                        return Served::Disconnected;
                    }
                }
            }
            Served::Done {
                resp,
                reader_failed,
            }
        }
        None => {
            eprintln!(
                "liminis-context-graph: client disconnected; cancelling in-flight {method} \
                 (cause=client_disconnect)"
            );
            cancel.cancel();
            drop(rx);
            // Finish whatever has already started (an in-progress commit completes); the
            // response is discarded and nothing is written to the dead socket.
            let _ = fut.await;
            Served::Disconnected
        }
    }
}

async fn write_parse_error<W: AsyncWrite + Unpin>(writer: &mut W, e: serde_json::Error) {
    let response = serde_json::json!({
        "jsonrpc": "2.0",
        "id": null,
        "error": {"code": -32700, "message": format!("Parse error: {e}")}
    });
    let json = serde_json::to_string(&response).unwrap_or_default();
    let _ = writer.write_all(format!("{json}\n").as_bytes()).await;
}

/// JSON-RPC error code for a request line over the limit (distinct from `-32700`).
pub const REQUEST_TOO_LARGE_CODE: i64 = -32005;

/// Refusal for an oversized request line. The line was never parsed, so the id is null, as for a
/// parse error; clients match it by `error.code` / `error.data.reason`.
async fn write_size_error<W: AsyncWrite + Unpin>(writer: &mut W, limit: usize) {
    let response = serde_json::json!({
        "jsonrpc": "2.0",
        "id": null,
        "error": {
            "code": REQUEST_TOO_LARGE_CODE,
            "message": format!(
                "request line is more than {limit} bytes (limit set by LCG_REQUEST_MAX_BYTES); \
                 send smaller requests, or raise LCG_REQUEST_MAX_BYTES (and keep it at least \
                 6 x LCG_DOCUMENT_MAX_BYTES + 64 KiB if you handle large documents)"
            ),
            "data": {
                "reason": "request_too_large",
                "limit_bytes": limit,
                "setting": "LCG_REQUEST_MAX_BYTES",
            }
        }
    });
    let json = serde_json::to_string(&response).unwrap_or_default();
    let _ = writer.write_all(format!("{json}\n").as_bytes()).await;
}

/// Streaming dispatch for the non-cooperative methods (rebuild, reprocess, ...): returns
/// `Some(response)` if the dispatch produced a final response, or `None` if the client
/// disconnected and the dispatch task was aborted. Unchanged from before #861.
async fn handle_streaming_request<W, F, Fut>(
    req: IpcRequest,
    parent: &CancellationToken,
    dispatch: &F,
    writer: &mut W,
) -> Option<IpcResponse>
where
    W: AsyncWrite + Unpin,
    F: Fn(IpcRequest, CancellationToken, Option<UnboundedSender<Value>>) -> Fut,
    Fut: Future<Output = IpcResponse> + Send + 'static,
{
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let req_id = req.id.clone();
    let dispatch_handle = tokio::spawn(dispatch(req, parent.clone(), Some(tx)));

    let mut client_ok = true;
    while let Some(val) = rx.recv().await {
        let json = serde_json::to_string(&val).unwrap_or_default();
        if writer
            .write_all(format!("{json}\n").as_bytes())
            .await
            .is_err()
        {
            client_ok = false;
            break;
        }
    }

    if client_ok {
        Some(
            dispatch_handle
                .await
                .unwrap_or_else(|_| IpcResponse::err(req_id, -32000, "Internal error")),
        )
    } else {
        drop(rx);
        dispatch_handle.abort();
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, DuplexStream};

    /// A refusal flood logs at most `REFUSAL_LOG_BURST` lines per window; the rest are counted by
    /// reason and reported once, at the first refusal of a later window.
    #[test]
    fn refusal_log_is_rate_limited_and_counts_what_it_suppresses() {
        let log = RefusalLog::new();
        let t0 = std::time::Instant::now();
        let burst = REFUSAL_LOG_BURST as usize;
        let logged = (0..burst + 25)
            .map(|i| {
                let reason = if i % 2 == 0 {
                    "auth_backlog"
                } else {
                    "closed_before_auth"
                };
                let d = log.admit(t0 + Duration::from_millis(i as u64), reason);
                assert!(d.report_suppressed.is_empty(), "no summary mid-window");
                d.log_this
            })
            .filter(|&l| l)
            .count();
        assert_eq!(logged, burst, "only the burst is logged individually");

        // Still inside the window: suppressed, no summary yet.
        let d = log.admit(t0 + REFUSAL_LOG_WINDOW / 2, "auth_failed");
        assert!(!d.log_this && d.report_suppressed.is_empty(), "{d:?}");

        // Next window: the summary carries every suppressed refusal, by reason, and the new
        // window logs again.
        let d = log.admit(t0 + REFUSAL_LOG_WINDOW, "auth_required");
        assert!(d.log_this, "{d:?}");
        let total: u64 = d.report_suppressed.values().sum();
        assert_eq!(total, 26, "{d:?}");
        assert_eq!(d.report_suppressed.get("auth_failed"), Some(&1), "{d:?}");
        assert!(d.report_suppressed.contains_key("auth_backlog"), "{d:?}");
        assert!(
            d.report_suppressed.contains_key("closed_before_auth"),
            "{d:?}"
        );

        // Reported once only.
        let d = log.admit(t0 + REFUSAL_LOG_WINDOW * 2, "auth_required");
        assert!(d.log_this && d.report_suppressed.is_empty(), "{d:?}");
    }

    /// Generous default so the pre-#293 tests are unaffected by the limit.
    const TEST_LIMIT: usize = 1024 * 1024;

    /// Duplex streams cannot tell a half-close from a full close, so over them read EOF always
    /// means gone (the pre-half-close behaviour). Real-socket tests below use the real probe.
    fn always_gone() -> PeerGone {
        Arc::new(|| true)
    }

    impl PeerProbe for DuplexStream {
        fn peer_gone_probe(&self) -> PeerGone {
            always_gone()
        }
    }

    /// What the fake dispatcher observed for one request.
    #[derive(Default)]
    struct Probe {
        started: AtomicUsize,
        finished: AtomicUsize,
        saw_cancel: AtomicUsize,
    }

    /// Fake dispatcher: `work_ms` of "extraction" that a cancel cuts short, then a `commit`
    /// stage of `commit_ms` that ignores cancellation (as Phase C does). Echoes the method.
    type BoxedFut = std::pin::Pin<Box<dyn Future<Output = IpcResponse> + Send>>;

    fn fake(
        probe: Arc<Probe>,
        work_ms: u64,
        commit_ms: u64,
    ) -> impl Fn(IpcRequest, CancellationToken, Option<UnboundedSender<Value>>) -> BoxedFut {
        move |req, cancel, tx| {
            let probe = Arc::clone(&probe);
            Box::pin(async move {
                probe.started.fetch_add(1, Ordering::SeqCst);
                if let Some(tx) = &tx {
                    let _ = tx.send(serde_json::json!({"type":"progress","phase":"extract"}));
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(work_ms)) => {}
                    _ = cancel.cancelled() => {
                        probe.saw_cancel.fetch_add(1, Ordering::SeqCst);
                        return IpcResponse::err(req.id, -32000, "cancelled");
                    }
                }
                if let Some(tx) = &tx {
                    let _ = tx.send(serde_json::json!({"type":"progress","phase":"commit"}));
                }
                tokio::time::sleep(Duration::from_millis(commit_ms)).await;
                probe.finished.fetch_add(1, Ordering::SeqCst);
                IpcResponse::ok(req.id, serde_json::json!({"method": req.method}))
            })
        }
    }

    fn spawn_conn(
        server: DuplexStream,
        parent: CancellationToken,
        probe: Arc<Probe>,
        work_ms: u64,
        commit_ms: u64,
    ) -> (tokio::task::JoinHandle<()>, Arc<Notify>) {
        let notify = Arc::new(Notify::new());
        let n = Arc::clone(&notify);
        let h = tokio::spawn(async move {
            handle_connection_with(
                server,
                parent,
                fake(probe, work_ms, commit_ms),
                n,
                TEST_LIMIT,
                None,
            )
            .await;
        });
        (h, notify)
    }

    fn line(id: u64, method: &str, token: bool) -> String {
        let params = if token {
            serde_json::json!({"_progress_token": "t"})
        } else {
            serde_json::json!({})
        };
        format!(
            "{}\n",
            serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        )
    }

    async fn read_lines(client: &mut DuplexStream, n: usize) -> Vec<Value> {
        let mut out = Vec::new();
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        while out.len() < n {
            let got = tokio::time::timeout(Duration::from_secs(5), client.read(&mut byte))
                .await
                .expect("timed out waiting for server output")
                .unwrap();
            if got == 0 {
                break;
            }
            if byte[0] == b'\n' {
                out.push(serde_json::from_slice(&buf).unwrap());
                buf.clear();
            } else {
                buf.push(byte[0]);
            }
        }
        out
    }

    async fn settle() {
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    #[tokio::test]
    async fn streaming_cooperative_request_sends_heartbeats_while_silent() {
        let (mut client, server) = tokio::io::duplex(4096);
        let probe = Arc::new(Probe::default());
        let notify = Arc::new(Notify::new());
        let h = tokio::spawn(serve_connection(
            server,
            CancellationToken::new(),
            // 600 ms of silent work, no commit stage.
            fake(Arc::clone(&probe), 600, 0),
            notify,
            Duration::from_millis(100),
            FRAME_WRITE_TIMEOUT,
            always_gone(),
            TEST_LIMIT,
            None,
        ));
        client
            .write_all(line(1, "knowledge_process_chunk", true).as_bytes())
            .await
            .unwrap();
        let out = read_lines(&mut client, 5).await;
        let phases: Vec<&str> = out.iter().filter_map(|v| v["phase"].as_str()).collect();
        assert_eq!(phases[0], "extract");
        assert!(
            phases.iter().filter(|p| **p == "heartbeat").count() >= 3,
            "silence must be broken by heartbeats: {phases:?}"
        );
        drop(client);
        let _ = tokio::time::timeout(Duration::from_secs(5), h).await;
    }

    // ---- Half-close vs full close over a real socket (the real `PeerProbe`). These run on
    // macOS and Linux CI alike: hang-up reporting is platform-specific, so they pin it.

    #[cfg(unix)]
    async fn real_conn(
        probe: Arc<Probe>,
        work_ms: u64,
        commit_ms: u64,
    ) -> (tokio::net::UnixStream, tokio::task::JoinHandle<()>) {
        let (client, server) = tokio::net::UnixStream::pair().unwrap();
        let notify = Arc::new(Notify::new());
        let h = tokio::spawn(async move {
            handle_connection_with(
                server,
                CancellationToken::new(),
                fake(probe, work_ms, commit_ms),
                notify,
                TEST_LIMIT,
                None,
            )
            .await;
        });
        (client, h)
    }

    #[cfg(unix)]
    async fn read_json_lines(client: &mut tokio::net::UnixStream, n: usize) -> Vec<Value> {
        let mut out = Vec::new();
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        while out.len() < n {
            let got = tokio::time::timeout(Duration::from_secs(5), client.read(&mut byte))
                .await
                .expect("timed out waiting for server output")
                .unwrap();
            if got == 0 {
                break;
            }
            if byte[0] == b'\n' {
                out.push(serde_json::from_slice(&buf).unwrap());
                buf.clear();
            } else {
                buf.push(byte[0]);
            }
        }
        out
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn half_closed_client_still_gets_the_full_response() {
        for token in [false, true] {
            let probe = Arc::new(Probe::default());
            let (mut client, h) = real_conn(Arc::clone(&probe), 300, 100).await;
            client
                .write_all(line(1, "knowledge_process_chunk", token).as_bytes())
                .await
                .unwrap();
            // `socat` / `nc -N` / `shutdown(SHUT_WR)`: done writing, still reading.
            client.shutdown().await.unwrap();
            let out = read_json_lines(&mut client, if token { 3 } else { 1 }).await;
            let last = out.last().expect("a response");
            assert_eq!(last["result"]["method"], "knowledge_process_chunk");
            assert_eq!(probe.saw_cancel.load(Ordering::SeqCst), 0, "token={token}");
            assert_eq!(probe.finished.load(Ordering::SeqCst), 1, "token={token}");
            tokio::time::timeout(Duration::from_secs(5), h)
                .await
                .expect("connection closes after answering")
                .unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn half_closed_client_that_then_drops_cancels_the_request() {
        let probe = Arc::new(Probe::default());
        let (mut client, h) = real_conn(Arc::clone(&probe), 10_000, 0).await;
        client
            .write_all(line(1, "knowledge_process_chunk", false).as_bytes())
            .await
            .unwrap();
        client.shutdown().await.unwrap();
        while probe.started.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // The half-close alone must not cancel anything.
        settle().await;
        assert_eq!(probe.saw_cancel.load(Ordering::SeqCst), 0);
        drop(client);
        tokio::time::timeout(Duration::from_secs(5), h)
            .await
            .expect("a full close after the half-close cancels the request")
            .unwrap();
        assert_eq!(probe.saw_cancel.load(Ordering::SeqCst), 1);
        assert_eq!(probe.finished.load(Ordering::SeqCst), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fully_closed_client_cancels_over_a_real_socket() {
        let probe = Arc::new(Probe::default());
        let (mut client, h) = real_conn(Arc::clone(&probe), 10_000, 0).await;
        client
            .write_all(line(1, "knowledge_process_chunk", false).as_bytes())
            .await
            .unwrap();
        while probe.started.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(client);
        tokio::time::timeout(Duration::from_secs(5), h)
            .await
            .expect("a full close cancels the request")
            .unwrap();
        assert_eq!(probe.saw_cancel.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn client_that_stops_reading_is_treated_as_disconnected() {
        // A 16-byte socket buffer fills on the first progress frame and the client never reads.
        let (mut client, server) = tokio::io::duplex(16);
        let probe = Arc::new(Probe::default());
        let notify = Arc::new(Notify::new());
        let h = tokio::spawn(serve_connection(
            server,
            CancellationToken::new(),
            fake(Arc::clone(&probe), 10_000, 0),
            notify,
            Duration::from_secs(60),
            Duration::from_millis(100),
            always_gone(),
            TEST_LIMIT,
            None,
        ));
        client
            .write_all(line(1, "knowledge_process_chunk", true).as_bytes())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), h)
            .await
            .expect("a stalled frame write must not hang the connection")
            .unwrap();
        assert_eq!(probe.saw_cancel.load(Ordering::SeqCst), 1);
        assert_eq!(probe.finished.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn failed_drain_write_closes_without_appending_response_to_partial_line() {
        // The request finishes instantly with several frames queued; a 16-byte buffer and a
        // client that never reads make a frame write stall. The connection must end instead of
        // blocking on the response write or gluing the response onto a partial frame line.
        let (mut client, server) = tokio::io::duplex(16);
        let notify = Arc::new(Notify::new());
        let h = tokio::spawn(serve_connection(
            server,
            CancellationToken::new(),
            |req: IpcRequest, _cancel: CancellationToken, tx: Option<UnboundedSender<Value>>| {
                Box::pin(async move {
                    if let Some(tx) = &tx {
                        for _ in 0..4 {
                            let _ = tx.send(
                                serde_json::json!({"type":"progress","phase":"extract","pad":"xxxxxxxxxxxxxxxx"}),
                            );
                        }
                    }
                    IpcResponse::ok(req.id, serde_json::json!({"done": true}))
                }) as BoxedFut
            },
            notify,
            Duration::from_secs(60),
            Duration::from_millis(100),
            always_gone(),
            TEST_LIMIT,
            None,
        ));
        client
            .write_all(line(1, "knowledge_process_chunk", true).as_bytes())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), h)
            .await
            .expect("a stalled drain write must not hang the connection")
            .unwrap();
        let mut rest = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(2), client.read_to_end(&mut rest)).await;
        assert!(
            !String::from_utf8_lossy(&rest).contains("\"result\""),
            "no response may follow a partial frame"
        );
    }

    #[tokio::test]
    async fn non_utf8_pipelined_line_does_not_cancel_the_inflight_request() {
        let (mut client, server) = tokio::io::duplex(4096);
        let probe = Arc::new(Probe::default());
        let (h, _n) = spawn_conn(server, CancellationToken::new(), Arc::clone(&probe), 200, 0);
        client
            .write_all(line(1, "knowledge_process_chunk", false).as_bytes())
            .await
            .unwrap();
        while probe.started.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Not valid UTF-8, while the client is still connected and waiting.
        client.write_all(&[0xff, 0xfe, b'\n']).await.unwrap();
        let out = read_lines(&mut client, 1).await;
        assert_eq!(out[0]["result"]["method"], "knowledge_process_chunk");
        assert_eq!(probe.saw_cancel.load(Ordering::SeqCst), 0, "not cancelled");
        assert_eq!(probe.finished.load(Ordering::SeqCst), 1);
        // Then the connection closes, as it did before #861.
        tokio::time::timeout(Duration::from_secs(5), h)
            .await
            .expect("connection closes after answering")
            .unwrap();
    }

    #[tokio::test]
    async fn token_less_cooperative_request_gets_no_heartbeats() {
        let (mut client, server) = tokio::io::duplex(4096);
        let probe = Arc::new(Probe::default());
        let notify = Arc::new(Notify::new());
        let h = tokio::spawn(serve_connection(
            server,
            CancellationToken::new(),
            fake(Arc::clone(&probe), 400, 0),
            notify,
            Duration::from_millis(50),
            FRAME_WRITE_TIMEOUT,
            always_gone(),
            TEST_LIMIT,
            None,
        ));
        client
            .write_all(line(1, "knowledge_process_chunk", false).as_bytes())
            .await
            .unwrap();
        // The first and only line is the terminal response.
        let out = read_lines(&mut client, 1).await;
        assert_eq!(out[0]["result"]["method"], "knowledge_process_chunk");
        drop(client);
        let _ = tokio::time::timeout(Duration::from_secs(5), h).await;
    }

    #[tokio::test]
    async fn panicking_cooperative_request_answers_internal_error() {
        let (mut client, server) = tokio::io::duplex(4096);
        let notify = Arc::new(Notify::new());
        let h = tokio::spawn(handle_connection_with(
            server,
            CancellationToken::new(),
            |_req, _cancel, _tx| async { panic!("boom") },
            notify,
            TEST_LIMIT,
            None,
        ));
        client
            .write_all(line(7, "knowledge_process_document", true).as_bytes())
            .await
            .unwrap();
        let out = read_lines(&mut client, 1).await;
        assert_eq!(out[0]["error"]["message"], "Internal error");
        assert_eq!(out[0]["id"], 7);
        // The connection survives and serves the next request.
        client
            .write_all(line(8, "knowledge_process_chunk", false).as_bytes())
            .await
            .unwrap();
        let out = read_lines(&mut client, 1).await;
        assert_eq!(out[0]["error"]["message"], "Internal error");
        assert_eq!(out[0]["id"], 8);
        drop(client);
        tokio::time::timeout(Duration::from_secs(5), h)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn disconnect_cancels_cooperative_request_and_writes_nothing() {
        let (mut client, server) = tokio::io::duplex(4096);
        let probe = Arc::new(Probe::default());
        let (h, _n) = spawn_conn(
            server,
            CancellationToken::new(),
            Arc::clone(&probe),
            60_000,
            0,
        );
        client
            .write_all(line(1, "knowledge_process_chunk", false).as_bytes())
            .await
            .unwrap();
        // Let the request start, then drop the client (EOF + closed pipe).
        while probe.started.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(client);
        tokio::time::timeout(Duration::from_secs(5), h)
            .await
            .expect("connection task must return after a disconnect")
            .unwrap();
        assert_eq!(probe.saw_cancel.load(Ordering::SeqCst), 1);
        assert_eq!(probe.finished.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn disconnect_during_commit_lets_dispatch_run_to_completion() {
        let (mut client, server) = tokio::io::duplex(4096);
        let probe = Arc::new(Probe::default());
        // No extraction time; a 300 ms commit stage that ignores cancellation.
        let (h, _n) = spawn_conn(server, CancellationToken::new(), Arc::clone(&probe), 0, 300);
        client
            .write_all(line(1, "knowledge_process_chunk", false).as_bytes())
            .await
            .unwrap();
        while probe.started.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(60)).await; // now inside the commit stage
        drop(client);
        tokio::time::timeout(Duration::from_secs(5), h)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            probe.finished.load(Ordering::SeqCst),
            1,
            "the dispatch future must be awaited to completion, not dropped"
        );
    }

    #[tokio::test]
    async fn queued_pipelined_requests_never_start_after_disconnect() {
        let (mut client, server) = tokio::io::duplex(4096);
        let probe = Arc::new(Probe::default());
        let (h, _n) = spawn_conn(
            server,
            CancellationToken::new(),
            Arc::clone(&probe),
            60_000,
            0,
        );
        let mut both = line(1, "knowledge_process_chunk", false);
        both.push_str(&line(2, "knowledge_process_chunk", false));
        client.write_all(both.as_bytes()).await.unwrap();
        while probe.started.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(client);
        tokio::time::timeout(Duration::from_secs(5), h)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            probe.started.load(Ordering::SeqCst),
            1,
            "request 2 never starts"
        );
    }

    #[tokio::test]
    async fn progress_frames_precede_the_result() {
        let (mut client, server) = tokio::io::duplex(4096);
        let probe = Arc::new(Probe::default());
        let (_h, _n) = spawn_conn(server, CancellationToken::new(), probe, 20, 20);
        client
            .write_all(line(7, "knowledge_process_chunk", true).as_bytes())
            .await
            .unwrap();
        let out = read_lines(&mut client, 3).await;
        assert_eq!(out[0]["phase"], "extract");
        assert_eq!(out[1]["phase"], "commit");
        assert_eq!(out[2]["id"], 7);
        assert_eq!(out[2]["result"]["method"], "knowledge_process_chunk");
    }

    #[tokio::test]
    async fn pipelined_request_on_open_connection_is_buffered_and_served() {
        let (mut client, server) = tokio::io::duplex(4096);
        let probe = Arc::new(Probe::default());
        let (_h, _n) = spawn_conn(server, CancellationToken::new(), probe, 100, 0);
        let mut both = line(1, "knowledge_process_chunk", false);
        both.push_str(&line(2, "health_check", false));
        client.write_all(both.as_bytes()).await.unwrap();
        let out = read_lines(&mut client, 2).await;
        assert_eq!(out[0]["id"], 1);
        assert_eq!(out[1]["id"], 2, "no pipelined bytes lost");
        assert_eq!(out[1]["result"]["method"], "health_check");
    }

    #[tokio::test]
    async fn disconnect_during_non_cooperative_method_does_not_cancel() {
        let (mut client, server) = tokio::io::duplex(4096);
        let probe = Arc::new(Probe::default());
        let (h, _n) = spawn_conn(server, CancellationToken::new(), Arc::clone(&probe), 200, 0);
        client
            .write_all(line(1, "knowledge_search", false).as_bytes())
            .await
            .unwrap();
        while probe.started.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(client);
        tokio::time::timeout(Duration::from_secs(5), h)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(probe.saw_cancel.load(Ordering::SeqCst), 0);
        assert_eq!(probe.finished.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn parent_shutdown_cancel_reaches_the_request_token() {
        let (mut client, server) = tokio::io::duplex(4096);
        let probe = Arc::new(Probe::default());
        let parent = CancellationToken::new();
        let (_h, _n) = spawn_conn(server, parent.clone(), Arc::clone(&probe), 60_000, 0);
        client
            .write_all(line(1, "knowledge_process_document", false).as_bytes())
            .await
            .unwrap();
        while probe.started.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        parent.cancel();
        let out = read_lines(&mut client, 1).await;
        assert_eq!(out[0]["error"]["message"], "cancelled");
        assert_eq!(probe.saw_cancel.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn knowledge_close_triggers_shutdown() {
        let (mut client, server) = tokio::io::duplex(4096);
        let probe = Arc::new(Probe::default());
        let (h, notify) = spawn_conn(server, CancellationToken::new(), probe, 0, 0);
        client
            .write_all(line(1, "knowledge_close", false).as_bytes())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), notify.notified())
            .await
            .expect("shutdown notified");
        tokio::time::timeout(Duration::from_secs(5), h)
            .await
            .unwrap()
            .unwrap();
        settle().await;
    }

    // ---- Request line limit (#293, ADR-0293).

    fn spawn_limited(
        server: DuplexStream,
        probe: Arc<Probe>,
        work_ms: u64,
        limit: usize,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(serve_connection(
            server,
            CancellationToken::new(),
            fake(probe, work_ms, 0),
            Arc::new(Notify::new()),
            HEARTBEAT_INTERVAL,
            FRAME_WRITE_TIMEOUT,
            always_gone(),
            limit,
            None,
        ))
    }

    async fn items_of(data: &[u8], limit: usize) -> Vec<Item> {
        let mut r = BoundedLines::new(data, limit);
        let mut out = Vec::new();
        while let Some(i) = r.next_item().await.unwrap() {
            out.push(i);
        }
        out
    }

    #[tokio::test]
    async fn line_at_the_limit_is_accepted_and_one_over_is_refused() {
        let at = "a".repeat(64);
        let over = "a".repeat(65);
        let data = format!("{at}\n{over}\n{at}\n");
        let items = items_of(data.as_bytes(), 64).await;
        assert_eq!(
            items,
            vec![Item::Line(at.clone()), Item::TooLarge, Item::Line(at)]
        );
    }

    #[tokio::test]
    async fn terminator_does_not_count_but_a_carriage_return_does() {
        let at = "a".repeat(63);
        // 63 bytes + "\r" is exactly 64 before the "\n": accepted, and the "\r" is stripped.
        let data = format!("{at}\r\n");
        assert_eq!(items_of(data.as_bytes(), 64).await, vec![Item::Line(at)]);
        let over = "a".repeat(64);
        let data = format!("{over}\r\n");
        assert_eq!(items_of(data.as_bytes(), 64).await, vec![Item::TooLarge]);
    }

    #[tokio::test]
    async fn oversized_line_is_not_buffered_and_reading_stops_near_the_limit() {
        let limit = 100;
        let total = 10 * 1024 * 1024;
        let data = vec![b'x'; total]; // never terminated
        let mut src: &[u8] = &data;
        let mut r = BoundedLines::new(&mut src, limit);
        assert_eq!(r.next_item().await.unwrap(), Some(Item::TooLarge));
        assert!(
            r.buf.is_empty() && r.buf.capacity() == 0,
            "nothing retained"
        );
        drop(r);
        let consumed = total - src.len();
        assert!(
            consumed <= limit + READ_BUF_BYTES,
            "the refusal needed {consumed} bytes of a {total}-byte stream"
        );
    }

    #[tokio::test]
    async fn accumulator_never_exceeds_the_limit() {
        // Feed a line byte-by-byte across many reads.
        let (mut client, server) = tokio::io::duplex(8);
        let mut r = BoundedLines::new(server, 32);
        let writer = tokio::spawn(async move {
            for _ in 0..20 {
                client.write_all(b"yyyyy").await.unwrap();
            }
            client.write_all(b"\nok\n").await.unwrap();
        });
        let mut items = Vec::new();
        while let Some(i) = r.next_item().await.unwrap() {
            assert!(r.buf.len() <= 32);
            items.push(i);
        }
        writer.await.unwrap();
        assert_eq!(items, vec![Item::TooLarge, Item::Line("ok".into())]);
    }

    #[tokio::test]
    async fn discard_budget_exhaustion_is_reported() {
        let data = vec![b'x'; 200_000]; // far past limit + 4 * limit, no newline
        let mut r = BoundedLines::new(&data[..], 100);
        assert_eq!(r.next_item().await.unwrap(), Some(Item::TooLarge));
        assert_eq!(r.next_item().await.unwrap(), Some(Item::DiscardExhausted));
    }

    #[tokio::test]
    async fn multibyte_char_split_at_the_cut_is_still_a_size_error() {
        // "é" is 2 bytes; with a limit of 11 the cut lands inside the 6th one.
        let data = format!("{}\nnext\n", "é".repeat(20));
        let items = items_of(data.as_bytes(), 11).await;
        assert_eq!(items, vec![Item::TooLarge, Item::Line("next".into())]);
    }

    #[tokio::test]
    async fn invalid_utf8_within_the_limit_is_still_invalid_data() {
        let mut r = BoundedLines::new(&b"\xff\xfe\n"[..], 64);
        let e = r.next_item().await.unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn final_unterminated_line_is_still_served() {
        assert_eq!(
            items_of(b"abc", 64).await,
            vec![Item::Line("abc".to_string())]
        );
    }

    #[tokio::test]
    async fn oversized_line_is_refused_early_then_the_connection_recovers() {
        let (mut client, server) = tokio::io::duplex(4096);
        let probe = Arc::new(Probe::default());
        let h = spawn_limited(server, Arc::clone(&probe), 0, 256);
        // No newline yet: the refusal must arrive while the client is still "sending".
        client.write_all(&[b'z'; 600]).await.unwrap();
        let out = read_lines(&mut client, 1).await;
        let err = &out[0]["error"];
        assert!(out[0]["id"].is_null());
        assert_eq!(err["code"], -32005);
        assert_eq!(err["data"]["reason"], "request_too_large");
        assert_eq!(err["data"]["limit_bytes"], 256);
        assert_eq!(err["data"]["setting"], "LCG_REQUEST_MAX_BYTES");
        let msg = err["message"].as_str().unwrap();
        assert!(msg.contains("more than 256 bytes"), "{msg}");
        assert!(msg.contains("LCG_REQUEST_MAX_BYTES"), "{msg}");
        // Finish the oversized line, then send a good one on the same connection.
        client.write_all(&[b'z'; 600]).await.unwrap();
        client.write_all(b"\n").await.unwrap();
        client
            .write_all(line(2, "knowledge_status", false).as_bytes())
            .await
            .unwrap();
        let out = read_lines(&mut client, 1).await;
        assert_eq!(out[0]["id"], 2);
        assert_eq!(out[0]["result"]["method"], "knowledge_status");
        // Only the good request ever reached dispatch.
        assert_eq!(probe.started.load(Ordering::SeqCst), 1);
        drop(client);
        let _ = tokio::time::timeout(Duration::from_secs(5), h).await;
    }

    #[tokio::test]
    async fn exhausting_the_discard_budget_closes_the_connection() {
        let (mut client, server) = tokio::io::duplex(4096);
        let h = spawn_limited(server, Arc::new(Probe::default()), 0, 64);
        let writer = tokio::spawn(async move {
            // Never sends a newline; stops once the server closes its end.
            while client.write_all(&[b'q'; 512]).await.is_ok() {}
            client
        });
        tokio::time::timeout(Duration::from_secs(5), h)
            .await
            .expect("connection closes once the discard budget is spent")
            .unwrap();
        drop(writer.await);
    }

    #[tokio::test]
    async fn oversized_line_read_ahead_is_refused_after_the_inflight_response() {
        let (mut client, server) = tokio::io::duplex(4096);
        let probe = Arc::new(Probe::default());
        let h = spawn_limited(server, Arc::clone(&probe), 300, 256);
        client
            .write_all(line(1, "knowledge_process_chunk", false).as_bytes())
            .await
            .unwrap();
        // Pipelined while request 1 runs: an oversized line, then a good one.
        client.write_all(&[b'w'; 1000]).await.unwrap();
        client.write_all(b"\n").await.unwrap();
        client
            .write_all(line(3, "knowledge_status", false).as_bytes())
            .await
            .unwrap();
        let out = read_lines(&mut client, 3).await;
        assert_eq!(out[0]["id"], 1, "in-flight response first: {out:?}");
        assert_eq!(out[1]["error"]["code"], -32005);
        assert_eq!(out[2]["id"], 3);
        assert_eq!(probe.started.load(Ordering::SeqCst), 2);
        drop(client);
        let _ = tokio::time::timeout(Duration::from_secs(5), h).await;
    }

    // ---- Loopback TCP authentication (#1042, ADR-1042).

    const TOKEN: &str = "0123456789abcdef0123456789abcdef-secret-token";
    const SERVER_NONCE: crate::tcp_auth::Nonce = [7; 32];
    const CLIENT_NONCE: crate::tcp_auth::Nonce = [9; 32];
    /// The listener's bound port in these tests; proofs are bound to it.
    const LOCAL_PORT: u16 = 44100;

    fn gated_with(timeout: Duration, server_nonce: crate::tcp_auth::Nonce) -> AuthGate {
        AuthGate {
            expected: Arc::new(ExpectedToken::from_token(TOKEN)),
            permit: None,
            peer: "127.0.0.1:5555".to_string(),
            server_nonce,
            local_port: LOCAL_PORT,
            timeout,
        }
    }

    fn gated(timeout: Duration) -> AuthGate {
        gated_with(timeout, SERVER_NONCE)
    }

    fn spawn_gate(server: DuplexStream, probe: Arc<Probe>, gate: AuthGate) -> JoinHandle {
        tokio::spawn(serve_connection(
            server,
            CancellationToken::new(),
            fake(probe, 0, 0),
            Arc::new(Notify::new()),
            HEARTBEAT_INTERVAL,
            FRAME_WRITE_TIMEOUT,
            always_gone(),
            TEST_LIMIT,
            Some(gate),
        ))
    }

    type JoinHandle = tokio::task::JoinHandle<()>;

    /// A gated connection over a duplex stream, greeting with [`SERVER_NONCE`].
    fn spawn_gated(server: DuplexStream, probe: Arc<Probe>, timeout: Duration) -> JoinHandle {
        spawn_gate(server, probe, gated(timeout))
    }

    /// An `auth` line answering a greeting that carried `server_nonce`, proved with `token`.
    fn auth_line_for(id: u64, token: &str, server_nonce: &crate::tcp_auth::Nonce) -> String {
        auth_line_for_port(id, token, LOCAL_PORT, server_nonce)
    }

    /// As [`auth_line_for`], but proved for `port`, as a client that dialled `port` would.
    fn auth_line_for_port(
        id: u64,
        token: &str,
        port: u16,
        server_nonce: &crate::tcp_auth::Nonce,
    ) -> String {
        let proof =
            crate::tcp_auth::client_proof(token.as_bytes(), port, server_nonce, &CLIENT_NONCE);
        format!(
            "{}\n",
            serde_json::json!({"jsonrpc":"2.0","id":id,"method":"auth","params":{
                "client_nonce": crate::tcp_auth::to_hex(&CLIENT_NONCE),
                "proof": crate::tcp_auth::to_hex(&proof),
            }})
        )
    }

    fn auth_line(id: u64, token: &str) -> String {
        auth_line_for(id, token, &SERVER_NONCE)
    }

    /// Reads the greeting and checks it carries `server_nonce`.
    async fn read_greeting(client: &mut DuplexStream, server_nonce: &crate::tcp_auth::Nonce) {
        let g = read_lines(client, 1).await;
        assert_eq!(g[0]["method"], crate::tcp_auth::CHALLENGE_METHOD, "{g:?}");
        assert!(
            g[0].get("id").is_none(),
            "the greeting is a notification: {g:?}"
        );
        assert_eq!(
            g[0]["params"]["server_nonce"],
            crate::tcp_auth::to_hex(server_nonce)
        );
    }

    /// Reads everything until the server closes, then parses each line, dropping the greeting.
    async fn read_until_closed(client: &mut DuplexStream) -> (Vec<Value>, String) {
        let mut raw = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut raw))
            .await
            .expect("server must close the connection")
            .unwrap();
        let text = String::from_utf8_lossy(&raw).to_string();
        let values = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|v| v["method"] != crate::tcp_auth::CHALLENGE_METHOD)
            .collect();
        (values, text)
    }

    #[tokio::test]
    async fn authenticated_connection_is_served_like_the_socket() {
        let (mut client, server) = tokio::io::duplex(4096);
        let probe = Arc::new(Probe::default());
        let h = spawn_gated(server, Arc::clone(&probe), PREAUTH_TIMEOUT);
        read_greeting(&mut client, &SERVER_NONCE).await;
        client
            .write_all(auth_line(1, TOKEN).as_bytes())
            .await
            .unwrap();
        let out = read_lines(&mut client, 1).await;
        assert_eq!(out[0]["id"], 1);
        assert_eq!(out[0]["result"]["authenticated"], true);
        // The server proves it holds the token too, bound to its own port and both nonces.
        let want = crate::tcp_auth::server_proof(
            TOKEN.as_bytes(),
            LOCAL_PORT,
            &CLIENT_NONCE,
            &SERVER_NONCE,
        );
        assert_eq!(
            out[0]["result"]["server_proof"],
            crate::tcp_auth::to_hex(&want)
        );
        client
            .write_all(line(2, "health_check", false).as_bytes())
            .await
            .unwrap();
        let out = read_lines(&mut client, 1).await;
        assert_eq!(out[0]["result"]["method"], "health_check");
        // After authentication the full request-line limit applies again, not the pre-auth one.
        let big = format!(
            "{}\n",
            serde_json::json!({"jsonrpc":"2.0","id":3,"method":"knowledge_status",
                               "params":{"pad":"x".repeat(PREAUTH_MAX_LINE_BYTES * 2)}})
        );
        client.write_all(big.as_bytes()).await.unwrap();
        let out = read_lines(&mut client, 1).await;
        assert_eq!(out[0]["id"], 3, "{out:?}");
        assert_eq!(probe.started.load(Ordering::SeqCst), 2);
        drop(client);
        let _ = tokio::time::timeout(Duration::from_secs(5), h).await;
    }

    #[tokio::test]
    async fn auth_and_a_request_in_one_write_are_both_answered_in_order() {
        let (mut client, server) = tokio::io::duplex(4096);
        let probe = Arc::new(Probe::default());
        let _h = spawn_gated(server, Arc::clone(&probe), PREAUTH_TIMEOUT);
        read_greeting(&mut client, &SERVER_NONCE).await;
        let mut both = auth_line(1, TOKEN);
        both.push_str(&line(2, "knowledge_status", false));
        client.write_all(both.as_bytes()).await.unwrap();
        let out = read_lines(&mut client, 2).await;
        assert_eq!(out[0]["result"]["authenticated"], true);
        assert_eq!(out[1]["id"], 2, "no pipelined bytes lost");
        assert_eq!(out[1]["result"]["method"], "knowledge_status");
    }

    #[tokio::test]
    async fn a_wrong_malformed_or_missing_proof_is_refused_and_closed() {
        let nonce = crate::tcp_auth::to_hex(&CLIENT_NONCE);
        let auth = |params: Value| {
            format!(
                "{}\n",
                serde_json::json!({"jsonrpc":"2.0","id":5,"method":"auth","params":params})
            )
        };
        for first in [
            auth_line(5, "ffffffffffffffffffffffffffffffff-wrong-token"),
            // The right token, but proved for another port: what a client that dialled a relay
            // on another port would send (#1042, ADR-1042).
            auth_line_for_port(5, TOKEN, LOCAL_PORT + 1, &SERVER_NONCE),
            auth(serde_json::json!({"client_nonce": nonce, "proof": "00".repeat(32)})),
            auth(serde_json::json!({"client_nonce": nonce, "proof": ""})),
            auth(serde_json::json!({"client_nonce": nonce, "proof": 7})),
            auth(serde_json::json!({"client_nonce": nonce, "proof": "zz".repeat(32)})),
            auth(serde_json::json!({"client_nonce": nonce})),
            auth(serde_json::json!({"proof": "00".repeat(32)})),
            // The old plain-token form is refused outright.
            auth(serde_json::json!({"token": TOKEN})),
            auth(serde_json::json!({})),
            format!(
                "{}\n",
                serde_json::json!({"jsonrpc":"2.0","id":5,"method":"auth"})
            ),
        ] {
            let (mut client, server) = tokio::io::duplex(4096);
            let probe = Arc::new(Probe::default());
            let h = spawn_gated(server, Arc::clone(&probe), PREAUTH_TIMEOUT);
            client.write_all(first.as_bytes()).await.unwrap();
            // A request pipelined behind a failed auth must never run.
            client
                .write_all(line(6, "health_check", false).as_bytes())
                .await
                .unwrap();
            let (out, raw) = read_until_closed(&mut client).await;
            assert_eq!(out.len(), 1, "{first}: {out:?}");
            assert_eq!(out[0]["id"], 5, "{first}");
            assert_eq!(out[0]["error"]["code"], AUTH_FAILED_CODE, "{first}");
            assert_eq!(out[0]["error"]["data"]["reason"], "auth_failed", "{first}");
            assert!(!raw.contains(TOKEN), "{raw}");
            assert!(
                !raw.contains("server_proof"),
                "no server proof on a refusal: {raw}"
            );
            assert_eq!(probe.started.load(Ordering::SeqCst), 0, "{first}");
            tokio::time::timeout(Duration::from_secs(5), h)
                .await
                .unwrap()
                .unwrap();
        }
    }

    #[tokio::test]
    async fn a_proof_replayed_from_an_earlier_connection_is_refused() {
        // A client proof valid for one connection's greeting...
        let first_nonce = [0x11; 32];
        let captured = auth_line_for(1, TOKEN, &first_nonce);
        let (mut client, server) = tokio::io::duplex(4096);
        let probe = Arc::new(Probe::default());
        let _h = spawn_gate(
            server,
            Arc::clone(&probe),
            gated_with(PREAUTH_TIMEOUT, first_nonce),
        );
        read_greeting(&mut client, &first_nonce).await;
        client.write_all(captured.as_bytes()).await.unwrap();
        let out = read_lines(&mut client, 1).await;
        assert_eq!(out[0]["result"]["authenticated"], true, "{out:?}");

        // ...is useless on the next, which greets with a fresh nonce.
        let (mut client, server) = tokio::io::duplex(4096);
        let h = spawn_gate(
            server,
            Arc::clone(&probe),
            gated_with(PREAUTH_TIMEOUT, [0x22; 32]),
        );
        client.write_all(captured.as_bytes()).await.unwrap();
        client
            .write_all(line(2, "health_check", false).as_bytes())
            .await
            .unwrap();
        let (out, _) = read_until_closed(&mut client).await;
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(out[0]["error"]["code"], AUTH_FAILED_CODE, "{out:?}");
        assert_eq!(probe.started.load(Ordering::SeqCst), 0, "nothing ran");
        tokio::time::timeout(Duration::from_secs(5), h)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn anything_but_auth_first_is_refused_as_auth_required() {
        for (first, want_id) in [
            (line(9, "health_check", false), serde_json::json!(9)),
            (
                "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".to_string(),
                Value::Null,
            ),
            ("[1,2,3]\n".to_string(), Value::Null),
            ("\n".to_string(), Value::Null),
            (
                format!(
                    "{}\n",
                    serde_json::json!({"jsonrpc":"2.0","id":{"x":1},"method":"knowledge_status"})
                ),
                Value::Null,
            ),
            (
                auth_line(3, TOKEN).replace("\"auth\"", "\"AUTH\""),
                serde_json::json!(3),
            ),
        ] {
            let (mut client, server) = tokio::io::duplex(4096);
            let probe = Arc::new(Probe::default());
            let h = spawn_gated(server, Arc::clone(&probe), PREAUTH_TIMEOUT);
            client.write_all(first.as_bytes()).await.unwrap();
            let (out, raw) = read_until_closed(&mut client).await;
            assert_eq!(out.len(), 1, "{first:?}: {out:?}");
            assert_eq!(out[0]["id"], want_id, "{first:?}");
            assert_eq!(out[0]["error"]["code"], AUTH_REQUIRED_CODE, "{first:?}");
            assert_eq!(out[0]["error"]["data"]["reason"], "auth_required");
            assert!(!raw.contains(TOKEN), "{raw}");
            assert_eq!(probe.started.load(Ordering::SeqCst), 0, "{first:?}");
            tokio::time::timeout(Duration::from_secs(5), h)
                .await
                .unwrap()
                .unwrap();
        }
    }

    #[tokio::test]
    async fn oversized_first_line_is_refused_without_waiting_for_its_end() {
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let probe = Arc::new(Probe::default());
        let h = spawn_gated(server, Arc::clone(&probe), PREAUTH_TIMEOUT);
        // 5000 bytes and no newline: the refusal must not wait for one.
        client.write_all(&[b'{'; 5000]).await.unwrap();
        let (out, _) = read_until_closed(&mut client).await;
        assert_eq!(out[0]["error"]["code"], AUTH_REQUIRED_CODE, "{out:?}");
        assert_eq!(probe.started.load(Ordering::SeqCst), 0);
        tokio::time::timeout(Duration::from_secs(5), h)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn silence_and_non_utf8_close_without_a_response() {
        // Silent past the (test) pre-auth timeout: only the greeting was written.
        let (mut client, server) = tokio::io::duplex(4096);
        let probe = Arc::new(Probe::default());
        let h = spawn_gated(server, Arc::clone(&probe), Duration::from_millis(50));
        let (out, raw) = read_until_closed(&mut client).await;
        assert!(out.is_empty(), "{out:?}");
        assert!(raw.contains(crate::tcp_auth::CHALLENGE_METHOD), "{raw}");
        tokio::time::timeout(Duration::from_secs(5), h)
            .await
            .unwrap()
            .unwrap();

        // A partial line that never completes also times out.
        let (mut client, server) = tokio::io::duplex(4096);
        let h = spawn_gated(server, Arc::clone(&probe), Duration::from_millis(50));
        client.write_all(b"{\"jsonrpc\":").await.unwrap();
        let (out, _) = read_until_closed(&mut client).await;
        assert!(out.is_empty(), "{out:?}");
        h.await.unwrap();

        let (mut client, server) = tokio::io::duplex(4096);
        let h = spawn_gated(server, Arc::clone(&probe), PREAUTH_TIMEOUT);
        client.write_all(&[0xff, 0xfe, b'\n']).await.unwrap();
        let (out, _) = read_until_closed(&mut client).await;
        assert!(out.is_empty(), "{out:?}");
        h.await.unwrap();
        assert_eq!(probe.started.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_peer_that_never_reads_cannot_stall_the_greeting_past_the_bound() {
        // A 1-byte pipe the client never reads: the greeting write blocks, and the pre-auth
        // time bound still closes the connection.
        let (_client, server) = tokio::io::duplex(1);
        let h = spawn_gated(
            server,
            Arc::new(Probe::default()),
            Duration::from_millis(50),
        );
        tokio::time::timeout(Duration::from_secs(5), h)
            .await
            .expect("bounded")
            .unwrap();
    }

    #[tokio::test]
    async fn a_second_auth_is_a_no_op_and_the_connection_keeps_serving() {
        let (mut client, server) = tokio::io::duplex(4096);
        let probe = Arc::new(Probe::default());
        let _h = spawn_gated(server, Arc::clone(&probe), PREAUTH_TIMEOUT);
        read_greeting(&mut client, &SERVER_NONCE).await;
        client
            .write_all(auth_line(1, TOKEN).as_bytes())
            .await
            .unwrap();
        // Even a wrong proof on a second auth is a no-op: it never de-authenticates.
        client
            .write_all(auth_line(2, "wrong-wrong-wrong-wrong-wrong-wrong-wrong").as_bytes())
            .await
            .unwrap();
        client
            .write_all(line(3, "knowledge_status", false).as_bytes())
            .await
            .unwrap();
        let out = read_lines(&mut client, 3).await;
        assert_eq!(out[1]["id"], 2);
        assert_eq!(out[1]["result"]["authenticated"], true);
        assert_eq!(out[2]["result"]["method"], "knowledge_status");
        assert_eq!(
            probe.started.load(Ordering::SeqCst),
            1,
            "auth is never dispatched"
        );
    }

    #[tokio::test]
    async fn auth_on_an_ungated_connection_is_a_no_op_success() {
        let (mut client, server) = tokio::io::duplex(4096);
        let probe = Arc::new(Probe::default());
        let (_h, _n) = spawn_conn(server, CancellationToken::new(), Arc::clone(&probe), 0, 0);
        client
            .write_all(auth_line(4, "anything").as_bytes())
            .await
            .unwrap();
        client
            .write_all(line(5, "health_check", false).as_bytes())
            .await
            .unwrap();
        let out = read_lines(&mut client, 2).await;
        assert_eq!(out[0]["id"], 4, "no greeting on the socket: {out:?}");
        assert_eq!(out[0]["result"]["authenticated"], true);
        assert_eq!(out[1]["result"]["method"], "health_check");
        assert_eq!(
            probe.started.load(Ordering::SeqCst),
            1,
            "auth is never dispatched"
        );
    }

    #[tokio::test]
    async fn the_pre_auth_permit_is_released_once_authenticated() {
        let sem = Arc::new(tokio::sync::Semaphore::new(1));
        let (mut client, server) = tokio::io::duplex(4096);
        let mut gate = gated(PREAUTH_TIMEOUT);
        gate.permit = Some(Arc::clone(&sem).try_acquire_owned().unwrap());
        let _h = spawn_gate(server, Arc::new(Probe::default()), gate);
        read_greeting(&mut client, &SERVER_NONCE).await;
        assert_eq!(sem.available_permits(), 0);
        client
            .write_all(auth_line(1, TOKEN).as_bytes())
            .await
            .unwrap();
        let _ = read_lines(&mut client, 1).await;
        assert_eq!(
            sem.available_permits(),
            1,
            "permit held only while unauthenticated"
        );
    }

    #[test]
    fn expected_token_verifies_only_the_right_proof_and_debug_is_redacted() {
        let t = ExpectedToken::from_token(TOKEN);
        let p = LOCAL_PORT;
        let good = crate::tcp_auth::client_proof(TOKEN.as_bytes(), p, &SERVER_NONCE, &CLIENT_NONCE);
        assert!(t.verify_client(p, &SERVER_NONCE, &CLIENT_NONCE, &good));
        assert!(!t.verify_client(p + 1, &SERVER_NONCE, &CLIENT_NONCE, &good));
        assert!(!t.verify_client(p, &[8; 32], &CLIENT_NONCE, &good));
        assert!(!t.verify_client(p, &SERVER_NONCE, &[8; 32], &good));
        let other = crate::tcp_auth::client_proof(b"other", p, &SERVER_NONCE, &CLIENT_NONCE);
        assert!(!t.verify_client(p, &SERVER_NONCE, &CLIENT_NONCE, &other));
        assert_ne!(
            t.server_proof(p, &CLIENT_NONCE, &SERVER_NONCE),
            t.server_proof(p + 1, &CLIENT_NONCE, &SERVER_NONCE)
        );
        assert_eq!(format!("{t:?}"), "ExpectedToken(..)");
    }

    #[tokio::test]
    async fn maximal_document_after_worst_case_escaping_fits_the_default_limit() {
        use lcg_core::request_limits::{request_line_max_bytes, DEFAULT_REQUEST_MAX_BYTES};
        // 2 MiB of control characters: every byte becomes the 6-byte escape `\u0001`.
        let doc_cap = lcg_core::document_config::DEFAULT_MAX_BYTES;
        let body = "\\u0001".repeat(doc_cap);
        let request = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"knowledge_process_document\",\
             \"params\":{{\"content\":\"{body}\"}}}}\n"
        );
        assert!(request.len() > 12 * 1024 * 1024);
        assert!(request.len() < DEFAULT_REQUEST_MAX_BYTES);
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let probe = Arc::new(Probe::default());
        let h = spawn_limited(server, Arc::clone(&probe), 0, request_line_max_bytes());
        client.write_all(request.as_bytes()).await.unwrap();
        let out = read_lines(&mut client, 1).await;
        assert_eq!(out[0]["result"]["method"], "knowledge_process_document");
        assert_eq!(probe.started.load(Ordering::SeqCst), 1);
        drop(client);
        let _ = tokio::time::timeout(Duration::from_secs(5), h).await;
    }
}
