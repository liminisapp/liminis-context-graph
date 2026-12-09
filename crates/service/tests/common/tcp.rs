//! Loopback TCP client helpers for the `--listen-tcp` tests (issue #1042): read the endpoint and
//! token files, connect, authenticate and exchange newline-delimited JSON-RPC.

use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// The parsed `<socket>.tcp.json` endpoint file, plus its raw text (for "never the token"
/// assertions).
pub struct Endpoint {
    pub addr: SocketAddr,
    pub token_file: PathBuf,
    pub raw: String,
}

pub fn read_endpoint(path: &Path) -> Option<Endpoint> {
    let raw = std::fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    let ip: std::net::IpAddr = v["address"].as_str()?.parse().ok()?;
    let port = u16::try_from(v["port"].as_u64()?).ok()?;
    Some(Endpoint {
        addr: SocketAddr::new(ip, port),
        token_file: PathBuf::from(v["token_file"].as_str()?),
        raw,
    })
}

/// Polls until the endpoint file exists and parses.
pub fn wait_for_endpoint(path: &Path, timeout: Duration) -> Endpoint {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(ep) = read_endpoint(path) {
            return ep;
        }
        assert!(
            Instant::now() < deadline,
            "endpoint file {} never appeared",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn read_token(path: &Path) -> String {
    std::fs::read_to_string(path)
        .expect("read token file")
        .trim_end()
        .to_string()
}

/// HMAC-SHA256 (RFC 2104), written here independently of the binary's own, so the tests check
/// the wire protocol rather than reuse the code under test.
pub fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(k.map(|b| b ^ 0x36));
    for p in parts {
        inner.update(p);
    }
    let mut outer = Sha256::new();
    outer.update(k.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn unhex32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

/// A client nonce unique to this call. Tests need uniqueness, not unpredictability.
fn test_nonce() -> [u8; 32] {
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut h = Sha256::new();
    h.update(std::process::id().to_le_bytes());
    h.update(COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    h.update(format!("{:?}", Instant::now()).as_bytes());
    h.finalize().into()
}

/// `auth` params answering `server_nonce` with `token`, proved for the daemon port `port` (the
/// port the client dialled), and the server proof to expect back.
pub fn auth_params(token: &str, port: u16, server_nonce: &[u8; 32]) -> (Value, [u8; 32]) {
    let client_nonce = test_nonce();
    let port = port.to_be_bytes();
    let proof = hmac_sha256(
        token.as_bytes(),
        &[b"lcg-tcp-client", &port, server_nonce, &client_nonce],
    );
    let server = hmac_sha256(
        token.as_bytes(),
        &[b"lcg-tcp-server", &port, &client_nonce, server_nonce],
    );
    (
        json!({"client_nonce": hex(&client_nonce), "proof": hex(&proof)}),
        server,
    )
}

pub struct TcpClient {
    reader: BufReader<TcpStream>,
    pub writer: TcpStream,
    /// The nonce from the server's `auth_challenge` greeting, read by [`TcpClient::connect`].
    pub server_nonce: [u8; 32],
    /// The port this client dialled; both handshake proofs are bound to it.
    pub port: u16,
}

impl TcpClient {
    /// Connects and reads the server's `auth_challenge` greeting.
    pub fn connect(addr: SocketAddr) -> std::io::Result<Self> {
        let stream = TcpStream::connect(addr)?;
        stream.set_read_timeout(Some(Duration::from_secs(60)))?;
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let greeting: Value = serde_json::from_str(line.trim()).map_err(|e| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, format!("greeting: {e}"))
        })?;
        assert_eq!(greeting["method"], "auth_challenge", "{greeting}");
        let server_nonce = greeting["params"]["server_nonce"]
            .as_str()
            .and_then(unhex32)
            .unwrap_or_else(|| panic!("greeting without a 32-byte server nonce: {greeting}"));
        Ok(Self {
            reader,
            writer: stream,
            server_nonce,
            port: addr.port(),
        })
    }

    pub fn send_raw(&mut self, bytes: &[u8]) {
        // A refused connection may already be closed by the server; that is the caller's to check.
        let _ = self.writer.write_all(bytes);
        let _ = self.writer.flush();
    }

    pub fn send(&mut self, id: u64, method: &str, params: Value) {
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send_raw(format!("{req}\n").as_bytes());
    }

    /// The next line, or `None` once the server has closed (EOF or a reset).
    pub fn read(&mut self) -> Option<Value> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(serde_json::from_str(line.trim()).expect("parse response line")),
        }
    }

    /// Every line until the server closes the connection.
    pub fn read_until_closed(&mut self) -> Vec<Value> {
        let mut out = Vec::new();
        while let Some(v) = self.read() {
            out.push(v);
        }
        out
    }

    pub fn call(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(id, method, params);
        self.read().expect("connection closed by server")
    }

    /// Answers the greeting with a proof made from `token`. On success the server's proof is
    /// checked, so every authenticated test also proves the server side of the handshake.
    pub fn authenticate(&mut self, id: u64, token: &str) -> Value {
        let (params, want_server) = auth_params(token, self.port, &self.server_nonce);
        let v = self.call(id, "auth", params);
        if v["result"]["authenticated"] == true {
            assert_eq!(
                v["result"]["server_proof"].as_str(),
                Some(hex(&want_server).as_str()),
                "server proof: {v}"
            );
        }
        v
    }

    /// Connects and authenticates, asserting success.
    pub fn authenticated(addr: SocketAddr, token: &str) -> Self {
        let mut c = Self::connect(addr).expect("connect to the TCP listener");
        let v = c.authenticate(0, token);
        assert_eq!(v["result"]["authenticated"], true, "{v}");
        c
    }
}

/// Waits until an authenticated `health_check` over TCP reports healthy.
pub fn wait_tcp_healthy(addr: SocketAddr, token: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(mut c) = TcpClient::connect(addr) {
            if c.authenticate(0, token)["result"]["authenticated"] == true {
                let v = c.call(1, "health_check", json!({}));
                if v.pointer("/result/healthy") == Some(&Value::Bool(true)) {
                    return;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("service not healthy over TCP in time");
}
