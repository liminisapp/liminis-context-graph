//! Helpers shared by the consolidated `it` integration-test binary (declared once in `it/main.rs`;
//! modules use `use crate::common;`). Not every module uses every helper.
#![allow(dead_code)]

/// The method names `handlers::handle()` dispatches, read from its `match req.method.as_str()`
/// arms (the arms are the only 8-space-indented `"name" =>` lines between the match and its
/// `Method not found` fallback). Depends on `health_check` staying the first arm and on
/// rustfmt's layout — it fails loudly, not silently, if either moves.
pub fn dispatched_methods() -> std::collections::BTreeSet<String> {
    let src = include_str!("../../../src/handlers.rs");
    let start = src
        .find("    match req.method.as_str() {\n        \"health_check\"")
        .expect("handle() dispatch match not found — update this helper if it moved");
    let end = start
        + src[start..]
            .find("Method not found")
            .expect("handle() fallback arm not found");
    src[start..end]
        .lines()
        .filter_map(|l| {
            let rest = l.strip_prefix("        \"")?;
            let (name, tail) = rest.split_once('"')?;
            tail.trim_start()
                .starts_with("=>")
                .then(|| name.to_string())
        })
        .collect()
}

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwapOption;
use lcg_core::{
    app_state::{AppState, OntologyDriftState},
    db::Db,
    dedup_adapter::PassthroughDedupAdapter,
    embedder::MockEmbedder,
    extractor::MockExtractor,
    handlers,
    ipc::IpcRequest,
    telemetry::{NoopSink, TelemetrySink},
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

/// An in-process service for contract/param tests: mock embedder (dim 4) and extractor, a WAL
/// root under the temp dir, and either an open database (`open = true`) or degraded mode.
pub struct Svc {
    pub dir: TempDir,
    pub state: Arc<AppState>,
}

pub fn svc(open: bool) -> Svc {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("test.db").to_str().unwrap().to_string();
    let db = if open {
        let db = Db::open(&db_path).unwrap();
        db.connect().unwrap().init_schema(4).unwrap();
        Some(Arc::new(db))
    } else {
        None
    };
    let wal_dir = dir.path().join("wal");
    std::fs::create_dir_all(&wal_dir).unwrap();
    let sink: Arc<dyn TelemetrySink> = Arc::new(NoopSink);
    let state = Arc::new(AppState {
        db: ArcSwapOption::from(db),
        degraded_reason: Arc::new(Mutex::new(if open {
            None
        } else {
            Some("test degraded".to_string())
        })),
        embedder: Arc::new(MockEmbedder::new(4)),
        extractor: Arc::new(MockExtractor),
        dedup: Arc::new(PassthroughDedupAdapter),
        write_lock: Arc::new(RwLock::new(())),
        sink,
        db_path,
        wal_root: Some(wal_dir),
        wal_max_events_per_file: 10_000,
        wal_max_bytes_per_file: 5 * 1024 * 1024,
        embedding_model: "bge-base-en-v1.5".to_string(),
        wal_writers: Arc::new(Mutex::new(HashMap::new())),
        active_writes: Arc::new(AtomicUsize::new(0)),
        rebuild_jobs: Arc::new(Mutex::new(HashMap::new())),
        ingest_jobs: Default::default(),
        workspace_root: Some(dir.path().to_path_buf()),
        indices_built: Arc::new(AtomicBool::new(false)),
        cancel_token: CancellationToken::new(),
        cancelled_chunks: Arc::new(AtomicUsize::new(0)),
        ontology: None,
        ontology_drift: Arc::new(Mutex::new(OntologyDriftState::default())),
        group_ontologies: Arc::new(Mutex::new(HashMap::new())),
        search_stages: Default::default(),
        chunk_inflight: Default::default(),
        embedding_cache: Arc::new(lcg_core::EmbeddingCache::new()),
    });
    Svc { dir, state }
}

/// Dispatch one request and return the serialized JSON-RPC response.
pub async fn call(s: &Svc, method: &str, params: Value) -> Value {
    let req = IpcRequest {
        jsonrpc: "2.0".to_string(),
        id: json!(1),
        method: method.to_string(),
        params,
    };
    serde_json::to_value(handlers::dispatch(req, Arc::clone(&s.state), None).await).unwrap()
}

// ── published-schema helpers (issue #937) ────────────────────────────────────────────────────

use lcg_core::contract::{self, Kind};

/// The committed schema of `kind` for `method`.
pub fn schema(kind: Kind, method: &str) -> Value {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contract")
        .join(contract::rel_path(kind, method));
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    serde_json::from_str(&text).unwrap()
}

/// All validation errors for `instance` against the committed schema, as `"<path>: <message>"`.
pub fn schema_errors(kind: Kind, method: &str, instance: &Value) -> Vec<String> {
    let s = schema(kind, method);
    let v = jsonschema::draft7::new(&s).expect("schema compiles");
    v.iter_errors(instance)
        .map(|e| format!("{}: {e}", e.instance_path()))
        .collect()
}

/// Asserts a real `instance` validates, naming the method, schema and offending paths if not.
pub fn assert_valid(kind: Kind, method: &str, instance: &Value) {
    let errs = schema_errors(kind, method, instance);
    assert!(
        errs.is_empty(),
        "{method} ({kind:?}) no longer validates against contract/{}:\n  {}\ninstance: {instance}",
        contract::rel_path(kind, method),
        errs.join("\n  ")
    );
}

/// Asserts a deliberately broken copy of a real instance is rejected.
pub fn assert_invalid(kind: Kind, method: &str, what: &str, instance: &Value) {
    assert!(
        !schema_errors(kind, method, instance).is_empty(),
        "{method} ({kind:?}): schema accepted an instance with {what}: {instance}"
    );
}

/// The `result` of a JSON-RPC response; panics with the response if it was an error.
pub fn result_of(resp: &Value) -> Value {
    resp.get("result")
        .unwrap_or_else(|| panic!("expected a result, got {resp}"))
        .clone()
}

/// Renames key `from` to `to` in the object at `ptr` (a JSON pointer).
pub fn rename_key(v: &mut Value, ptr: &str, from: &str, to: &str) {
    let obj = v
        .pointer_mut(ptr)
        .and_then(Value::as_object_mut)
        .unwrap_or_else(|| panic!("no object at {ptr}"));
    let val = obj
        .remove(from)
        .unwrap_or_else(|| panic!("no key {from} at {ptr}"));
    obj.insert(to.to_string(), val);
}

pub fn remove_key(v: &mut Value, ptr: &str, key: &str) {
    v.pointer_mut(ptr)
        .and_then(Value::as_object_mut)
        .unwrap_or_else(|| panic!("no object at {ptr}"))
        .remove(key)
        .unwrap_or_else(|| panic!("no key {key} at {ptr}"));
}

pub fn set(v: &mut Value, ptr: &str, new: Value) {
    *v.pointer_mut(ptr)
        .unwrap_or_else(|| panic!("no value at {ptr}")) = new;
}
