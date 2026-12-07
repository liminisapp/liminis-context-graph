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

pub struct TcpClient {
    reader: BufReader<TcpStream>,
    pub writer: TcpStream,
}

impl TcpClient {
    pub fn connect(addr: SocketAddr) -> std::io::Result<Self> {
        let stream = TcpStream::connect(addr)?;
        stream.set_read_timeout(Some(Duration::from_secs(60)))?;
        Ok(Self {
            reader: BufReader::new(stream.try_clone()?),
            writer: stream,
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

    /// Connects and authenticates, asserting success.
    pub fn authenticated(addr: SocketAddr, token: &str) -> Self {
        let mut c = Self::connect(addr).expect("connect to the TCP listener");
        let v = c.call(0, "auth", json!({"token": token}));
        assert_eq!(v["result"]["authenticated"], true, "{v}");
        c
    }
}

/// Waits until an authenticated `health_check` over TCP reports healthy.
pub fn wait_tcp_healthy(addr: SocketAddr, token: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(mut c) = TcpClient::connect(addr) {
            if c.call(0, "auth", json!({"token": token}))["result"]["authenticated"] == true {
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
