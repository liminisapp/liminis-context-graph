//! Attached-mode `McpBackend` (FR-006): forwards each `tools/call` as JSON-RPC over a Unix
//! socket to an already-running `liminis-context-graph` service, so this process never opens
//! the `.lcg` database itself and cannot contend for lbug's single-writer lock (SC-002).
//!
//! No async Rust client for the socket wire protocol existed before this — this is new
//! protocol-client code, not a port of anything. Calls are serialized on one persistent
//! connection (`tokio::sync::Mutex`-guarded): the wire protocol has no request-ID demuxing
//! for interleaved progress/response lines (see `crates/service/src/main.rs`'s
//! `handle_connection`), so with only one call ever in flight on this connection, any
//! interleaved `{"type":"progress"}` line unambiguously belongs to the current call.
//!
//! ## Reconnect and retry (issue #213)
//!
//! The connection can go dead at any time (remote restart, crash, deploy). Reconnect logic
//! lives entirely inside the single held `Mutex` guard — it is never dropped and re-acquired
//! mid-reconnect — so the "one call in flight at a time" invariant above holds by construction
//! even across a redial (FR-012).
//!
//! The retry boundary is safety-driven (see ADR-0040): a failure while *writing* the request
//! (`write_all`/`flush`) is treated as safe to retry — it's the best signal this process has
//! that the request didn't reach the remote, even though `flush` failing after a successful
//! `write_all` can't strictly prove no bytes arrived — so it redials and retries that write
//! exactly once (FR-007/FR-008). A failure that surfaces only
//! *after* the request was fully written — while waiting for or reading the response — means
//! the remote's execution status is unknown, so that call is never retried; it fails with a
//! descriptive error and the connection is invalidated so the *next* call redials fresh rather
//! than reusing a stream in an unknown framing state (FR-010).

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use lcg_core::IpcResponse;
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::{mpsc::UnboundedSender, Mutex},
};

use crate::mcp::backend::McpBackend;
use crate::transport;

/// Where an attached backend forwards calls: the Unix socket / named pipe, or (issue #1042) the
/// daemon's loopback TCP listener, which needs the token file to authenticate every dial.
#[derive(Debug, Clone)]
pub enum AttachTarget {
    Local(String),
    #[cfg(unix)]
    Tcp {
        addr: std::net::SocketAddr,
        token_file: std::path::PathBuf,
    },
}

impl AttachTarget {
    /// How the target is named in errors and logs: the socket path, or `tcp://<addr>`.
    pub fn describe(&self) -> String {
        match self {
            AttachTarget::Local(path) => path.clone(),
            #[cfg(unix)]
            AttachTarget::Tcp { addr, .. } => format!("tcp://{addr}"),
        }
    }
}

impl From<&str> for AttachTarget {
    fn from(path: &str) -> Self {
        AttachTarget::Local(path.to_string())
    }
}

/// Either transport behind one stream type.
trait AttachStream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> AttachStream for T {}

type Conn = BufReader<Box<dyn AttachStream>>;

/// One line read during the TCP handshake, before the peer has proved it holds the token.
#[cfg(unix)]
enum HandshakeLine {
    Json(Value),
    /// EOF, or a transport error such as a reset.
    Closed,
    /// Not UTF-8, not JSON, or longer than the pre-auth line bound: the peer spoke, but not the
    /// lcg handshake.
    Invalid,
    TimedOut,
}

/// Default idle-read timeout for a single line off the attached socket (Copilot review finding
/// on PR #196): if the remote service hangs mid-call (e.g. crashes partway through a streaming
/// `knowledge_rebuild_from_wal`), the previous unbounded `read_line` loop would hold the
/// connection `Mutex` forever, permanently blocking every subsequent MCP call on this process.
/// Applied per-`read_line` (not to the call as a whole) so a legitimately long-running streaming
/// call that keeps emitting progress lines never trips it — only genuine silence does.
const DEFAULT_ATTACHED_CALL_TIMEOUT_MS: u64 = 30_000;

pub struct AttachedBackend {
    /// `None` means the connection is known-dead; the next call redials lazily before use.
    stream: Mutex<Option<Conn>>,
    target: AttachTarget,
    next_id: AtomicU64,
    call_timeout: Duration,
}

