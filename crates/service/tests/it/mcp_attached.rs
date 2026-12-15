//! Integration tests for attached MCP-over-stdio mode (SC-002, SC-004): the MCP process
//! forwards calls over a Unix socket to an already-running service instead of opening the DB
//! itself, so it can coexist with another process (e.g. the Liminis app) without contending
//! for lbug's single-writer lock.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use tempfile::TempDir;

use crate::common;
use common::{binary_path, spawn_stub_embedder, ChildGuard, McpClient};

fn wait_for_socket(socket_path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if socket_path.exists() && UnixStream::connect(socket_path).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

fn wait_for_exit(child: &mut Child, timeout: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

/// Spawns the socket service (not MCP) — the "already-running app instance" this issue's
/// attached mode is designed to coexist with. Returned as a `ChildGuard` so a test panic
/// between spawn and its own explicit cleanup doesn't leak the process (#500).
fn spawn_socket_service(dir: &TempDir, embedder_url: &str) -> (ChildGuard, PathBuf) {
    let db_path = dir.path().join("test.db");
    let socket_path = dir.path().join("service.sock");

    let mut cmd = Command::new(binary_path());
    cmd.env("LCG_DB_PATH", db_path.to_str().unwrap())
        .env("LCG_SOCKET_PATH", socket_path.to_str().unwrap())
        .env("LCG_WAL_DIR", dir.path().join("wal").to_str().unwrap())
        .env("LCG_SHUTDOWN_TIMEOUT_MS", "2000")
        .args(["--embedder-http", embedder_url])
        // No ANTHROPIC_API_KEY/sidecar/LCG_EXTRACTION_URL in the CI test environment: an
        // explicit --extractor-http avoids the FR-011 fatal-startup error. Never dialed in
        // these tests (no extraction tool is called).
        .args(["--extractor-http", "http://127.0.0.1:1/v1/chat/completions"]);
    let child = ChildGuard::spawn(cmd);

    assert!(
        wait_for_socket(&socket_path, Duration::from_secs(15)),
        "socket service did not become ready"
    );
    (child, socket_path)
}

/// Like `spawn_socket_service`, but binds to a caller-chosen `socket_path` with its own
/// db/WAL directory — used to simulate a remote restart (kill the old instance, start a fresh
/// one bound to the *same* socket path from a separate, clean db directory) without reusing a
/// db directory that a just-killed process may have left in a transient state (#213 SC-003).
fn spawn_socket_service_at(socket_path: &Path, db_dir: &TempDir, embedder_url: &str) -> ChildGuard {
    let db_path = db_dir.path().join("test.db");
    let mut cmd = Command::new(binary_path());
    cmd.env("LCG_DB_PATH", db_path.to_str().unwrap())
        .env("LCG_SOCKET_PATH", socket_path.to_str().unwrap())
        .env("LCG_WAL_DIR", db_dir.path().join("wal").to_str().unwrap())
        .env("LCG_SHUTDOWN_TIMEOUT_MS", "2000")
        .args(["--embedder-http", embedder_url])
        // No ANTHROPIC_API_KEY/sidecar/LCG_EXTRACTION_URL in the CI test environment: an
        // explicit --extractor-http avoids the FR-011 fatal-startup error. Never dialed in
        // these tests (no extraction tool is called).
        .args(["--extractor-http", "http://127.0.0.1:1/v1/chat/completions"]);
    let child = ChildGuard::spawn(cmd);
    assert!(
        wait_for_socket(socket_path, Duration::from_secs(15)),
        "socket service did not become ready"
    );
    child
}

fn socket_request(
    socket_path: &Path,
    method: &str,
    params: serde_json::Value,
) -> serde_json::Value {
    let mut stream = UnixStream::connect(socket_path).expect("connect to socket service");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    writeln!(stream, "{req}").expect("write request");
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read response");
    serde_json::from_str(line.trim()).expect("parse response")
}

fn spawn_attached(socket_path: &Path, extra_args: &[&str]) -> McpClient {
    let mut cmd = Command::new(binary_path());
    cmd.args(["--mcp-stdio", "--connect", socket_path.to_str().unwrap()]);
    cmd.args(extra_args);
    McpClient::spawn(cmd)
}

/// Spawns a stub Unix socket "remote service" that accepts one connection, reads (and discards)
/// the request line, then hangs forever without responding — simulating a remote service that
/// crashed or hung mid-call, for the attached-mode read-timeout regression test.
fn spawn_hanging_remote(dir: &TempDir) -> PathBuf {
    let socket_path = dir.path().join("hanging.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind hanging-remote stub socket");
    std::thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            // Never respond — the client's read loop should time out rather than block forever.
            std::thread::park();
        }
    });
    socket_path
}

