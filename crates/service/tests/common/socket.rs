//! The JSON-RPC client over the service's platform transport (a Unix domain socket, or a named
//! pipe on Windows), shared by the standalone tests that include it by path.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use serde_json::{json, Value};

/// One client connection, as a reader/writer pair over the platform's stream type. Reads run on
/// a dedicated background thread that pushes lines into an `mpsc::channel` (the same pattern
/// `McpClient` in `common/mod.rs` uses for stdio), so every `call()` has a hard timeout on both
/// platforms rather than relying on the OS's broken-pipe behavior for a hard process abort — the
/// only failure mode the #561 crash investigation actually observed, not a guarantee against a
/// wedge/hang (FR-006).
///
/// The reader only reads on request (see `read_requests`), and only after the request has been
/// written and flushed. That keeps the send path bounded too: at most one operation is ever in
/// flight on the pipe, so a write can never queue behind a pending read (issue #598, Windows).
///
/// Each `call` waits at most 30s on both platforms. A call that times out poisons the connection
/// (its read is still posted, so a later write could block behind it): every later `call` fails
/// immediately with a "poisoned" error, and the caller must open a fresh `Connection`.
pub struct Connection {
    writer: Box<dyn Write>,
    lines: Receiver<std::io::Result<String>>,
    /// Asks the reader thread for exactly one line. Sent only AFTER a request has been written and
    /// flushed, so no read is ever in flight before a write. On Windows the pipe is a synchronous
    /// file object and the I/O manager serializes operations against it, so a read left pending
    /// between calls blocks the next write forever (the #598 hang).
    read_requests: std::sync::mpsc::Sender<()>,
    /// Set when a `call` times out. That call's read is still posted, so any later write on this
    /// connection would block behind it; refuse instead of wedging. Callers must open a fresh
    /// `Connection` after a timeout.
    poisoned: bool,
}

impl Connection {
    #[cfg(unix)]
    pub fn open(socket_path: &Path) -> std::io::Result<Self> {
        let stream = std::os::unix::net::UnixStream::connect(socket_path)?;
        let read_half = stream.try_clone()?;
        Ok(Self::from_parts(Box::new(read_half), Box::new(stream)))
    }

    /// A named pipe opens like a file; the name comes from the discovery file, exactly as a
    /// Python or Node client would find it.
    #[cfg(windows)]
    pub fn open(socket_path: &Path) -> std::io::Result<Self> {
        let endpoint = std::fs::read_to_string(socket_path.with_extension("endpoint"))?;
        let pipe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(endpoint.trim())?;
        let read_half = pipe.try_clone()?;
        Ok(Self::from_parts(Box::new(read_half), Box::new(pipe)))
    }

    pub fn from_parts(read_half: Box<dyn Read + Send>, writer: Box<dyn Write>) -> Self {
        let (tx, rx) = mpsc::channel();
        let (req_tx, req_rx) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(read_half);
            loop {
                // Park here, not on the pipe. A read posted before the caller has written would sit
                // pending on the shared synchronous file object and deadlock that write (Windows).
                if req_rx.recv().is_err() {
                    break;
                }
                let mut line = String::new();
                let result = match reader.read_line(&mut line) {
                    Ok(0) => Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "connection closed by peer",
                    )),
                    Ok(_) => Ok(line),
                    Err(e) => Err(e),
                };
                let is_err = result.is_err();
                if tx.send(result).is_err() || is_err {
                    break;
                }
            }
        });
        Self {
            writer,
            lines: rx,
            read_requests: req_tx,
            poisoned: false,
        }
    }

    /// Sends a request and waits up to 30s (matching the read timeout the Unix branch used to
    /// set directly on the socket) for a matching line. Returns `Err` — rather than panicking —
    /// on a write failure, a closed connection, a timeout, or unparseable JSON, so callers can
    /// report which stage failed and inspect the child process's state (see `call_checked`).
    pub fn call(&mut self, id: u64, method: &str, params: Value) -> Result<Value, String> {
        self.call_with_timeout(id, method, params, Duration::from_secs(30))
    }

    pub fn call_with_timeout(
        &mut self,
        id: u64,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        if self.poisoned {
            return Err(format!(
                "connection poisoned by an earlier timeout; cannot send {method}"
            ));
        }
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(self.writer, "{request}").map_err(|e| format!("write request: {e}"))?;
        self.writer
            .flush()
            .map_err(|e| format!("flush request: {e}"))?;
        // ORDER IS LOAD-BEARING: ask for the line only after the write has flushed. Sending this
        // token earlier lets the reader post its read first, and on Windows that pending read
        // blocks the write forever -- the #598 deadlock, rebuilt with extra machinery.
        self.read_requests
            .send(())
            .map_err(|e| format!("reader thread gone: {e}"))?;
        match self.lines.recv_timeout(timeout) {
            Ok(Ok(line)) => serde_json::from_str(&line)
                .map_err(|e| format!("bad response {line:?} to {method}: {e}")),
            Ok(Err(e)) => Err(format!("connection closed while awaiting {method}: {e}")),
            Err(e) => {
                // The read for this call is still posted; a later write would block behind it.
                self.poisoned = true;
                Err(format!("timed out waiting for {method} response: {e}"))
            }
        }
    }
}