impl AttachedBackend {
    /// Connects once at startup. Fails fast (not hang) if the socket is missing or has no
    /// listener — `transport::connect` returns immediately in both cases (ENOENT/ECONNREFUSED on
    /// Unix; a missing named pipe on Windows).
    ///
    /// Used by `--connect-eager` (issue #575): today's original behavior, kept byte-for-byte
    /// unchanged so SC-004's parity guarantee holds. Prefer `new_lazy` for the default path.
    pub async fn connect(target: impl Into<AttachTarget>) -> Result<Self, String> {
        let target = target.into();
        let call_timeout = Self::read_call_timeout();
        let stream = Self::dial(&target, call_timeout).await?;
        Ok(Self {
            stream: Mutex::new(Some(stream)),
            target,
            next_id: AtomicU64::new(1),
            call_timeout,
        })
    }

    /// Constructs a backend without dialling (issue #575, FR-001–FR-003): `initialize` and
    /// `tools/list` can complete against an unreachable or not-yet-started daemon, since neither
    /// touches `self.stream`. The first `tools/call` triggers `call()`'s existing
    /// `guard.is_none()` lazy-redial branch (issue #213) — that branch already doesn't
    /// distinguish "never dialed" from "known-dead after a prior failure," so no changes to
    /// `call()` are needed to support this.
    pub fn new_lazy(target: impl Into<AttachTarget>) -> Self {
        Self {
            stream: Mutex::new(None),
            target: target.into(),
            next_id: AtomicU64::new(1),
            call_timeout: Self::read_call_timeout(),
        }
    }