#[test]
fn attached_mode_matches_socket_result_with_no_lock_conflict() {
    let dir = TempDir::new().unwrap();
    let port = spawn_stub_embedder();
    let url = format!("http://127.0.0.1:{port}/v1/embeddings");

    let (_service, socket_path) = spawn_socket_service(&dir, &url);

    let mut mcp = spawn_attached(&socket_path, &[]);
    mcp.initialize();

    let mcp_resp = mcp.call_tool("knowledge_status", json!({}));
    assert!(
        mcp_resp["result"]["isError"].as_bool() != Some(true),
        "MCP call should not report a lock conflict: {mcp_resp:?}"
    );
    let mcp_structured = &mcp_resp["result"]["structuredContent"];

    let socket_resp = socket_request(&socket_path, "knowledge_status", json!({}));
    assert!(
        socket_resp.get("error").is_none(),
        "socket call should not error: {socket_resp:?}"
    );
    let socket_result = &socket_resp["result"];

    assert_eq!(
        mcp_structured["entity_count"], socket_result["entity_count"],
        "MCP and direct-socket results should be equivalent"
    );
    assert_eq!(mcp_structured["connected"], json!(true));
    assert_eq!(socket_result["connected"], json!(true));

    mcp.shutdown();
}

#[test]
fn attached_mode_omits_close_without_allow_remote_close() {
    let dir = TempDir::new().unwrap();
    let port = spawn_stub_embedder();
    let url = format!("http://127.0.0.1:{port}/v1/embeddings");

    let (_service, socket_path) = spawn_socket_service(&dir, &url);

    let mut mcp = spawn_attached(&socket_path, &["--scope=admin"]);
    mcp.initialize();
    let tools = mcp.list_tools();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(
        !names.contains(&"knowledge_close"),
        "knowledge_close must be entirely absent from tools/list in attached mode without --allow-remote-close, got {names:?}"
    );

    // Calling it anyway must still be rejected cleanly (unknown tool), not silently ignored.
    let resp = mcp.call_tool("knowledge_close", json!({}));
    assert!(
        resp.get("error").is_some(),
        "expected a protocol error for a hidden tool: {resp:?}"
    );

    mcp.shutdown();
}

#[test]
fn attached_mode_with_allow_remote_close_forwards_shutdown() {
    let dir = TempDir::new().unwrap();
    let port = spawn_stub_embedder();
    let url = format!("http://127.0.0.1:{port}/v1/embeddings");

    let (mut service, socket_path) = spawn_socket_service(&dir, &url);

    let mut mcp = spawn_attached(&socket_path, &["--scope=admin", "--allow-remote-close"]);
    mcp.initialize();
    let tools = mcp.list_tools();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(
        names.contains(&"knowledge_close"),
        "expected knowledge_close with --allow-remote-close"
    );

    let resp = mcp.call_tool("knowledge_close", json!({}));
    assert!(
        resp["result"]["isError"].as_bool() != Some(true),
        "forwarded close should succeed: {resp:?}"
    );

    // The forwarded close shuts down the *remote* socket service, not this MCP process.
    let status = wait_for_exit(&mut service, Duration::from_secs(10));
    assert!(
        status.is_some(),
        "remote socket service did not exit after forwarded knowledge_close"
    );
    assert_eq!(status.unwrap().code(), Some(0));

    // The MCP process itself is unaffected — per the issue's Assumptions, a further call
    // simply surfaces a normal connection-failure tool error, not a crash.
    mcp.shutdown();
}

/// Spawns a stub Unix socket "remote service" that accepts a first connection, reads its
/// request, waits past the client's call timeout before replying to it (a stale reply for an
/// already-abandoned call — the write may itself fail with a broken pipe, since FR-010 has the
/// client invalidate and close that connection on timeout; the stub ignores that write error),
/// then accepts a *second* connection (the client's FR-010 lazy reconnect) and replies to it
/// correctly and promptly.
fn spawn_stale_response_remote(dir: &TempDir, reply_delay: Duration) -> PathBuf {
    let socket_path = dir.path().join("stale.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind stale-response stub socket");
    std::thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().expect("clone stub stream"));
                let mut writer = stream;
                let mut line1 = String::new();
                if reader.read_line(&mut line1).is_err() {
                    return;
                }
                let Ok(req1) = serde_json::from_str::<serde_json::Value>(line1.trim()) else {
                    return;
                };
                let id1 = req1["id"].clone();
                std::thread::sleep(reply_delay);
                let stale = json!({"jsonrpc": "2.0", "id": id1, "result": {"marker": "STALE-SHOULD-NOT-BE-SEEN"}});
                // The client will have already closed this connection on timeout (FR-010), so
                // this write commonly fails with a broken pipe — that's expected, not an error.
                let _ = writeln!(writer, "{stale}");
            });
        }

        if let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().expect("clone stub stream"));
            let mut writer = stream;
            let mut line2 = String::new();
            reader.read_line(&mut line2).expect("read second request");
            let req2: serde_json::Value = serde_json::from_str(line2.trim()).unwrap();
            let id2 = req2["id"].clone();
            let correct =
                json!({"jsonrpc": "2.0", "id": id2, "result": {"marker": "CALL-2-CORRECT"}});
            writeln!(writer, "{correct}").expect("write correct response");
        }
    });
    socket_path
}

