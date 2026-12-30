//! Binary-level tests for the opt-in loopback TCP listener (issue #1042, ADR-1042): token auth,
//! the endpoint and token files, startup validation, shutdown cleanup, rotation, degraded-mode
//! reachability, and that nothing changes without the flag. Each test runs the real binary in a
//! fresh working directory with the offline test providers, so the default `.lcg/` paths are
//! exercised.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::TempDir;

use crate::common;
use common::tcp::{read_token, wait_for_endpoint, wait_tcp_healthy, Endpoint, TcpClient};
use common::{binary_path, ChildGuard};

struct Daemon {
    child: ChildGuard,
    stderr: PathBuf,
}

impl Daemon {
    /// SIGTERM, then wait for a graceful exit.
    fn stop(&mut self) {
        // SAFETY: plain kill(2) on our own child's pid.
        unsafe {
            libc::kill(self.child.id() as i32, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if self.child.try_wait().unwrap().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("daemon did not exit after SIGTERM");
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(&self.stderr).unwrap_or_default()
    }
}

fn lcg(dir: &Path) -> PathBuf {
    dir.join(".lcg")
}

fn endpoint_path(dir: &Path) -> PathBuf {
    lcg(dir).join("service.tcp.json")
}

fn token_path(dir: &Path) -> PathBuf {
    lcg(dir).join("service.token")
}

/// The binary in `dir` with the offline providers and no inherited TCP / allow-list settings.
fn base_cmd(dir: &Path) -> Command {
    let mut cmd = Command::new(binary_path());
    cmd.current_dir(dir)
        .env_remove("LCG_LISTEN_TCP")
        .env_remove("LCG_TCP_TOKEN_FILE")
        .env_remove("LCG_WRITABLE_GROUPS")
        .env_remove("LCG_SOCKET_PATH")
        .env_remove("LCG_DB_PATH")
        .env_remove("LCG_WAL_DIR")
        .env("LCG_SHUTDOWN_TIMEOUT_MS", "2000")
        .args(["--embedder", "test", "--extractor", "test"]);
    cmd
}

fn spawn(dir: &Path, configure: impl FnOnce(&mut Command)) -> Daemon {
    let mut cmd = base_cmd(dir);
    configure(&mut cmd);
    let stderr = dir.join(format!(
        "stderr-{}.log",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    cmd.stdout(Stdio::null())
        .stderr(std::fs::File::create(&stderr).unwrap());
    Daemon {
        child: ChildGuard::spawn(cmd),
        stderr,
    }
}

/// Starts a daemon with `--listen-tcp 127.0.0.1:0` (plus `configure`) and waits until it serves
/// authenticated TCP requests.
fn spawn_tcp(dir: &Path, configure: impl FnOnce(&mut Command)) -> (Daemon, Endpoint, String) {
    let daemon = spawn(dir, |c| {
        c.args(["--listen-tcp", "127.0.0.1:0"]);
        configure(c);
    });
    let ep = wait_for_endpoint(&endpoint_path(dir), Duration::from_secs(30));
    let token = read_token(&ep.token_file);
    wait_tcp_healthy(ep.addr, &token, Duration::from_secs(60));
    (daemon, ep, token)
}

fn socket_call(dir: &Path, method: &str, params: Value) -> Value {
    use std::io::{BufRead, BufReader, Write};
    let mut s = UnixStream::connect(lcg(dir).join("service.sock")).expect("connect socket");
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    writeln!(
        s,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})
    )
    .unwrap();
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).unwrap();
    serde_json::from_str(line.trim()).unwrap()
}

fn chunk_params(text: &str, chunk_id: &str) -> Value {
    json!({
        "chunk_text": text, "chunk_id": chunk_id, "source_file": "doc.md",
        "reference_time": "2026-12-07T00:00:00Z", "group_id": "g",
    })
}

/// The refusal written to a refused connection (if any), and that the server then closed it.
fn refused(ep: &Endpoint, first: &[u8]) -> Vec<Value> {
    let mut c = TcpClient::connect(ep.addr).unwrap();
    c.send_raw(first);
    // A request pipelined behind the refused line must never run.
    c.send(
        99,
        "knowledge_assert_entity",
        json!({"name": "Ghost", "group_id": "g"}),
    );
    c.read_until_closed()
}

// ── SC-001 / SC-002 / SC-005 ────────────────────────────────────────────────────────────────

#[test]
fn authenticated_tcp_client_gets_the_socket_surface_and_others_are_refused() {
    let dir = TempDir::new().unwrap();
    let (mut daemon, ep, token) = spawn_tcp(dir.path(), |_| {});

    // The endpoint file names the bound port and an absolute token-file path, never the token.
    assert!(ep.addr.ip().is_loopback() && ep.addr.port() != 0);
    assert!(ep.token_file.is_absolute(), "{}", ep.token_file.display());
    assert_eq!(
        ep.token_file.canonicalize().unwrap(),
        token_path(dir.path()).canonicalize().unwrap()
    );
    assert!(!ep.raw.contains(&token), "endpoint file leaked the token");
    let mode = std::fs::metadata(&ep.token_file)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    assert_eq!(token.len(), 64);

    let mut c = TcpClient::authenticated(ep.addr, &token);
    let health = c.call(1, "health_check", json!({}));
    assert_eq!(health["result"]["healthy"], true, "{health}");

    // A write, then the same read over TCP and over the socket.
    let w = c.call(
        2,
        "knowledge_assert_entity",
        json!({"name": "Widget", "group_id": "g", "summary": "a widget"}),
    );
    assert!(w["error"].is_null(), "{w}");
    let params = json!({"group_ids": ["g"]});
    let over_tcp = c.call(3, "knowledge_get_nodes_by_group", params.clone());
    let over_socket = socket_call(dir.path(), "knowledge_get_nodes_by_group", params);
    assert_eq!(over_tcp["result"], over_socket["result"]);
    let status_tcp = c.call(4, "knowledge_status", json!({}));
    assert!(
        status_tcp["result"]["entity_count"].as_u64().unwrap() >= 1,
        "{status_tcp}"
    );

    // An error is the same error.
    let bad_tcp = c.call(5, "knowledge_no_such_method", json!({}));
    let bad_socket = socket_call(dir.path(), "knowledge_no_such_method", json!({}));
    assert_eq!(bad_tcp["error"]["code"], bad_socket["error"]["code"]);

    // Streaming: progress frames, then the result.
    let mut params = chunk_params("Alice -> Bob: Alice knows Bob", "c1");
    params["_progress_token"] = json!("tok");
    c.send(6, "knowledge_process_chunk", params);
    let mut frames = 0;
    let result = loop {
        let v = c.read().expect("stream ended early");
        if v["type"] == "progress" {
            frames += 1;
        } else {
            break v;
        }
    };
    assert!(frames > 0, "no progress frames");
    assert_eq!(result["id"], 6);
    assert_eq!(result["result"]["success"], true, "{result}");
    // `auth` again is a harmless no-op.
    let again = c.call(7, "auth", json!({"token": "whatever"}));
    assert_eq!(again["result"]["authenticated"], true);
    drop(c);

    // ── Refusals (SC-002): each answered where possible, then closed; nothing runs. ──
    // A proof made with the wrong token.
    let wrong = "f".repeat(64);
    let mut c = TcpClient::connect(ep.addr).unwrap();
    let (params, _) = common::tcp::auth_params(&wrong, c.port, &c.server_nonce);
    c.send(1, "auth", params);
    c.send(
        99,
        "knowledge_assert_entity",
        json!({"name": "Ghost", "group_id": "g"}),
    );
    let out = c.read_until_closed();
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(out[0]["error"]["code"], -32009);
    assert_eq!(out[0]["error"]["data"]["reason"], "auth_failed");

    // The right token, proved for another port, as a client that dialled a relay on that port
    // would: refused, because the daemon checks against its own bound port (ADR-1042).
    let mut c = TcpClient::connect(ep.addr).unwrap();
    let (params, _) = common::tcp::auth_params(&token, c.port.wrapping_add(1), &c.server_nonce);
    c.send(1, "auth", params);
    c.send(2, "health_check", json!({}));
    let out = c.read_until_closed();
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(out[0]["error"]["code"], -32009, "{out:?}");
    assert!(out[0]["result"]["server_proof"].is_null(), "{out:?}");

    // The old plain-token form is refused, even with the right token.
    let out = refused(
        &ep,
        format!(
            "{}\n",
            json!({"jsonrpc":"2.0","id":1,"method":"auth","params":{"token": token}})
        )
        .as_bytes(),
    );
    assert_eq!(out[0]["error"]["code"], -32009, "{out:?}");

    // A proof captured from one connection is refused on the next (fresh server nonce).
    let mut first = TcpClient::connect(ep.addr).unwrap();
    let (captured, _) = common::tcp::auth_params(&token, first.port, &first.server_nonce);
    assert_eq!(
        first.call(1, "auth", captured.clone())["result"]["authenticated"],
        true
    );
    drop(first);
    let out = refused(
        &ep,
        format!(
            "{}\n",
            json!({"jsonrpc":"2.0","id":1,"method":"auth","params": captured})
        )
        .as_bytes(),
    );
    assert_eq!(out[0]["error"]["code"], -32009, "replayed proof: {out:?}");

    let out = refused(
        &ep,
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"auth\",\"params\":{}}\n",
    );
    assert_eq!(out[0]["error"]["code"], -32009, "{out:?}");

    let out = refused(
        &ep,
        b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"health_check\",\"params\":{}}\n",
    );
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(out[0]["id"], 3);
    assert_eq!(out[0]["error"]["code"], -32008);
    assert_eq!(out[0]["error"]["data"]["reason"], "auth_required");

    let out = refused(&ep, b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
    assert_eq!(out[0]["error"]["code"], -32008, "{out:?}");

    // Oversized first line: refused (the reply may be lost to a reset, but the server closes).
    let mut big = TcpClient::connect(ep.addr).unwrap();
    big.send_raw(&vec![b'{'; 5000]);
    let out = big.read_until_closed();
    assert!(out.iter().all(|v| v["error"]["code"] == -32008), "{out:?}");

    // Nothing pipelined behind a refusal ran.
    let ghosts = socket_call(
        dir.path(),
        "knowledge_find_entities",
        json!({"query": "Ghost"}),
    );
    assert!(
        !ghosts.to_string().contains("\"Ghost\""),
        "a refused connection's request ran: {ghosts}"
    );

    // ── SC-005 / FR-015: the token appears in no log line and no refusal. ──
    daemon.stop();
    let stderr = daemon.stderr();
    assert!(!stderr.contains(&token), "token logged");
    assert!(!stderr.contains(&wrong), "presented token logged");
    for reason in ["auth_failed", "auth_required"] {
        assert!(
            stderr.contains(&format!("refused: {reason}")),
            "no {reason} log line:\n{stderr}"
        );
    }
    assert!(stderr.contains("listening on tcp 127.0.0.1:"), "{stderr}");

    // FR-018: graceful shutdown removes the endpoint file and keeps the token file.
    assert!(
        !endpoint_path(dir.path()).exists(),
        "endpoint file left behind"
    );
    assert!(token_path(dir.path()).exists(), "token file removed");
}

// ── Degraded-mode reachability (FR-007) ─────────────────────────────────────────────────────

/// A failed workspace migration (`.graphiti/wal` cannot be moved, because `LCG_WAL_DIR`'s
/// parent is a file) puts the service into degraded mode at startup; the TCP listener is bound
/// before that, like the socket, and `health_check` / `knowledge_status` are answered over it.
#[test]
fn tcp_is_reachable_while_degraded() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join(".graphiti/wal")).unwrap();
    std::fs::write(dir.path().join("blocker"), b"").unwrap();
    let (daemon, ep, token) = spawn_tcp(dir.path(), |c| {
        c.env("LCG_WAL_DIR", "blocker/wal");
    });
    let stderr = daemon.stderr();
    assert!(stderr.contains("entering degraded mode"), "{stderr}");
    let mut c = TcpClient::authenticated(ep.addr, &token);
    let h = c.call(1, "health_check", json!({}));
    assert!(h["result"].is_object(), "{h}");
    let s = c.call(2, "knowledge_status", json!({}));
    assert!(s["result"].is_object() || s["error"].is_object(), "{s}");
}