    fn read_call_timeout() -> Duration {
        let call_timeout_ms: u64 = std::env::var("LCG_ATTACHED_CALL_TIMEOUT_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(DEFAULT_ATTACHED_CALL_TIMEOUT_MS);
        Duration::from_millis(call_timeout_ms)
    }

    /// Dials a fresh connection to the target. Used both by `connect()` (startup) and by
    /// `call()`'s reconnect paths (FR-008/FR-010), so a TCP target authenticates on every dial
    /// and redial (issue #1042, FR-020).
    #[cfg_attr(windows, allow(unused_variables))]
    async fn dial(target: &AttachTarget, call_timeout: Duration) -> Result<Conn, String> {
        match target {
            AttachTarget::Local(socket_path) => {
                let stream = transport::connect(socket_path).await.map_err(|e| {
                    format!(
                        "failed to connect to attached service at '{socket_path}': {e}. \
                         Ensure a liminis-context-graph socket service is running at this path."
                    )
                })?;
                Ok(BufReader::new(Box::new(stream)))
            }
            #[cfg(unix)]
            AttachTarget::Tcp { addr, token_file } => {
                Self::dial_tcp(*addr, token_file, call_timeout).await
            }
        }
    }

    /// Connects to the daemon's loopback TCP listener and authenticates. The token file is re-read
    /// on every dial, so a rotated token (plus a daemon restart) is picked up without restarting
    /// this helper. Errors name the address and the token file, never the token.
    #[cfg(unix)]
    async fn dial_tcp(
        addr: std::net::SocketAddr,
        token_file: &std::path::Path,
        call_timeout: Duration,
    ) -> Result<Conn, String> {
        let shown = token_file.display();
        let token = crate::tcp::read_token_for_client(token_file)
            .map_err(|e| format!("failed to connect to attached service at 'tcp://{addr}': {e}"))?;
        // Bounded like the auth reply below: a loopback connect normally completes or is refused
        // at once, but a full accept backlog drops SYNs and the kernel retries for over a minute,
        // which would hang the tool call (FR-020: fail, never hang).
        let stream =
            match tokio::time::timeout(call_timeout, tokio::net::TcpStream::connect(addr)).await {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    return Err(format!(
                        "failed to connect to attached service at 'tcp://{addr}': {e}. Ensure a \
                     liminis-context-graph daemon is running with --listen-tcp {addr}."
                    ))
                }
                Err(_) => {
                    return Err(format!(
                        "failed to connect to attached service at 'tcp://{addr}': timed out after \
                     {}ms. Ensure a liminis-context-graph daemon is running with --listen-tcp \
                     {addr}.",
                        call_timeout.as_millis()
                    ))
                }
            };
        let _ = stream.set_nodelay(true);
        let mut conn: Conn = BufReader::new(Box::new(stream));
        // Mutual challenge-response (ADR-1042): the token never crosses the connection, and no
        // request is forwarded until the peer has proved it holds the token too. A process that
        // squats the port while the daemon is down learns nothing about the token. Both proofs
        // are bound to the port dialled here, which the daemon checks against its own bound
        // port, so a squatter relaying to the daemon on another port fails the handshake too.
        let not_lcg = |why: &str| {
            format!(
                "endpoint tcp://{addr} is not the lcg service holding the token in {shown} \
                 ({why}); neither the token nor any request was sent to it. Check --connect, and that the daemon is running \
                 with --listen-tcp {addr} and this token file"
            )
        };
        let timed_out = |phase: &str| {
            format!(
                "authentication to attached service at 'tcp://{addr}' timed out after {}ms \
                 waiting for the {phase} (token file {shown})",
                call_timeout.as_millis()
            )
        };
        let greeting = match Self::read_line_within(&mut conn, call_timeout).await {
            HandshakeLine::TimedOut => return Err(timed_out("greeting")),
            HandshakeLine::Json(v) => Some(v),
            HandshakeLine::Invalid => None,
            // The daemon drops a connection at accept when all pre-auth slots are taken
            // (`auth_backlog`), and a restarting one may close before greeting. Neither means the
            // peer is not lcg, so this is not reported as such.
            HandshakeLine::Closed => {
                return Err(format!(
                    "attached service at 'tcp://{addr}' closed the connection before sending its \
                     auth_challenge greeting (token file {shown}); the listener may be at its \
                     pre-authentication limit (logged as auth_backlog) or restarting. Nothing was \
                     sent to it; retry shortly"
                ))
            }
        };
        let server_nonce = greeting
            .as_ref()
            .filter(|g| {
                g.get("method").and_then(Value::as_str) == Some(crate::tcp_auth::CHALLENGE_METHOD)
            })
            .and_then(|g| g.pointer("/params/server_nonce"))
            .and_then(Value::as_str)
            .and_then(crate::tcp_auth::from_hex_32)
            .ok_or_else(|| not_lcg("no valid auth_challenge greeting"))?;
        let client_nonce = crate::tcp::random_nonce()
            .map_err(|e| format!("failed to connect to attached service at 'tcp://{addr}': {e}"))?;
        // Bound to the port this client dialled (from --connect / the endpoint file).
        let port = addr.port();
        let proof =
            crate::tcp_auth::client_proof(token.as_bytes(), port, &server_nonce, &client_nonce);
        let want_server =
            crate::tcp_auth::server_proof(token.as_bytes(), port, &client_nonce, &server_nonce);
        drop(token);
        let auth = json!({
            "jsonrpc": "2.0", "id": 0, "method": crate::connection::AUTH_METHOD,
            "params": {
                "client_nonce": crate::tcp_auth::to_hex(&client_nonce),
                "proof": crate::tcp_auth::to_hex(&proof),
            },
        });
        Self::write_request(&mut conn, &auth.to_string())
            .await
            .map_err(|e| {
                format!("authentication to attached service at 'tcp://{addr}' failed: {e}")
            })?;
        let reply = match Self::read_line_within(&mut conn, call_timeout).await {
            HandshakeLine::Json(v) => v,
            HandshakeLine::TimedOut => return Err(timed_out("auth reply")),
            HandshakeLine::Invalid => return Err(not_lcg("its auth reply is not a JSON line")),
            HandshakeLine::Closed => {
                return Err(format!(
                    "attached service at 'tcp://{addr}' closed the connection during \
                     authentication (token file {shown})"
                ))
            }
        };
        if reply.pointer("/error/code").and_then(Value::as_i64)
            == Some(i64::from(crate::connection::AUTH_FAILED_CODE))
        {
            return Err(format!(
                "authentication to attached service at 'tcp://{addr}' failed (auth_failed): the \
                 daemon rejected the proof made with the token in {shown}. Point \
                 --tcp-token-file (or LCG_TCP_TOKEN_FILE) at the daemon's token file; after a \
                 rotation the daemon must be restarted"
            ));
        }
        let server_ok = reply.pointer("/result/authenticated") == Some(&Value::Bool(true))
            && reply
                .pointer("/result/server_proof")
                .and_then(Value::as_str)
                .and_then(crate::tcp_auth::from_hex_32)
                .is_some_and(|p| crate::tcp_auth::ct_eq(&p, &want_server));
        if server_ok {
            Ok(conn)
        } else {
            Err(not_lcg("its server proof is missing or wrong"))
        }
    }