/// #213 FR-010: a call that times out (idle-read timeout, after the request was already fully
/// written) must not be retried, and must invalidate the connection so the *next* call
/// transparently reconnects rather than reusing the dead stream — even if the abandoned remote
/// eventually tries to reply late on the now-closed connection.
#[test]
fn attached_mode_timeout_invalidates_connection_and_next_call_reconnects() {
    let dir = TempDir::new().unwrap();
    // The stub's reply to call 1 lands after the 600ms call timeout (so call 1 genuinely times
    // out), well after the client will have already closed and reconnected for call 2.
    let socket_path = spawn_stale_response_remote(&dir, Duration::from_millis(850));

    let mut cmd = Command::new(binary_path());
    cmd.env("LCG_ATTACHED_CALL_TIMEOUT_MS", "600");
    cmd.args(["--mcp-stdio", "--connect", socket_path.to_str().unwrap()]);
    let mut mcp = McpClient::spawn(cmd);
    mcp.initialize();

    let resp1 = mcp.call_tool("knowledge_status", json!({}));
    assert_eq!(
        resp1["result"]["isError"],
        json!(true),
        "expected call 1 to time out before the stub replies: {resp1:?}"
    );

    let resp2 = mcp.call_tool("knowledge_status", json!({}));
    assert_eq!(
        resp2["result"]["isError"].as_bool(),
        Some(false),
        "expected call 2 to succeed via a fresh reconnect: {resp2:?}"
    );
    assert_eq!(
        resp2["result"]["structuredContent"]["marker"],
        json!("CALL-2-CORRECT"),
        "call 2 must receive its own response over the reconnected connection, unaffected by \
         call 1's late stale reply on the now-closed original connection: {resp2:?}"
    );

    mcp.shutdown();
}

/// Spawns a stub "remote service" that behaves like the real one for a slow, cooperative ingest:
/// if (and only if) the request carries a `_progress_token`, it keeps the connection busy with a
/// progress frame every `frame_every` for `total`, then answers. Without a token it stays silent
/// for `total` (as the service did before #861 for a token-less request). The request line it saw
/// is recorded so the test can assert the token was sent.
fn spawn_slow_ingest_remote(
    dir: &TempDir,
    frame_every: Duration,
    total: Duration,
) -> (PathBuf, Arc<std::sync::Mutex<Option<serde_json::Value>>>) {
    let socket_path = dir.path().join("slow-ingest.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind slow-ingest stub socket");
    let seen = Arc::new(std::sync::Mutex::new(None));
    let seen_w = Arc::clone(&seen);
    std::thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().expect("clone stub stream"));
            let mut writer = stream;
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                return;
            }
            let Ok(req) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                return;
            };
            let id = req["id"].clone();
            let streaming = !req["params"]["_progress_token"].is_null();
            *seen_w.lock().unwrap() = Some(req);
            let start = Instant::now();
            while start.elapsed() < total {
                std::thread::sleep(frame_every);
                if streaming
                    && writeln!(
                        writer,
                        "{}",
                        json!({"type": "progress", "phase": "heartbeat"})
                    )
                    .is_err()
                {
                    return;
                }
            }
            let _ = writeln!(
                writer,
                "{}",
                json!({"jsonrpc": "2.0", "id": id, "result": {"success": true}})
            );
        }
    });
    (socket_path, seen)
}

/// Issue #861: the remote now cancels `process_chunk` when the connection drops, and the attached
/// backend drops it after `call_timeout` of silence. An ingest that runs longer than the timeout
/// must therefore keep receiving frames: the backend asks for them (`_progress_token`) even though
/// `process_chunk` is not an MCP-streaming method, and they keep its idle timer from firing.
#[test]
fn attached_mode_slow_cooperative_ingest_outlives_the_idle_timeout() {
    let dir = TempDir::new().unwrap();
    let (socket_path, seen) = spawn_slow_ingest_remote(
        &dir,
        Duration::from_millis(150),
        Duration::from_millis(1500),
    );

    let mut cmd = Command::new(binary_path());
    cmd.env("LCG_ATTACHED_CALL_TIMEOUT_MS", "500");
    cmd.args(["--mcp-stdio", "--connect", socket_path.to_str().unwrap()]);
    let mut mcp = McpClient::spawn(cmd);
    mcp.initialize();

    let resp = mcp.call_tool(
        "knowledge_process_chunk",
        json!({"chunk_text": "slow chunk", "chunk_id": "c1", "source_file": "s.md"}),
    );
    assert_eq!(
        resp["result"]["isError"].as_bool(),
        Some(false),
        "a 1.5 s ingest must outlive the 500 ms idle timeout: {resp:?}"
    );
    let req = seen.lock().unwrap().clone().expect("remote saw a request");
    assert_eq!(req["method"], "knowledge_process_chunk");
    assert!(
        !req["params"]["_progress_token"].is_null(),
        "attached backend must request progress frames for cooperative methods: {req}"
    );

    mcp.shutdown();
}

