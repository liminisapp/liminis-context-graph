//! End-to-end (real binary, slow stub extractor): a detached `knowledge_process_batch` survives
//! the disconnect of the connection that started it (issue #1039, ADR-1039), while a connected
//! batch is still cancelled by a disconnect (ADR-0861). The job is read back from a new connection.

#![cfg(unix)]

use crate::common;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::TempDir;

use common::{
    binary_path, spawn_stub_embedder, spawn_stub_extractor, ChildGuard, ExtractionFixture,
};

const EXTRACT_DELAY_MS: u64 = 800;

struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl Client {
    fn open(path: &Path) -> std::io::Result<Self> {
        let stream = UnixStream::connect(path)?;
        stream.set_read_timeout(Some(Duration::from_secs(60)))?;
        Ok(Self {
            reader: BufReader::new(stream.try_clone()?),
            writer: stream,
        })
    }

    fn send(&mut self, id: u64, method: &str, params: Value) {
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(self.writer, "{req}").unwrap();
        self.writer.flush().unwrap();
    }

    fn read(&mut self) -> Value {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).expect("read line");
        assert!(n > 0, "connection closed by server");
        serde_json::from_str(&line).unwrap()
    }

    fn call(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(id, method, params);
        self.read()
    }
}

fn wait_healthy(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        if let Ok(mut c) = Client::open(path) {
            let v = c.call(1, "health_check", json!({}));
            if v.pointer("/result/healthy") == Some(&Value::Bool(true)) {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!("service not healthy in time");
}

fn items() -> Vec<Value> {
    (0..2)
        .map(|i| {
            json!({"kind": "chunk", "params": {
                "chunk_text": format!("SLOW_MARKER note {i}"),
                "chunk_id": format!("c{i}"), "source_file": format!("doc{i}.md"),
                "reference_time": "2026-08-04T00:00:00Z",
            }})
        })
        .collect()
}

#[test]
fn detached_batch_survives_a_disconnect_and_is_read_from_a_new_connection() {
    let (extractor_port, cfg) = spawn_stub_extractor();
    {
        let mut c = cfg.lock().unwrap();
        c.delay_ms = EXTRACT_DELAY_MS;
        c.extraction.insert(
            "SLOW_MARKER".to_string(),
            ExtractionFixture {
                entities: vec![("Alice".into(), "Person".into(), "A person".into())],
                edges: vec![],
            },
        );
    }
    let dir = TempDir::new().unwrap();
    let socket = dir.path().join("service.sock");
    let mut cmd = Command::new(binary_path());
    cmd.env("LCG_DB_PATH", dir.path().join("test.db"))
        .env("LCG_SOCKET_PATH", &socket)
        .env("LCG_WAL_DIR", dir.path().join("wal"))
        .env("LCG_SHUTDOWN_TIMEOUT_MS", "2000")
        .args([
            "--embedder-http",
            &format!("http://127.0.0.1:{}/v1/embeddings", spawn_stub_embedder()),
        ])
        .args([
            "--extractor-http",
            &format!("http://127.0.0.1:{extractor_port}/v1/chat/completions"),
        ]);
    let _child = ChildGuard::spawn(cmd);
    wait_healthy(&socket);

    // Start the job and drop the connection straight after the reply.
    let job_id = {
        let mut c = Client::open(&socket).unwrap();
        let v = c.call(
            2,
            "knowledge_process_batch",
            json!({"detach": true, "items": items(), "extraction_concurrency": 1}),
        );
        assert_eq!(v["result"]["total"], 2, "{v}");
        v["result"]["job_id"].as_str().expect("job_id").to_string()
    };

    // A new connection reads it, and sees health `busy` / `ingesting` while it runs.
    let mut c = Client::open(&socket).unwrap();
    let h = c.call(3, "health_check", json!({}));
    assert_eq!(h["result"]["activity"], "ingesting", "{h}");
    assert_eq!(h["result"]["job_id"], job_id.as_str(), "{h}");

    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        let v = c.call(4, "knowledge_job_status", json!({"job_id": job_id}));
        let r = v["result"].clone();
        if r["state"] != "running" {
            break r;
        }
        assert!(Instant::now() < deadline, "job did not finish: {v}");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(status["state"], "completed", "{status}");
    assert_eq!(status["success"], true, "{status}");
    assert_eq!(status["counts"]["ok"], 2, "{status}");

    let st = c.call(5, "knowledge_status", json!({}));
    assert_eq!(st["result"]["episode_count"], 2, "{st}");
    assert!(st["result"].get("activity").is_none(), "{st}");
}