    /// Reads one handshake JSON line within `call_timeout`.
    ///
    /// The peer is not yet authenticated (it may be a port squatter), so the read is capped at
    /// [`crate::connection::PREAUTH_MAX_LINE_BYTES`], the bound the daemon puts on the client's
    /// first line: an endless newline-free stream cannot grow this buffer.
    #[cfg(unix)]
    async fn read_line_within(conn: &mut Conn, call_timeout: Duration) -> HandshakeLine {
        let max = crate::connection::PREAUTH_MAX_LINE_BYTES;
        let mut line = String::new();
        // One byte over the cap, so a line of exactly `max` bytes plus its newline still fits.
        let mut capped = tokio::io::AsyncReadExt::take(&mut *conn, max as u64 + 1);
        match tokio::time::timeout(call_timeout, capped.read_line(&mut line)).await {
            Err(_) => HandshakeLine::TimedOut,
            // Bytes that are not UTF-8 mean the peer answered with something other than the lcg
            // protocol, not that a busy or restarting daemon closed the connection (Pruefer
            // review, PR #1049).
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::InvalidData => HandshakeLine::Invalid,
            Ok(Ok(0)) | Ok(Err(_)) => HandshakeLine::Closed,
            Ok(Ok(_)) if !line.ends_with('\n') => HandshakeLine::Invalid,
            Ok(Ok(_)) => serde_json::from_str::<Value>(line.trim())
                .map_or(HandshakeLine::Invalid, HandshakeLine::Json),
        }
    }

    /// Writes and flushes one request line. A failure here is treated as safe to retry
    /// (FR-007) — the flush-failure case is deliberately not distinguished from write_all
    /// failure, since a flush that fails after a successful write_all leaves genuine ambiguity
    /// about how many bytes reached the kernel, and both are treated as "safe to retry" per
    /// A1's conservative write-time boundary.
    async fn write_request(stream: &mut Conn, line: &str) -> Result<(), String> {
        stream
            .write_all(format!("{line}\n").as_bytes())
            .await
            .map_err(|e| format!("attached socket write failed: {e}"))?;
        stream
            .flush()
            .await
            .map_err(|e| format!("attached socket flush failed: {e}"))?;
        Ok(())
    }
}

/// Builds an `IpcResponse` from a raw JSON-RPC response `Value` read off the socket.
/// `IpcResponse` only derives `Serialize` (it's the socket server's *outgoing* type), so the
/// attached client's incoming responses are parsed into it manually here.
fn parse_ipc_response(value: &Value) -> IpcResponse {
    let id = value.get("id").cloned().unwrap_or(Value::Null);
    if let Some(err) = value.get("error") {
        let code = err.get("code").and_then(|c| c.as_i64()).unwrap_or(-32000) as i32;
        let message = err
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("unknown error from attached service")
            .to_string();
        match err.get("data").cloned() {
            Some(data) => IpcResponse::err_with_data(id, code, message, data),
            None => IpcResponse::err(id, code, message),
        }
    } else {
        let result = value.get("result").cloned().unwrap_or(Value::Null);
        IpcResponse::ok(id, result)
    }
}

impl McpBackend for AttachedBackend {
    async fn call(
        &self,
        method: &str,
        mut params: Value,
        progress: Option<UnboundedSender<Value>>,
    ) -> IpcResponse {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);

        // The remote cancels `process_chunk` / `process_document` when the connection drops
        // (issue #861), and this backend drops it after `call_timeout` of silence. Those two are
        // not MCP-streaming methods (`progress` is `None`), so ask the remote for progress frames
        // anyway: its phase and heartbeat frames reset the per-line idle timeout for as long as the
        // request is genuinely running, and are discarded below. Without them a slow ingest would
        // be cancelled at the timeout and could never commit.
        let wants_frames =
            progress.is_some() || crate::connection::COOPERATIVE_CANCEL_METHODS.contains(&method);
        if wants_frames {
            match params {
                Value::Object(ref mut map) => {
                    map.entry("_progress_token").or_insert(Value::Bool(true));
                }
                Value::Null => {
                    params = json!({"_progress_token": true});
                }
                _ => {}
            }
        }

        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let line = match serde_json::to_string(&request) {
            Ok(s) => s,
            Err(e) => {
                return IpcResponse::err(
                    Value::Null,
                    -32000,
                    format!("failed to serialize request for attached service: {e}"),
                );
            }
        };

        // Held for the entire call, including any reconnect — FR-012 forbids a race between a
        // reconnecting call and a subsequent call, and never dropping this guard mid-reconnect
        // satisfies that by construction.
        let mut guard = self.stream.lock().await;

        // Lazy redial: a prior call may have invalidated the connection (FR-010) or this is
        // the first use after a `None` left by a failed retry (FR-009).
        if guard.is_none() {
            match Self::dial(&self.target, self.call_timeout).await {
                Ok(stream) => *guard = Some(stream),
                Err(e) => return IpcResponse::err(Value::Null, -32000, e),
            }
        }