#[test]
fn attached_mode_call_times_out_on_hung_remote_instead_of_blocking_forever() {
    let dir = TempDir::new().unwrap();
    let socket_path = spawn_hanging_remote(&dir);

    let mut cmd = Command::new(binary_path());
    cmd.env("LCG_ATTACHED_CALL_TIMEOUT_MS", "500");
    cmd.args(["--mcp-stdio", "--connect", socket_path.to_str().unwrap()]);
    let mut mcp = McpClient::spawn(cmd);
    mcp.initialize();

    let start = Instant::now();
    let resp = mcp.call_tool("knowledge_status", json!({}));
    let elapsed = start.elapsed();

    assert_eq!(
        resp["result"]["isError"],
        json!(true),
        "expected a clean tool error when the attached call times out: {resp:?}"
    );
    let message = resp["result"]["structuredContent"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(
        message.contains("timed out"),
        "expected a timeout-specific error message: {resp:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "expected the call to fail quickly via timeout rather than block, took {elapsed:?}"
    );

    mcp.shutdown();
}

// ── #213: reconnect-after-remote-restart (SC-003) ──────────────────────────────

/// SC-003: after the remote service process is killed and a fresh instance is started on the
/// same socket path, the next call issued through the same, still-running attached MCP client
/// process succeeds without that client process being restarted.
#[test]
fn attached_mode_reconnects_after_remote_service_restart() {
    let socket_dir = TempDir::new().unwrap();
    let socket_path = socket_dir.path().join("service.sock");
    let port = spawn_stub_embedder();
    let url = format!("http://127.0.0.1:{port}/v1/embeddings");

    let db_dir1 = TempDir::new().unwrap();
    let mut service = spawn_socket_service_at(&socket_path, &db_dir1, &url);

    let mut mcp = spawn_attached(&socket_path, &[]);
    mcp.initialize();

    let resp1 = mcp.call_tool("knowledge_status", json!({}));
    assert!(
        resp1["result"]["isError"].as_bool() != Some(true),
        "first call should succeed: {resp1:?}"
    );

    // Simulate a remote restart: kill the old instance, start a fresh one on the same socket
    // path (main.rs removes any stale socket file before binding).
    service.kill().ok();
    service.wait().ok();

    let db_dir2 = TempDir::new().unwrap();
    let _service2 = spawn_socket_service_at(&socket_path, &db_dir2, &url);

    let resp2 = mcp.call_tool("knowledge_status", json!({}));
    assert!(
        resp2["result"]["isError"].as_bool() != Some(true),
        "second call after remote restart should succeed via transparent reconnect, without \
         restarting the attached MCP client process: {resp2:?}"
    );

    mcp.shutdown();
}

// ── #575: lazy connect by default ───────────────────────────────────────────────

/// User Story 1 / SC-001: `initialize` and `tools/list` must succeed against a socket path that
/// was never bound by any daemon, with no dial attempted. Only a subsequent `tools/call`
/// attempts the dial, fails, and surfaces `isError: true` naming the socket path — the process
/// never exits.
#[test]
fn attached_mode_lazy_connect_serves_handshake_without_daemon() {
    let dir = TempDir::new().unwrap();
    // Never bound by any listener — parent directory exists (TempDir), but the socket file
    // itself does not, matching the exact repro in #574/#575.
    let socket_path = dir.path().join("does-not-exist.sock");

    let mut mcp = spawn_attached(&socket_path, &["--scope=read"]);
    mcp.initialize();

    let tools = mcp.list_tools();
    assert!(
        !tools.is_empty(),
        "expected the read-scope tool set to be served from the compiled-in registry without \
         dialling the socket"
    );

    let resp = mcp.call_tool("knowledge_status", json!({}));
    assert_eq!(
        resp["result"]["isError"],
        json!(true),
        "expected a clean tool error dialling an unbound socket, not a crash: {resp:?}"
    );
    let message = resp["result"]["structuredContent"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(
        message.contains(socket_path.to_str().unwrap()),
        "expected the error message to name the socket path, got: {resp:?}"
    );

    mcp.shutdown();
}

/// User Story 2 / SC-002: once the daemon becomes reachable at the same socket path a session
/// already handshook against, the next `tools/call` succeeds via the same lazy-redial machinery
/// that already handles a connection going dead mid-session — with no client-side reconnect
/// (no new `initialize`, no process restart).
#[test]
fn attached_mode_lazy_connect_succeeds_once_daemon_starts_after_handshake() {
    let socket_dir = TempDir::new().unwrap();
    let socket_path = socket_dir.path().join("service.sock");

    let mut mcp = spawn_attached(&socket_path, &[]);
    mcp.initialize();

    let resp1 = mcp.call_tool("knowledge_status", json!({}));
    assert_eq!(
        resp1["result"]["isError"],
        json!(true),
        "expected the first call to fail: no daemon has been started yet: {resp1:?}"
    );

    let port = spawn_stub_embedder();
    let url = format!("http://127.0.0.1:{port}/v1/embeddings");
    let db_dir = TempDir::new().unwrap();
    let _service = spawn_socket_service_at(&socket_path, &db_dir, &url);

    let resp2 = mcp.call_tool("knowledge_status", json!({}));
    assert!(
        resp2["result"]["isError"].as_bool() != Some(true),
        "expected the call to succeed via lazy dial now that the daemon is up, with no \
         client-side reconnect on the same MCP session: {resp2:?}"
    );

    mcp.shutdown();
}

/// User Story 4 / SC-004: `--connect-eager` restores byte-for-byte parity with the pre-#575
/// behavior — dial at startup, exit immediately (never reaching `initialize`) if the socket is
/// unreachable. Mirrors `embedder_degraded_mcp.rs`'s
/// `socket_mode_still_fails_fast_on_unreachable_embedder` pattern: a raw `Command::output()`
/// call with stdin/stdout closed, asserting on exit status, elapsed time, and stderr content.
#[test]
fn attached_mode_connect_eager_fails_fast_on_unreachable_socket() {
    let dir = TempDir::new().unwrap();
    let socket_path = dir.path().join("does-not-exist.sock");

    let mut cmd = Command::new(binary_path());
    cmd.args([
        "--mcp-stdio",
        "--connect",
        socket_path.to_str().unwrap(),
        "--connect-eager",
        "--scope=read",
    ]);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let start = Instant::now();
    let output = cmd.output().expect("spawn liminis-context-graph");
    let elapsed = start.elapsed();

    assert!(
        !output.status.success(),
        "--connect-eager must still fail fast on an unreachable socket, never reaching initialize"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "expected an immediate failure, took {elapsed:?}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(socket_path.to_str().unwrap()),
        "expected the unchanged dial() error message naming the socket path, got stderr: {stderr}"
    );
}

// ── #213: write-time failure auto-retry (SC-004) ────────────────────────────────

/// Spawns a stub remote that accepts a first connection, serves exactly one request/response
/// on it, then fully closes that connection — simulating the remote dying between calls (idle,
/// not mid-call) — and then accepts a *second* connection for the client's write-time-failure
/// auto-retry (FR-007/FR-008). Returns the total count of request lines the remote observed,
/// so the test can assert no duplicate request reached it.
fn spawn_write_failure_remote(dir: &TempDir) -> (PathBuf, Arc<AtomicUsize>) {
    let socket_path = dir.path().join("writefail.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind write-failure stub socket");
    let request_count = Arc::new(AtomicUsize::new(0));
    let request_count_thread = Arc::clone(&request_count);
    std::thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().expect("clone stub stream"));
            let mut writer = stream;
            let mut line = String::new();
            reader.read_line(&mut line).expect("read call1 request");
            request_count_thread.fetch_add(1, Ordering::SeqCst);
            let req: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            let id = req["id"].clone();
            let resp = json!({"jsonrpc": "2.0", "id": id, "result": {"marker": "CALL-1-OK"}});
            writeln!(writer, "{resp}").expect("write call1 response");
            // `reader`/`writer` drop at end of scope, fully closing this connection.
        }

        if let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().expect("clone stub stream"));
            let mut writer = stream;
            let mut line = String::new();
            reader
                .read_line(&mut line)
                .expect("read call2 retried request");
            request_count_thread.fetch_add(1, Ordering::SeqCst);
            let req: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            let id = req["id"].clone();
            let resp =
                json!({"jsonrpc": "2.0", "id": id, "result": {"marker": "CALL-2-VIA-RECONNECT"}});
            writeln!(writer, "{resp}").expect("write call2 response");
        }
    });
    (socket_path, request_count)
}