// ── SC-004: token-file permissions ──────────────────────────────────────────────────────────

#[test]
fn a_looser_existing_token_file_fails_startup_and_is_not_tightened() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir_all(lcg(dir.path())).unwrap();
    let token = "a".repeat(64);
    let path = token_path(dir.path());
    std::fs::write(&path, format!("{token}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

    let mut cmd = base_cmd(dir.path());
    cmd.args(["--listen-tcp", "127.0.0.1:0"]);
    let out = cmd.output().unwrap();
    assert!(!out.status.success());
    let e = String::from_utf8_lossy(&out.stderr);
    assert!(e.contains("FATAL") && e.contains("service.token"), "{e}");
    assert!(e.contains("0644") && e.contains("chmod 600"), "{e}");
    assert!(!e.contains(&token), "token leaked into the error");
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o644,
        "never tightened"
    );
    assert!(!endpoint_path(dir.path()).exists());
    assert!(
        !lcg(dir.path()).join("service.sock").exists(),
        "socket bound"
    );
}

#[test]
fn a_configured_token_file_location_is_used_and_created_0600() {
    let dir = TempDir::new().unwrap();
    let custom = dir.path().join("group-container/lcg.token");
    let (_daemon, ep, token) = spawn_tcp(dir.path(), |c| {
        c.env("LCG_TCP_TOKEN_FILE", &custom);
    });
    assert_eq!(ep.token_file, custom);
    assert_eq!(read_token(&custom), token);
    assert_eq!(
        std::fs::metadata(&custom).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(
        !token_path(dir.path()).exists(),
        "default token file also created"
    );
}

// ── SC-003 / FR-002 / FR-006: startup validation ────────────────────────────────────────────

fn startup_failure(dir: &Path, configure: impl FnOnce(&mut Command)) -> String {
    let mut cmd = base_cmd(dir);
    configure(&mut cmd);
    let out = cmd.output().expect("spawn binary");
    assert!(!out.status.success(), "startup should fail");
    String::from_utf8_lossy(&out.stderr).to_string()
}

#[test]
fn invalid_listener_values_fail_startup_and_bind_nothing() {
    for (value, via_env) in [
        ("0.0.0.0:0", false),
        ("[::]:0", false),
        ("192.168.1.1:0", false),
        ("localhost:0", false),
        ("127.0.0.1", false),
        ("[::ffff:127.0.0.1]:0", false),
        ("", true),
        ("0.0.0.0:0", true),
    ] {
        let dir = TempDir::new().unwrap();
        let e = startup_failure(dir.path(), |c| {
            if via_env {
                c.env("LCG_LISTEN_TCP", value);
            } else {
                c.args(["--listen-tcp", value]);
            }
        });
        let setting = if via_env {
            "LCG_LISTEN_TCP"
        } else {
            "--listen-tcp"
        };
        assert!(e.contains("FATAL") && e.contains(setting), "{value:?}: {e}");
        assert!(!endpoint_path(dir.path()).exists(), "{value:?}");
        assert!(!token_path(dir.path()).exists(), "{value:?}");
        assert!(!lcg(dir.path()).join("service.sock").exists(), "{value:?}");
    }
    let dir = TempDir::new().unwrap();
    let e = startup_failure(dir.path(), |c| {
        c.args(["--listen-tcp", "localhost:0"]);
    });
    assert!(e.contains("127.0.0.1"), "{e}");

    // Not valid with --mcp-stdio (a CLI error).
    let out = Command::new(binary_path())
        .args(["--mcp-stdio", "--listen-tcp", "127.0.0.1:0"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--listen-tcp"));
}

#[test]
fn a_port_already_in_use_fails_startup() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let dir = TempDir::new().unwrap();
    let e = startup_failure(dir.path(), |c| {
        c.args(["--listen-tcp", &format!("127.0.0.1:{port}")]);
    });
    assert!(e.contains("FATAL") && e.contains("cannot bind"), "{e}");
    assert!(!endpoint_path(dir.path()).exists());
    assert!(
        !lcg(dir.path()).join("service.sock").exists(),
        "socket bound"
    );
}

#[test]
fn a_second_instance_on_another_port_leaves_the_live_ones_files_alone() {
    let dir = TempDir::new().unwrap();
    let (_first, ep, token) = spawn_tcp(dir.path(), |_| {});
    let before = std::fs::read_to_string(endpoint_path(dir.path())).unwrap();

    // Same socket path, a different (OS-chosen) port.
    let e = startup_failure(dir.path(), |c| {
        c.args(["--listen-tcp", "127.0.0.1:0"]);
    });
    assert!(
        e.contains("FATAL") && e.contains("another liminis-context-graph"),
        "{e}"
    );
    assert!(!e.contains(&token), "token leaked into stderr");
    assert_eq!(
        std::fs::read_to_string(endpoint_path(dir.path())).unwrap(),
        before,
        "the live instance's endpoint file was overwritten"
    );
    // The first instance still owns both its socket and its TCP listener.
    let v = socket_call(dir.path(), "health_check", json!({}));
    assert!(v.get("result").is_some(), "{v}");
    let mut c = TcpClient::authenticated(ep.addr, &token);
    let v = c.call(2, "health_check", json!({}));
    assert!(v.get("result").is_some(), "{v}");
}

// ── Rotation (User Story 5) ─────────────────────────────────────────────────────────────────

#[test]
fn rotating_the_token_refuses_the_old_one_and_accepts_the_new_one() {
    let dir = TempDir::new().unwrap();
    let (mut daemon, _ep, old) = spawn_tcp(dir.path(), |_| {});
    daemon.stop();
    std::fs::remove_file(token_path(dir.path())).unwrap();

    let (_daemon, ep, new) = spawn_tcp(dir.path(), |_| {});
    assert_ne!(old, new);
    let mut c = TcpClient::connect(ep.addr).unwrap();
    let v = c.authenticate(1, &old);
    assert_eq!(v["error"]["code"], -32009, "{v}");
    assert!(c.read().is_none(), "closed after a failed auth");
    let mut c = TcpClient::authenticated(ep.addr, &new);
    assert_eq!(
        c.call(2, "health_check", json!({}))["result"]["healthy"],
        true
    );
}

// ── SC-007 / FR-024: nothing changes without the flag ───────────────────────────────────────

#[test]
fn without_the_flag_no_listener_and_no_new_files() {
    let dir = TempDir::new().unwrap();
    let daemon = spawn(dir.path(), |c| {
        // The token-file setting alone enables nothing and touches nothing.
        c.env("LCG_TCP_TOKEN_FILE", "custom.token");
    });
    let socket = lcg(dir.path()).join("service.sock");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if socket.exists() && UnixStream::connect(&socket).is_ok() {
            let v = socket_call(dir.path(), "health_check", json!({}));
            if v["result"]["healthy"] == true {
                break;
            }
        }
        assert!(Instant::now() < deadline, "daemon never became healthy");
        std::thread::sleep(Duration::from_millis(100));
    }
    // `auth` over the socket is a no-op success, never required.
    let v = socket_call(dir.path(), "auth", json!({}));
    assert_eq!(v["result"]["authenticated"], true, "{v}");
    assert!(!token_path(dir.path()).exists());
    assert!(!endpoint_path(dir.path()).exists());
    assert!(!dir.path().join("custom.token").exists());
    let stderr = daemon.stderr();
    assert!(!stderr.contains("listening on tcp"), "{stderr}");
    let leftovers: Vec<_> = std::fs::read_dir(lcg(dir.path()))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .filter(|n| n.contains("token") || n.contains("tcp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}