        // Write phase (FR-007): on failure, redial and retry the write exactly once (FR-008).
        if let Err(write_err) =
            Self::write_request(guard.as_mut().expect("just ensured Some"), &line).await
        {
            match Self::dial(&self.target, self.call_timeout).await {
                Ok(new_stream) => {
                    *guard = Some(new_stream);
                    if let Err(retry_err) =
                        Self::write_request(guard.as_mut().expect("just dialed"), &line).await
                    {
                        *guard = None;
                        return IpcResponse::err(
                            Value::Null,
                            -32000,
                            format!(
                                "attached socket write failed ({write_err}); reconnected but \
                                 retry write also failed ({retry_err})"
                            ),
                        );
                    }
                }
                Err(dial_err) => {
                    *guard = None;
                    return IpcResponse::err(
                        Value::Null,
                        -32000,
                        format!(
                            "attached socket write failed ({write_err}); reconnect attempt \
                             failed ({dial_err})"
                        ),
                    );
                }
            }
        }

        // Read phase: any failure from here on means the request may already have reached the
        // remote, so this call is never retried (FR-010) — but the connection is always
        // invalidated on failure so the *next* call redials fresh instead of reusing a stream
        // whose byte-framing is now suspect.
        loop {
            let mut buf = String::new();
            let read_result = match tokio::time::timeout(
                self.call_timeout,
                guard
                    .as_mut()
                    .expect("connection established above")
                    .read_line(&mut buf),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => {
                    *guard = None;
                    return IpcResponse::err(
                        Value::Null,
                        -32000,
                        format!(
                            "attached service call timed out after {}ms with no response \
                             (no data received — the remote service may have crashed or \
                             hung mid-call)",
                            self.call_timeout.as_millis()
                        ),
                    );
                }
            };
            match read_result {
                Ok(0) => {
                    *guard = None;
                    return IpcResponse::err(
                        Value::Null,
                        -32000,
                        "attached service closed the connection unexpectedly".to_string(),
                    );
                }
                Ok(_) => {
                    let trimmed = buf.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let value: Value = match serde_json::from_str(trimmed) {
                        Ok(v) => v,
                        Err(e) => {
                            *guard = None;
                            return IpcResponse::err(
                                Value::Null,
                                -32000,
                                format!("malformed response from attached service: {e}"),
                            );
                        }
                    };
                    if value.get("type").and_then(|t| t.as_str()) == Some("progress") {
                        if let Some(tx) = &progress {
                            let _ = tx.send(value);
                        }
                        continue;
                    }
                    // A terminal response whose id doesn't match this call's request id is a
                    // stale reply to an earlier (likely timed-out) call that only now made it
                    // off the wire — the timeout above already returned an error for that call
                    // and released the mutex, so this line must not be misdelivered as *this*
                    // call's result (Copilot review finding on PR #196). Discard and keep
                    // reading; the loop's per-read timeout re-arms each iteration, so a
                    // straggling stale reply doesn't erode this call's own timeout budget.
                    //
                    // Exception (#293): an oversized-request refusal (`-32005`) is written
                    // before the line is parsed, so it carries a null id. This client has only
                    // this one request in flight, so it is this call's answer; discarding it
                    // would turn an actionable error into a 30 s "timed out".
                    let request_too_large = value.get("id").is_none_or(Value::is_null)
                        && value.pointer("/error/code").and_then(Value::as_i64)
                            == Some(crate::connection::REQUEST_TOO_LARGE_CODE);
                    if !request_too_large && value.get("id").and_then(Value::as_u64) != Some(id) {
                        continue;
                    }
                    return parse_ipc_response(&value);
                }
                Err(e) => {
                    *guard = None;
                    return IpcResponse::err(
                        Value::Null,
                        -32000,
                        format!("attached socket read failed: {e}"),
                    );
                }
            }
        }
    }

    fn is_attached(&self) -> bool {
        true
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    /// A stub service that reads one request line and answers with `reply`.
    async fn stub(dir: &std::path::Path, reply: Value) -> String {
        let path = dir.join("s.sock").to_string_lossy().to_string();
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut r = BufReader::new(sock);
            let mut line = String::new();
            r.read_line(&mut line).await.unwrap();
            let mut out = serde_json::to_string(&reply).unwrap();
            out.push('\n');
            r.get_mut().write_all(out.as_bytes()).await.unwrap();
            // Keep the connection open: the refusal must not depend on a close.
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        path
    }

    #[tokio::test]
    async fn null_id_request_too_large_refusal_is_returned_not_timed_out() {
        let dir = tempfile::tempdir().unwrap();
        let reply = json!({
            "jsonrpc": "2.0", "id": null,
            "error": {"code": -32005, "message": "request line is more than 10 bytes",
                      "data": {"reason": "request_too_large"}}
        });
        let path = stub(dir.path(), reply).await;
        let mut backend = AttachedBackend::new_lazy(path.as_str());
        backend.call_timeout = Duration::from_secs(3);
        let started = std::time::Instant::now();
        let resp = backend.call("knowledge_status", json!({}), None).await;
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(v["error"]["code"], -32005, "{v}");
        assert_eq!(v["error"]["data"]["reason"], "request_too_large", "{v}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "must not time out"
        );
    }

    // ---- Loopback TCP form (#1042).

    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";

    /// A stub daemon on loopback TCP: checks the first line is `auth` with `TOKEN`, then answers
    /// one request. Records every line it received.
    async fn tcp_stub() -> (std::net::SocketAddr, tokio::task::JoinHandle<Vec<String>>) {
        tcp_stub_proving_for(None).await
    }

    /// As [`tcp_stub`], but its server proof is made for `prove_port` (its own bound port when
    /// `None`). It always checks the client's proof against its own bound port.
    async fn tcp_stub_proving_for(
        prove_port: Option<u16>,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let own_port = addr.port();
        let prove_port = prove_port.unwrap_or(own_port);
        let h = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut r = BufReader::new(sock);
            // The daemon's side of the handshake (ADR-1042), with a fixed server nonce.
            let server_nonce = [0x5a; 32];
            let greeting = crate::tcp_auth::challenge(&server_nonce);
            r.get_mut()
                .write_all(format!("{greeting}\n").as_bytes())
                .await
                .unwrap();
            let mut seen = Vec::new();
            let mut line = String::new();
            r.read_line(&mut line).await.unwrap();
            seen.push(line.clone());
            let v: Value = serde_json::from_str(line.trim()).unwrap();
            let hex = |k: &str| {
                v["params"][k]
                    .as_str()
                    .and_then(crate::tcp_auth::from_hex_32)
            };
            let client_nonce = hex("client_nonce");
            let ok = v["method"] == "auth"
                && client_nonce.zip(hex("proof")).is_some_and(|(n, p)| {
                    crate::tcp_auth::ct_eq(
                        &p,
                        &crate::tcp_auth::client_proof(
                            TOKEN.as_bytes(),
                            own_port,
                            &server_nonce,
                            &n,
                        ),
                    )
                });
            let reply = if ok {
                let proof = crate::tcp_auth::server_proof(
                    TOKEN.as_bytes(),
                    prove_port,
                    &client_nonce.unwrap(),
                    &server_nonce,
                );
                json!({"jsonrpc":"2.0","id":v["id"],"result":{"authenticated":true,
                       "server_proof": crate::tcp_auth::to_hex(&proof)}})
            } else {
                json!({"jsonrpc":"2.0","id":v["id"],"error":{"code":-32009,
                       "message":"authentication failed","data":{"reason":"auth_failed"}}})
            };
            r.get_mut()
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
            if !ok {
                return seen;
            }
            line.clear();
            // EOF: the client rejected the server proof and closed without a request.
            if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                return seen;
            }
            seen.push(line.clone());
            let v: Value = serde_json::from_str(line.trim()).unwrap();
            let reply = json!({"jsonrpc":"2.0","id":v["id"],"result":{"method":v["method"]}});
            r.get_mut()
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
            seen
        });
        (addr, h)
    }

    fn token_file(dir: &std::path::Path, token: &str) -> std::path::PathBuf {
        let p = dir.join("service.token");
        std::fs::write(&p, format!("{token}\n")).unwrap();
        p
    }

    #[tokio::test]
    async fn tcp_target_authenticates_then_forwards() {
        let dir = tempfile::tempdir().unwrap();
        let (addr, h) = tcp_stub().await;
        let token_file = token_file(dir.path(), TOKEN);
        let backend = AttachedBackend::new_lazy(AttachTarget::Tcp { addr, token_file });
        let resp = backend.call("knowledge_status", json!({}), None).await;
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(v["result"]["method"], "knowledge_status", "{v}");
        let seen = h.await.unwrap();
        assert!(seen[0].contains("\"auth\""), "{seen:?}");
        assert!(
            !seen[0].contains(TOKEN),
            "the token crossed the wire: {seen:?}"
        );
        assert!(seen[1].contains("knowledge_status"), "{seen:?}");
    }

    /// The client half of the port binding (ADR-1042): a peer that holds the token but proves
    /// for another port (as the daemon behind a relay would, for its own port) is not trusted,
    /// and no request is forwarded to it.
    #[tokio::test]
    async fn tcp_target_rejects_a_server_proof_made_for_another_port() {
        let dir = tempfile::tempdir().unwrap();
        let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other_port = other.local_addr().unwrap().port();
        let (addr, h) = tcp_stub_proving_for(Some(other_port)).await;
        assert_ne!(addr.port(), other_port);
        let token_file = token_file(dir.path(), TOKEN);
        let backend = AttachedBackend::new_lazy(AttachTarget::Tcp { addr, token_file });
        let resp = backend.call("knowledge_status", json!({}), None).await;
        let v = serde_json::to_value(&resp).unwrap();
        let msg = v["error"]["message"].as_str().unwrap();
        assert!(msg.contains("is not the lcg service"), "{msg}");
        assert!(msg.contains("server proof"), "{msg}");
        assert!(!msg.contains(TOKEN), "{msg}");
        let seen = h.await.unwrap();
        assert_eq!(seen.len(), 1, "only the auth line, no request: {seen:?}");
        assert!(!seen[0].contains(TOKEN), "{seen:?}");
    }

    #[tokio::test]
    async fn tcp_target_with_a_wrong_token_fails_naming_the_file_not_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let (addr, _h) = tcp_stub().await;
        let wrong = "ffffffffffffffffffffffffffffffffffffffffffff";
        let token_file = token_file(dir.path(), wrong);
        let mut backend = AttachedBackend::new_lazy(AttachTarget::Tcp {
            addr,
            token_file: token_file.clone(),
        });
        backend.call_timeout = Duration::from_secs(3);
        let started = std::time::Instant::now();
        let resp = backend.call("knowledge_status", json!({}), None).await;
        let v = serde_json::to_value(&resp).unwrap();
        let msg = v["error"]["message"].as_str().unwrap();
        assert!(msg.contains("auth_failed"), "{msg}");
        assert!(msg.contains(&token_file.display().to_string()), "{msg}");
        assert!(msg.contains(&format!("tcp://{addr}")), "{msg}");
        assert!(!msg.contains(wrong) && !msg.contains(TOKEN), "{msg}");
        assert!(started.elapsed() < Duration::from_secs(2), "must not hang");
    }

    /// A listener that accepts and closes at once, as the daemon does when its pre-auth slots are
    /// full (`auth_backlog`), is reported as a closed connection worth retrying, not as "not the
    /// lcg service".
    #[tokio::test]
    async fn tcp_close_before_the_greeting_is_not_reported_as_a_foreign_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            drop(s);
        });
        let token_file = token_file(dir.path(), TOKEN);
        let backend = AttachedBackend::new_lazy(AttachTarget::Tcp {
            addr,
            token_file: token_file.clone(),
        });
        let resp = backend.call("knowledge_status", json!({}), None).await;
        let v = serde_json::to_value(&resp).unwrap();
        let msg = v["error"]["message"].as_str().unwrap();
        assert!(msg.contains("before sending its auth_challenge"), "{msg}");
        assert!(msg.contains("auth_backlog"), "{msg}");
        assert!(!msg.contains("is not the lcg service"), "{msg}");
        assert!(msg.contains(&token_file.display().to_string()), "{msg}");
        assert!(!msg.contains(TOKEN), "{msg}");
    }

    /// A squatter that streams bytes with no newline, after an optional valid greeting, and holds
    /// the connection open. The helper's handshake reads are capped at the pre-auth line bound,
    /// so it gives up as soon as the cap is hit, not when `call_timeout` expires.
    #[tokio::test]
    async fn tcp_handshake_reads_are_capped_against_a_newline_free_flood() {
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().unwrap();
        for greet_first in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut s, _) = listener.accept().await.unwrap();
                if greet_first {
                    let g = crate::tcp_auth::challenge(&[7u8; 32]);
                    s.write_all(format!("{g}\n").as_bytes()).await.unwrap();
                }
                let flood = vec![b'x'; 4 * crate::connection::PREAUTH_MAX_LINE_BYTES];
                let _ = s.write_all(&flood).await;
                tokio::time::sleep(Duration::from_secs(30)).await;
            });
            let mut backend = AttachedBackend::new_lazy(AttachTarget::Tcp {
                addr,
                token_file: token_file(dir.path(), TOKEN),
            });
            backend.call_timeout = Duration::from_secs(5);
            let started = std::time::Instant::now();
            let resp = backend.call("knowledge_status", json!({}), None).await;
            let v = serde_json::to_value(&resp).unwrap();
            let msg = v["error"]["message"].as_str().unwrap();
            assert!(msg.contains("is not the lcg service"), "{msg}");
            assert!(!msg.contains(TOKEN), "{msg}");
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "greet_first={greet_first}: the read waited for the timeout instead of the cap"
            );
        }
    }

    /// A peer that answers with bytes that are not UTF-8, in place of the greeting or of the auth
    /// reply, is reported as not the lcg service, not as a busy daemon worth retrying.
    #[tokio::test]
    async fn tcp_non_utf8_handshake_bytes_are_reported_as_a_foreign_endpoint() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        for greet_first in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (s, _) = listener.accept().await.unwrap();
                let mut r = BufReader::new(s);
                if greet_first {
                    let g = crate::tcp_auth::challenge(&[7u8; 32]);
                    r.get_mut()
                        .write_all(format!("{g}\n").as_bytes())
                        .await
                        .unwrap();
                    let mut auth = String::new();
                    let _ = r.read_line(&mut auth).await;
                }
                let _ = r.get_mut().write_all(b"\xff\xfe\x00garbage\n").await;
                tokio::time::sleep(Duration::from_secs(30)).await;
            });
            let mut backend = AttachedBackend::new_lazy(AttachTarget::Tcp {
                addr,
                token_file: token_file(dir.path(), TOKEN),
            });
            backend.call_timeout = Duration::from_secs(5);
            let resp = backend.call("knowledge_status", json!({}), None).await;
            let v = serde_json::to_value(&resp).unwrap();
            let msg = v["error"]["message"].as_str().unwrap();
            assert!(
                msg.contains("is not the lcg service"),
                "greet_first={greet_first}: {msg}"
            );
            assert!(
                !msg.contains("auth_backlog"),
                "greet_first={greet_first}: {msg}"
            );
            assert!(!msg.contains(TOKEN), "{msg}");
        }
    }

    #[tokio::test]
    async fn tcp_target_with_an_unreadable_token_file_fails_without_dialling() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.token");
        // Nothing listens here; the token file is checked first.
        let addr: std::net::SocketAddr = "127.0.0.1:9".parse().unwrap();
        let backend = AttachedBackend::new_lazy(AttachTarget::Tcp {
            addr,
            token_file: missing.clone(),
        });
        let resp = backend.call("knowledge_status", json!({}), None).await;
        let v = serde_json::to_value(&resp).unwrap();
        let msg = v["error"]["message"].as_str().unwrap();
        assert!(msg.contains(&missing.display().to_string()), "{msg}");
        assert!(
            AttachedBackend::connect(AttachTarget::Tcp {
                addr,
                token_file: missing
            })
            .await
            .is_err(),
            "eager dial fails too"
        );
    }

    #[tokio::test]
    async fn other_null_id_responses_are_still_discarded_as_stale() {
        let dir = tempfile::tempdir().unwrap();
        let reply = json!({"jsonrpc": "2.0", "id": null, "result": {"stale": true}});
        let path = stub(dir.path(), reply).await;
        let mut backend = AttachedBackend::new_lazy(path.as_str());
        backend.call_timeout = Duration::from_millis(300);
        let resp = backend.call("knowledge_status", json!({}), None).await;
        let v = serde_json::to_value(&resp).unwrap();
        assert!(
            v["error"]["message"]
                .as_str()
                .unwrap()
                .contains("timed out"),
            "{v}"
        );
    }

    /// Issue #1039: `--connect` forwards `detach` to the daemon unchanged (the daemon owns the
    /// job); a stub that echoes the request's params shows it arrives.
    #[tokio::test]
    async fn detach_is_forwarded_to_the_daemon_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("echo.sock").to_string_lossy().to_string();
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut r = BufReader::new(sock);
            let mut line = String::new();
            r.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            let reply = json!({"jsonrpc": "2.0", "id": req["id"], "result": {
                "method": req["method"], "params": req["params"]}});
            let mut out = serde_json::to_string(&reply).unwrap();
            out.push('\n');
            r.get_mut().write_all(out.as_bytes()).await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let backend = AttachedBackend::new_lazy(path.as_str());
        let resp = backend
            .call(
                "knowledge_process_batch",
                json!({"detach": true, "items": [{"kind": "chunk", "params": {}}]}),
                None,
            )
            .await;
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(v["result"]["method"], "knowledge_process_batch", "{v}");
        assert_eq!(v["result"]["params"]["detach"], true, "{v}");
    }
}