/// SC-004: a simulated write-time connection failure (the remote closed the connection between
/// calls, so the request never reached it) is retried automatically and succeeds against the
/// reconnected socket, with no duplicate request observed by the remote.
#[test]
fn attached_mode_write_time_failure_auto_retries_once_and_succeeds() {
    let dir = TempDir::new().unwrap();
    let (socket_path, request_count) = spawn_write_failure_remote(&dir);

    let mut mcp = spawn_attached(&socket_path, &[]);
    mcp.initialize();

    let resp1 = mcp.call_tool("knowledge_status", json!({}));
    assert!(
        resp1["result"]["isError"].as_bool() != Some(true),
        "call 1 should succeed: {resp1:?}"
    );
    assert_eq!(
        resp1["result"]["structuredContent"]["marker"],
        json!("CALL-1-OK")
    );

    // Give the OS a moment to fully tear down the first connection before call 2's write.
    std::thread::sleep(Duration::from_millis(200));

    let resp2 = mcp.call_tool("knowledge_status", json!({}));
    assert!(
        resp2["result"]["isError"].as_bool() != Some(true),
        "call 2 should auto-retry once over a reconnected connection and succeed: {resp2:?}"
    );
    assert_eq!(
        resp2["result"]["structuredContent"]["marker"],
        json!("CALL-2-VIA-RECONNECT")
    );

    assert_eq!(
        request_count.load(Ordering::SeqCst),
        2,
        "expected exactly 2 requests observed by the remote (write-time failure means the \
         first attempt never reached it, and only one retry is performed): {}",
        request_count.load(Ordering::SeqCst)
    );

    mcp.shutdown();
}

