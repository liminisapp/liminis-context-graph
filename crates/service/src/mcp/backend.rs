//! `McpBackend`: the seam between the MCP tool surface (`crate::mcp::server`) and how a call
//! actually executes. `StandaloneBackend` routes in-process through `lcg_core::handlers::dispatch`
//! (FR-006 standalone mode); `crate::mcp::attached::AttachedBackend` forwards over a Unix
//! socket (FR-006 attached mode). The `rmcp::ServerHandler` in `server.rs` is written once,
//! generic over this trait.

use std::sync::Arc;

use lcg_core::{app_state::AppState, handlers, ipc::IpcRequest, IpcResponse};
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

/// Executes one `knowledge_*` (or `health_check`) call and returns the raw JSON-RPC response.
///
/// `progress` is `Some` when the caller attached an MCP progress token to a streaming method
/// (FR-007); implementations forward any bridged `{"type":"progress"}` events to it.
pub trait McpBackend: Send + Sync + 'static {
    fn call(
        &self,
        method: &str,
        params: Value,
        progress: Option<UnboundedSender<Value>>,
    ) -> impl std::future::Future<Output = IpcResponse> + Send;

    /// True for `AttachedBackend` (this process does not own the DB). Used by `server.rs` to
    /// decide whether `knowledge_close` is visible/callable per FR-005.
    fn is_attached(&self) -> bool;
}

/// Upper bound on how many times a result's size is multiplied in the MCP tool result: `rmcp`
/// emits it as structured content and again as a text copy, which is a JSON string and so
/// escapes every quote and backslash (measured: ~2.1x for typical results). 3 leaves headroom; a
/// pathological result that still passes it is caught by the MCP tool-result check.
pub const MCP_WIRE_FACTOR: usize = 3;

/// Why standalone MCP refuses `detach` (issue #1039).
pub const DETACH_NEEDS_SERVICE: &str = "detach: true needs a running socket service: this \
     standalone MCP process is the session and exits with it, so a detached job could not \
     outlive the client. Start the service (`liminis-context-graph`) and attach with --connect, \
     or drop `detach`.";

/// Standalone mode (FR-006): this process opened the `.lcg` database itself, exactly as the
/// socket service does. Calls route straight through the shared core dispatch — no new graph
/// logic, per the issue's explicit "core dispatch untouched" scope.
pub struct StandaloneBackend {
    pub state: Arc<AppState>,
}

impl StandaloneBackend {
    pub fn new(state: Arc<AppState>) -> Self {
        Self { state }
    }
}

impl McpBackend for StandaloneBackend {
    async fn call(
        &self,
        method: &str,
        params: Value,
        progress: Option<UnboundedSender<Value>>,
    ) -> IpcResponse {
        // A detached job lives in this process, and this process is the MCP session: it exits when
        // the client goes away, taking the job with it (issue #1039, ADR-1039). Refuse rather than
        // advertise a job that cannot outlive a disconnect.
        if method == "knowledge_process_batch" && params["detach"] == Value::Bool(true) {
            return IpcResponse::Err {
                jsonrpc: "2.0".to_string(),
                id: Value::Null,
                error: lcg_core::ipc::IpcError {
                    code: -32602,
                    message: DETACH_NEEDS_SERVICE.to_string(),
                    data: Some(serde_json::json!({"reason": "detach_needs_socket_service"})),
                },
            };
        }
        let req = IpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Value::Null,
            method: method.to_string(),
            params,
        };
        // `rmcp` repeats a structured result on the wire (structured content plus an escaped text
        // copy), so the IPC-level ceiling is divided by `MCP_WIRE_FACTOR`: a pageable read is then cut at an item
        // boundary before the tool result as a whole could pass `LCG_RESPONSE_MAX_BYTES`.
        lcg_core::response_limits::with_ceiling_divisor(
            MCP_WIRE_FACTOR,
            handlers::dispatch(req, Arc::clone(&self.state), progress),
        )
        .await
    }

    fn is_attached(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detach_message_names_the_remedy() {
        assert!(DETACH_NEEDS_SERVICE.contains("--connect"));
    }
}