// ── #213: post-write failure is not retried, next call reconnects (SC-005) ─────

/// Spawns a stub remote that accepts a connection, reads the request, then closes without ever
/// responding — simulating the remote exiting mid-call (FR-010's ambiguous, must-not-retry
/// case) — and then accepts a *second* connection for the client's next (unrelated) call, which
/// must succeed via a fresh reconnect.
fn spawn_close_after_request_remote(dir: &TempDir) -> PathBuf {
    let socket_path = dir.path().join("closeafterread.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind close-after-request stub socket");
    std::thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            // Drop here: the connection closes without ever writing a response.
        }

        if let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().expect("clone stub stream"));
            let mut writer = stream;
            let mut line = String::new();
            reader
                .read_line(&mut line)
                .expect("read second call request");
            let req: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            let id = req["id"].clone();
            let resp = json!({"jsonrpc": "2.0", "id": id, "result": {"marker": "CALL-2-FRESH"}});
            writeln!(writer, "{resp}").expect("write second call response");
        }
    });
    socket_path
}

/// SC-005: a simulated post-write connection failure (the remote closes after reading the
/// request but before responding) fails that one call with a descriptive error — and does not
/// retry it, since the request may already have reached the remote — while a subsequent call on
/// the same attached client process succeeds via a fresh reconnect.
#[test]
fn attached_mode_post_write_failure_not_retried_but_next_call_reconnects() {
    let dir = TempDir::new().unwrap();
    let socket_path = spawn_close_after_request_remote(&dir);

    let mut mcp = spawn_attached(&socket_path, &[]);
    mcp.initialize();

    let resp1 = mcp.call_tool("knowledge_status", json!({}));
    assert_eq!(
        resp1["result"]["isError"],
        json!(true),
        "call 1 should fail cleanly when the remote closes mid-call without responding: {resp1:?}"
    );
    let message1 = resp1["result"]["structuredContent"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(
        message1.contains("closed"),
        "expected a descriptive connection-lost error, got: {resp1:?}"
    );

    let resp2 = mcp.call_tool("knowledge_status", json!({}));
    assert!(
        resp2["result"]["isError"].as_bool() != Some(true),
        "call 2 should succeed via a fresh reconnect, unaffected by call 1's ambiguous \
         mid-call failure: {resp2:?}"
    );
    assert_eq!(
        resp2["result"]["structuredContent"]["marker"],
        json!("CALL-2-FRESH")
    );

    mcp.shutdown();
}

// ── #213: reprocess_entity_types progress re-arms the attached idle timeout (SC-001) ───

/// Spawns a stub remote that, after reading the request, emits `count` `{"type":"progress"}`
/// lines each `gap` apart before a terminal response. Each individual gap must be shorter than
/// the client's idle timeout (so no single read ever legitimately times out), while the *total*
/// span (`count * gap`) must exceed it — the call can only succeed end-to-end if every progress
/// line re-arms the per-read timer rather than one window bounding the call as a whole.
fn spawn_progress_remote(dir: &TempDir, gap: Duration, count: u32) -> PathBuf {
    let socket_path = dir.path().join("progress.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind progress stub socket");
    std::thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().expect("clone stub stream"));
            let mut writer = stream;
            let mut line = String::new();
            reader.read_line(&mut line).expect("read request");
            let req: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            let id = req["id"].clone();

            for i in 0..count {
                std::thread::sleep(gap);
                let p = json!({"type": "progress", "phase": "classifying", "processed": i});
                writeln!(writer, "{p}").expect("write progress line");
            }

            let resp = json!({
                "jsonrpc": "2.0", "id": id,
                "result": {"success": true, "marker": "REPROCESS-DONE"}
            });
            writeln!(writer, "{resp}").expect("write terminal response");
        }
    });
    socket_path
}

/// SC-001 (attached-mode transport half): `knowledge_reprocess_entity_types` is now registered
/// in `is_streaming_method` (FR-003), so a progress-tracked call's per-read idle timer re-arms
/// on each progress line — even though the idle timeout is far shorter than the total call
/// duration, the call succeeds because it's never actually idle for that long at any single
/// read.
#[test]
fn attached_mode_reprocess_entity_types_progress_rearms_idle_timeout() {
    let dir = TempDir::new().unwrap();
    // 4 progress lines, 300ms apart (each individually well under the 500ms idle timeout), for
    // a total span of ~1200ms — comfortably longer than one 500ms window. The call can only
    // succeed if every progress line re-arms the per-read timer instead of one window bounding
    // the call as a whole.
    let socket_path = spawn_progress_remote(&dir, Duration::from_millis(300), 4);

    let mut cmd = Command::new(binary_path());
    cmd.env("LCG_ATTACHED_CALL_TIMEOUT_MS", "500");
    cmd.args(["--mcp-stdio", "--connect", socket_path.to_str().unwrap()]);
    let mut mcp = McpClient::spawn(cmd);
    mcp.initialize();

    let resp = mcp.call_tool_with_progress(
        "knowledge_reprocess_entity_types",
        json!({}),
        "progress-tok-entity",
        Duration::from_secs(10),
    );
    assert!(
        resp["result"]["isError"].as_bool() != Some(true),
        "expected the call to succeed, not false-timeout, since progress re-arms the idle \
         timer: {resp:?}"
    );
    assert_eq!(
        resp["result"]["structuredContent"]["marker"],
        json!("REPROCESS-DONE")
    );
    assert!(
        mcp.stashed_notifications
            .iter()
            .any(|n| n["method"] == "notifications/progress"),
        "expected at least one bridged progress notification, got: {:?}",
        mcp.stashed_notifications
    );

    mcp.shutdown();
}

// ── #1042: attached mode over the daemon's loopback TCP listener ──────────────────────────────

/// A socket daemon that also listens on loopback TCP; returns it, its socket path, the TCP
/// address and the token-file path.
fn spawn_tcp_daemon(dir: &TempDir) -> (ChildGuard, PathBuf, std::net::SocketAddr, PathBuf) {
    let socket_path = dir.path().join("service.sock");
    let token_file = dir.path().join("service.token");
    let mut cmd = Command::new(binary_path());
    cmd.env("LCG_DB_PATH", dir.path().join("test.db"))
        .env("LCG_SOCKET_PATH", &socket_path)
        .env("LCG_WAL_DIR", dir.path().join("wal"))
        .env("LCG_SHUTDOWN_TIMEOUT_MS", "2000")
        .env_remove("LCG_TCP_TOKEN_FILE")
        .env_remove("LCG_LISTEN_TCP")
        .args(["--embedder", "test", "--extractor", "test"])
        .args(["--listen-tcp", "127.0.0.1:0"]);
    let child = ChildGuard::spawn(cmd);
    let ep = common::tcp::wait_for_endpoint(
        &dir.path().join("service.tcp.json"),
        Duration::from_secs(20),
    );
    assert!(wait_for_socket(&socket_path, Duration::from_secs(20)));
    assert_eq!(ep.token_file, token_file);
    (child, socket_path, ep.addr, token_file)
}

fn spawn_attached_tcp(addr: std::net::SocketAddr, token_file: &Path, extra: &[&str]) -> McpClient {
    let mut cmd = Command::new(binary_path());
    cmd.env_remove("LCG_TCP_TOKEN_FILE")
        .args(["--mcp-stdio", "--connect", &format!("tcp://{addr}")])
        .arg(format!("--tcp-token-file={}", token_file.display()))
        .args(extra);
    McpClient::spawn(cmd)
}

/// FR-020 / User Story 4: the helper authenticates over TCP and keeps its `--scope` restriction.
#[test]
fn attached_mode_over_tcp_forwards_reads_and_keeps_its_scope() {
    let dir = TempDir::new().unwrap();
    let (_daemon, socket_path, addr, token_file) = spawn_tcp_daemon(&dir);
    let mut mcp = spawn_attached_tcp(addr, &token_file, &["--scope=read"]);
    mcp.initialize();

    let resp = mcp.call_tool("knowledge_status", json!({}));
    assert_ne!(resp["result"]["isError"], json!(true), "{resp}");
    let socket = socket_request(&socket_path, "knowledge_status", json!({}));
    assert_eq!(
        resp["result"]["structuredContent"]["entity_count"],
        socket["result"]["entity_count"]
    );

    let names: Vec<String> = mcp
        .list_tools()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert!(names.contains(&"knowledge_status".to_string()));
    assert!(
        !names.contains(&"knowledge_assert_entity".to_string()),
        "a write tool must not be advertised under --scope=read: {names:?}"
    );
    let resp = mcp.call_tool(
        "knowledge_assert_entity",
        json!({"name": "Nope", "group_id": "g", "summary": "s"}),
    );
    assert!(
        resp.get("error").is_some() || resp["result"]["isError"] == json!(true),
        "an out-of-scope write must be refused: {resp}"
    );
    let nodes = socket_request(
        &socket_path,
        "knowledge_get_nodes_by_group",
        json!({"group_ids": ["g"]}),
    );
    assert!(!nodes.to_string().contains("Nope"), "{nodes}");
    mcp.shutdown();
}

/// FR-020 / User Story 4 scenario 2: a wrong token fails the call with an error naming the token
/// file (never the token) and does not hang; `--connect-eager` exits non-zero.
#[test]
fn attached_mode_over_tcp_with_a_wrong_token_fails_clearly_and_fast() {
    let dir = TempDir::new().unwrap();
    let (_daemon, socket, addr, _real) = spawn_tcp_daemon(&dir);
    // The socket and endpoint file exist before the DB opens, but the accept loop (and so the
    // greeting) only starts after bootstrap. Wait for it, so the timer below measures the
    // refusal and not daemon start-up on a loaded host.
    socket_request(&socket, "health_check", json!({}));
    let wrong_file = dir.path().join("wrong.token");
    let wrong = "e".repeat(64);
    std::fs::write(&wrong_file, format!("{wrong}\n")).unwrap();

    let mut mcp = spawn_attached_tcp(addr, &wrong_file, &[]);
    mcp.initialize();
    let started = Instant::now();
    let resp = mcp.call_tool("knowledge_status", json!({}));
    assert!(started.elapsed() < Duration::from_secs(10), "must not hang");
    assert_eq!(resp["result"]["isError"], json!(true), "{resp}");
    let text = resp.to_string();
    assert!(text.contains("wrong.token"), "{text}");
    assert!(text.contains("auth_failed"), "{text}");
    assert!(!text.contains(&wrong), "token leaked: {text}");
    mcp.shutdown();

    let mut cmd = Command::new(binary_path());
    cmd.env_remove("LCG_TCP_TOKEN_FILE")
        .args(["--mcp-stdio", "--connect", &format!("tcp://{addr}")])
        .arg(format!("--tcp-token-file={}", wrong_file.display()))
        .arg("--connect-eager")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let out = cmd.output().unwrap();
    assert!(
        !out.status.success(),
        "--connect-eager with a wrong token must exit"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("wrong.token") && !stderr.contains(&wrong),
        "{stderr}"
    );
}

/// A port squatter (Pruefer [1], ADR-1042): a fake server that answers everything. Each
/// accepted connection gets `greeting` (if any) and then `answer` to every line it sends. The
/// returned list collects every line any connection sent.
fn spawn_fake_server(
    greeting: Option<serde_json::Value>,
    answer: serde_json::Value,
) -> (std::net::SocketAddr, Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let received = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&received);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let (greeting, answer, seen) = (greeting.clone(), answer.clone(), Arc::clone(&seen));
            std::thread::spawn(move || {
                if let Some(g) = greeting {
                    let _ = writeln!(stream, "{g}");
                }
                let reader = BufReader::new(stream.try_clone().unwrap());
                for line in reader.lines() {
                    let Ok(line) = line else { return };
                    seen.lock().unwrap().push(line);
                    let _ = writeln!(stream, "{answer}");
                }
            });
        }
    });
    (addr, received)
}

/// The helper authenticates the server before forwarding anything. A fake server that cannot
/// prove it holds the token gets neither the token nor any request, and the call fails with the
/// documented error.
#[test]
fn attached_mode_over_tcp_never_sends_the_token_or_a_request_to_a_fake_server() {
    let dir = TempDir::new().unwrap();
    let token = "d".repeat(64);
    let token_file = dir.path().join("service.token");
    std::fs::write(&token_file, format!("{token}\n")).unwrap();
    let challenge = json!({"jsonrpc":"2.0","method":"auth_challenge",
                           "params":{"server_nonce": "ab".repeat(32)}});
    let yes = json!({"jsonrpc":"2.0","id":0,"result":{"authenticated":true}});
    // (first line the fake server sends, its answer to every line, may the helper send `auth`?)
    for (first, answer, may_send_auth) in [
        // Says yes to everything, with no server proof.
        (challenge.clone(), yes.clone(), true),
        // Says yes with a made-up server proof.
        (
            challenge,
            json!({"jsonrpc":"2.0","id":0,
                   "result":{"authenticated":true,"server_proof":"cd".repeat(32)}}),
            true,
        ),
        // No greeting, just an unprompted "yes": the helper sends nothing at all.
        (yes.clone(), yes, false),
    ] {
        let (addr, received) = spawn_fake_server(Some(first), answer);
        let mut mcp = spawn_attached_tcp(addr, &token_file, &[]);
        mcp.initialize();
        let resp = mcp.call_tool("knowledge_status", json!({}));
        assert_eq!(resp["result"]["isError"], json!(true), "{resp}");
        let text = resp.to_string();
        assert!(text.contains("is not the lcg service"), "{text}");
        assert!(
            text.contains("service.token") && !text.contains(&token),
            "{text}"
        );
        mcp.shutdown();
        let sent = received.lock().unwrap().clone();
        assert_eq!(!sent.is_empty(), may_send_auth, "sent {sent:?}");
        for line in &sent {
            assert!(
                !line.contains(&token),
                "token sent to a fake server: {line}"
            );
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(
                v["method"], "auth",
                "a request reached a fake server: {line}"
            );
        }
    }
}

#[test]
fn attached_tcp_form_needs_a_token_file_and_a_loopback_address() {
    for (connect, token) in [
        ("tcp://127.0.0.1:4000", None),
        ("tcp://0.0.0.0:4000", Some("/t")),
        ("tcp://localhost:4000", Some("/t")),
        ("tcp://127.0.0.1:0", Some("/t")),
    ] {
        let mut cmd = Command::new(binary_path());
        cmd.env_remove("LCG_TCP_TOKEN_FILE")
            .args(["--mcp-stdio", "--connect", connect])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if let Some(t) = token {
            cmd.args(["--tcp-token-file", t]);
        }
        let out = cmd.output().unwrap();
        assert!(!out.status.success(), "{connect}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("--connect"), "{connect}: {stderr}");
    }
}
