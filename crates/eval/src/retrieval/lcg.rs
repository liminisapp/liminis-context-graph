//! LCG driver (FR-004, FR-005): spawns the shipped `liminis-context-graph` service in a temp
//! workspace, speaks newline-delimited JSON-RPC 2.0 over its Unix socket, ingests the fixture and
//! exposes the three LCG configurations as [`Retriever`]s.
//!
//! The service route (not an in-process `AppState`) is deliberate — see ADR-0754: it measures the
//! shipped IPC surface and does not duplicate the service's startup wiring.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::sync::Mutex;

/// The LCG service is driven over its Unix socket. On Windows the service listens on a named pipe
/// instead, which this driver does not speak yet, so `connect` refuses there. The placeholder type
/// keeps the rest of the driver (and its transport-agnostic tests) compiling on every platform.
#[cfg(not(unix))]
type UnixStream = tokio::io::DuplexStream;

use super::fixture::Fixture;
use super::mapping::{
    chunk_markdown, edge_groups, edge_producers, entity_groups, map_edges, map_entities, map_hits,
    map_passages, tally_legs,
};
use super::{RankedResult, Retriever};

/// Group every eval episode is written to and read from.
pub const EVAL_GROUP: &str = "retrieval-eval";

/// One JSON-RPC call. Trait-ified so tests use a canned responder.
pub trait RpcTransport: Send + Sync {
    fn call<'a>(&'a self, method: &'a str, params: Value) -> BoxFuture<'a, Result<Value, String>>;
}

/// Newline-delimited JSON-RPC over a Unix socket. Calls are serialized on one connection.
pub struct UdsClient {
    conn: Mutex<BufReader<UnixStream>>,
    next_id: AtomicU64,
    timeout: Duration,
}

/// Per-request ceiling. Generous because `knowledge_process_chunk` makes extraction-LLM calls and
/// `knowledge_build_indices` can be slow, but finite so a hung service fails the run instead of
/// stalling it forever.
pub const RPC_TIMEOUT: Duration = Duration::from_secs(900);

/// How many calls the service's own sidecar connection pools (`--extractor-uds`,
/// `--embedder-uds`) serve at once (`UDS_POOL_SIZE`, ADR-0039/0042). Beyond this, an ingest call
/// queues inside the service.
pub const SERVICE_SIDECAR_POOL: usize = 4;

/// The per-call timeout for a pool of `size` connections (#900). A call's clock also counts the
/// time it queues inside the service (sidecar pools, the Phase C write lock), so with `size`
/// calls in flight over [`SERVICE_SIDECAR_POOL`] slots a call can legitimately wait behind
/// `ceil(size / SERVICE_SIDECAR_POOL) - 1` others. Scales [`RPC_TIMEOUT`] by that factor so a run
/// that finishes at N = 1 cannot fail only because it was run at N = 12. One connection keeps the
/// plain [`RPC_TIMEOUT`].
pub fn pool_call_timeout(size: usize) -> Duration {
    let rounds = size.max(1).div_ceil(SERVICE_SIDECAR_POOL).max(1) as u32;
    RPC_TIMEOUT * rounds
}

impl UdsClient {
    #[cfg(not(unix))]
    pub async fn connect(path: &Path) -> Result<Self, String> {
        Err(format!(
            "lcg-eval retrieval drives the service over a Unix socket, which is not supported on \
             this platform (cannot connect to {})",
            path.display()
        ))
    }

    #[cfg(unix)]
    pub async fn connect(path: &Path) -> Result<Self, String> {
        let s = UnixStream::connect(path)
            .await
            .map_err(|e| format!("cannot connect to {}: {e}", path.display()))?;
        Ok(Self {
            conn: Mutex::new(BufReader::new(s)),
            next_id: AtomicU64::new(1),
            timeout: RPC_TIMEOUT,
        })
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    async fn exchange(&self, method: &str, params: Value) -> Result<Value, String> {
        {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let mut line = serde_json::to_string(
                &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
            )
            .map_err(|e| e.to_string())?;
            line.push('\n');
            let mut conn = self.conn.lock().await;
            conn.get_mut()
                .write_all(line.as_bytes())
                .await
                .map_err(|e| format!("{method}: write failed: {e}"))?;
            loop {
                let mut resp = String::new();
                let n = conn
                    .read_line(&mut resp)
                    .await
                    .map_err(|e| format!("{method}: read failed: {e}"))?;
                if n == 0 {
                    return Err(format!("{method}: service closed the connection"));
                }
                let v: Value = serde_json::from_str(resp.trim())
                    .map_err(|e| format!("{method}: response not JSON: {e}"))?;
                // Skip streamed progress lines; the terminal line carries our id.
                if v["type"] == "progress" || v["id"] != json!(id) {
                    continue;
                }
                if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
                    return Err(format!(
                        "{method}: {}",
                        err["message"].as_str().unwrap_or("service error")
                    ));
                }
                return Ok(v["result"].clone());
            }
        }
    }
}

impl RpcTransport for UdsClient {
    fn call<'a>(&'a self, method: &'a str, params: Value) -> BoxFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            tokio::time::timeout(self.timeout, self.exchange(method, params))
                .await
                .unwrap_or_else(|_| {
                    Err(format!(
                        "{method}: no response from the service within {}s",
                        self.timeout.as_secs_f64()
                    ))
                })
        })
    }
}

/// A pool of up to `size` Unix-socket connections to one service, for `--ingest-concurrency`
/// (#900). The service reads and dispatches one request at a time per connection, so a single
/// socket cannot carry more than one call in flight; N calls in flight need N connections.
///
/// A connection goes back to the idle list only after an `Ok` call. A failed call, or one whose
/// future is dropped mid-flight (a sibling chunk failed), may leave a partial write or an unread
/// response on its socket, so that connection is dropped rather than reused.
pub struct UdsPool {
    path: PathBuf,
    permits: tokio::sync::Semaphore,
    idle: std::sync::Mutex<Vec<UdsClient>>,
    timeout: Duration,
}

impl UdsPool {
    pub fn new(path: &Path, size: usize) -> Self {
        Self {
            path: path.to_path_buf(),
            permits: tokio::sync::Semaphore::new(size.max(1)),
            idle: std::sync::Mutex::new(Vec::new()),
            timeout: pool_call_timeout(size),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The per-call timeout each pooled call runs under.
    pub fn call_timeout(&self) -> Duration {
        self.timeout
    }

    /// Connections currently parked for reuse.
    pub fn idle_connections(&self) -> usize {
        self.idle.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

impl RpcTransport for UdsPool {
    fn call<'a>(&'a self, method: &'a str, params: Value) -> BoxFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            let _permit = self
                .permits
                .acquire()
                .await
                .map_err(|e| format!("{method}: connection pool closed: {e}"))?;
            let parked = self.idle.lock().unwrap_or_else(|e| e.into_inner()).pop();
            let client = match parked {
                Some(c) => c,
                None => UdsClient::connect(&self.path)
                    .await?
                    .with_timeout(self.timeout),
            };
            let r = client.call(method, params).await;
            if r.is_ok() {
                self.idle
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(client);
            }
            r
        })
    }
}

/// How the service is told which embedder/extractor to use.
#[derive(Debug, Clone, Default)]
pub struct ServiceOpts {
    pub bin: PathBuf,
    pub embedder_http: Option<String>,
    pub embedder_uds: Option<String>,
    pub extractor_http: Option<String>,
    pub extractor_uds: Option<String>,
    /// `LCG_REPLAY_LLM` cassette: free, reproducible extraction (ADR-0044).
    pub replay_cassette: Option<String>,
    /// `LCG_RECORD_LLM` cassette to write during this run's ingest.
    pub record_cassette: Option<String>,
    /// `LCG_EMBEDDING_PROFILE` for the spawned service (#790); `None` leaves the service default.
    pub embedding_profile: Option<String>,
    /// Reranker endpoint for the spawned service (#796); `None` lets the service default to the
    /// embedder's sidecar.
    pub reranker_http: Option<String>,
    pub reranker_uds: Option<String>,
    /// Query-expansion LLM endpoint for the spawned service (#796); `None` lets the service use
    /// `LCG_EXPANSION_URL`, else the sidecar.
    pub expander_http: Option<String>,
    pub expander_uds: Option<String>,
    /// `--ontology` (#821): staged into the workspace as `.lcg/ontology.yaml` in `ontology_mode`
    /// before the service starts; `ontology_hash` is what the staged file must hash to.
    pub ontology_file: Option<PathBuf>,
    pub ontology_mode: Option<lcg_core::OntologyMode>,
    pub ontology_hash: Option<String>,
    /// An existing workspace to run on (`graph-qa`): it is **copied** into the temp workspace and
    /// the service runs on the copy, so the original is never opened, migrated or checkpointed.
    pub seed_workspace: Option<PathBuf>,
    /// The ontology hash the service must report for [`EVAL_GROUP`] once it is ready (#881).
    /// `Some` makes [`spawn_service`] fail — before any ingest — when the service has no ontology,
    /// a different one, or cannot say; `None` (free-form runs) only records what it reports.
    pub expect_ontology_hash: Option<String>,
}

/// The ontology a running service reports for [`EVAL_GROUP`] (`knowledge_get_ontology`, #881).
/// This — not the file the harness staged — is what reports, cassette sidecars and kept-workspace
/// manifests must state, because it is what extraction actually used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceOntology {
    /// `ontology_hash`; `"none"` for a service with no ontology (free-form extraction).
    pub hash: String,
    /// The service's ontology mode; `None` when it has no ontology.
    pub mode: Option<String>,
}

impl ServiceOntology {
    pub fn free_form() -> Self {
        Self {
            hash: "none".to_string(),
            mode: None,
        }
    }

    pub fn is_free_form(&self) -> bool {
        self.hash == "none"
    }
}

/// Mock and hash embedders produce meaningless vectors, so a real embedder must be named
/// explicitly. (`LCG_EMBEDDING_URL` in the environment counts as explicit.)
pub fn validate_embedder(o: &ServiceOpts, env_url: Option<&str>) -> Result<(), String> {
    if o.embedder_http.is_some() && o.embedder_uds.is_some() {
        return Err("--embedder-http and --embedder-uds are mutually exclusive".into());
    }
    if o.embedder_http.is_none() && o.embedder_uds.is_none() && env_url.is_none_or(str::is_empty) {
        return Err(
            "no real embedder configured: pass --embedder-http/--embedder-uds (or set \
             LCG_EMBEDDING_URL). Mock and hash embedders give meaningless retrieval numbers, so \
             the retrieval eval refuses to run without one."
                .into(),
        );
    }
    Ok(())
}

pub fn service_args(o: &ServiceOpts) -> Vec<String> {
    let mut a = Vec::new();
    for (flag, v) in [
        ("--embedder-http", &o.embedder_http),
        ("--embedder-uds", &o.embedder_uds),
        ("--extractor-http", &o.extractor_http),
        ("--extractor-uds", &o.extractor_uds),
        ("--reranker-http", &o.reranker_http),
        ("--reranker-uds", &o.reranker_uds),
        ("--expander-http", &o.expander_http),
        ("--expander-uds", &o.expander_uds),
    ] {
        if let Some(v) = v {
            a.push(flag.to_string());
            a.push(v.clone());
        }
    }
    a
}

/// A running service. Dropping it kills the child (`kill_on_drop`) and removes the workspace.
pub struct ServiceGuard {
    pub client: Arc<UdsClient>,
    _child: tokio::process::Child,
    _workspace: tempfile::TempDir,
    pub version: String,
    /// What the service reports as its ontology for [`EVAL_GROUP`], read right after startup.
    pub ontology: ServiceOntology,
    /// What the service's `knowledge_status` said it embeds with (FR-005); not read from the
    /// socket path or URL.
    pub embedder: EmbedderIdentity,
}

/// The embedder identity a service reports in `knowledge_status`: `embedding_model` and
/// `embedding_dim`, plus the effective instruction profile. `model` is `None` when the service
/// does not report one (an older build, or an embedder that does not name itself).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmbedderIdentity {
    pub model: Option<String>,
    pub dim: Option<i64>,
    pub profile: Option<String>,
}

impl EmbedderIdentity {
    pub fn from_status(status: &Value) -> Self {
        let model = status["embedding_model"]
            .as_str()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_string);
        Self {
            model,
            dim: status["embedding_dim"].as_i64(),
            profile: status["embedding_instructions"]["profile"]
                .as_str()
                .map(str::to_string),
        }
    }
}

/// How long a kept run waits for the service to exit after `knowledge_close`.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(60);

impl ServiceGuard {
    /// The (temporary) workspace the service runs in.
    pub fn workspace_path(&self) -> &Path {
        self._workspace.path()
    }

    /// The transport to ingest through at `concurrency` calls in flight (#900). One is the
    /// guard's own single connection, exactly as before; more is a [`UdsPool`] of that size.
    /// Retrievers keep using [`Self::client`], so queries stay serialised.
    pub fn ingest_transport(&self, concurrency: usize) -> Arc<dyn RpcTransport> {
        if concurrency <= 1 {
            return self.client.clone();
        }
        // The same constant the spawn path binds, so the pool cannot drift from the guard's client.
        let sock = self._workspace.path().join(super::workspace::SOCKET_FILE);
        Arc::new(UdsPool::new(&sock, concurrency))
    }

    /// The transport for the ordered ingest path (#1006): one connection (batches are sent one
    /// after another) whose timeout covers a whole batch of `batch_size` items.
    pub fn ordered_transport(&self, batch_size: usize) -> Arc<dyn RpcTransport> {
        let sock = self._workspace.path().join(super::workspace::SOCKET_FILE);
        Arc::new(UdsPool::new(&sock, 1).with_timeout(ordered_batch_timeout(batch_size)))
    }

    /// Asks the service to shut down (`knowledge_close`) and waits up to [`SHUTDOWN_GRACE`] for it
    /// to exit, so lbug and the WAL are flushed and a commit in progress finishes instead of being
    /// torn by `kill_on_drop`'s SIGKILL. For the error path (#900): after an ingest fails with
    /// chunk calls abandoned in flight, call this before dropping the guard. A service that does
    /// not exit in time is killed with a warning. Best effort: never fails.
    pub async fn stop_gracefully(&mut self) {
        let _ = tokio::time::timeout(
            Duration::from_secs(30),
            self.client.call("knowledge_close", json!({})),
        )
        .await;
        match tokio::time::timeout(SHUTDOWN_GRACE, self._child.wait()).await {
            Ok(Ok(_)) => {}
            _ => {
                eprintln!(
                    "lcg-eval: WARNING: the service did not exit within {}s of knowledge_close; \
                     killing it",
                    SHUTDOWN_GRACE.as_secs()
                );
                let _ = self._child.kill().await;
            }
        }
    }

    /// Shuts the service down gracefully (`knowledge_close`, then waits for it to exit so lbug and
    /// the WAL are flushed), then moves the workspace to `dest` (#821 FR-006). A service that does
    /// not exit within [`SHUTDOWN_GRACE`] is killed with a warning; the workspace is kept anyway.
    pub async fn shutdown_and_keep(self, dest: &Path) -> Result<(), String> {
        let ServiceGuard {
            client,
            _child: mut child,
            _workspace: ws,
            ..
        } = self;
        // The service replies, then shuts down; a closed connection is also fine here.
        let _ = tokio::time::timeout(
            Duration::from_secs(30),
            client.call("knowledge_close", json!({})),
        )
        .await;
        drop(client);
        match tokio::time::timeout(SHUTDOWN_GRACE, child.wait()).await {
            Ok(Ok(_)) => {}
            _ => {
                eprintln!(
                    "lcg-eval: WARNING: the service did not exit within {}s of knowledge_close; \
                     killing it — the kept workspace may need WAL replay when reopened",
                    SHUTDOWN_GRACE.as_secs()
                );
                let _ = child.kill().await;
            }
        }
        let src = ws.keep();
        super::workspace::persist_workspace(&src, dest)
    }
}

/// Version string of the service binary (`--version`), for the reproduction block.
pub async fn service_version(bin: &Path) -> String {
    match tokio::process::Command::new(bin)
        .arg("--version")
        .output()
        .await
    {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => "unknown".to_string(),
    }
}

/// Last few lines of the service's captured stderr, for startup-failure messages.
fn stderr_tail(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return "(no stderr output)".into();
    }
    lines[lines.len().saturating_sub(5)..].join(" | ")
}

/// Checks that the instruction profile the eval asked for is the one the service reports in
/// `knowledge_status.embedding_instructions.profile` (#790). Without this, a run such as
/// `--embedding-profile none,embedder` against a non-advertising embedder would silently measure
/// profile `none` twice and label one of the rows `embedder`.
pub fn verify_embedding_profile(requested: Option<&str>, status: &Value) -> Result<(), String> {
    let Some(requested) = requested else {
        return Ok(());
    };
    let effective = status["embedding_instructions"]["profile"].as_str();
    if effective == Some(requested.trim()) {
        return Ok(());
    }
    Err(format!(
        "requested embedding profile '{requested}' is not in effect: the service reports {} \
         (an `embedder` profile falls back to `none` when the embedder advertises no \
         `instruction_roles`; an older service build does not report `embedding_instructions` at \
         all). Refusing to label this run '{requested}'.",
        effective.map_or("no profile".to_string(), |e| format!("'{e}'"))
    ))
}

/// Reads the ontology the service reports for [`EVAL_GROUP`] from a `knowledge_get_ontology`
/// response (#881) and, when `expected` is given, checks it is that one.
///
/// With an expectation every divergence is an error naming both sides: the service has no
/// ontology, reports a different hash, or (an older build) reports no `ontology_hash` at all.
/// Without one this never fails — a free-form run just records what the service says.
pub fn verify_ontology(expected: Option<&str>, view: &Value) -> Result<ServiceOntology, String> {
    let has = view["has_ontology"].as_bool().unwrap_or(false);
    let hash = view["ontology_hash"].as_str();
    let Some(expected) = expected else {
        return Ok(match (has, hash) {
            (true, Some(h)) => ServiceOntology {
                hash: h.to_string(),
                mode: view["mode"].as_str().map(str::to_string),
            },
            _ => ServiceOntology::free_form(),
        });
    };
    if !has {
        return Err(format!(
            "ontology verification failed: the service has no ontology (free-form extraction), \
             but this run staged one with hash {expected}. The service finds its ontology through \
             LIMINIS_WORKSPACE_ROOT/.lcg/ontology.yaml. Refusing to run a free-form extraction \
             labelled as an ontology run."
        ));
    }
    let Some(actual) = hash else {
        return Err(format!(
            "ontology verification failed: the service does not report an ontology hash \
             (expected {expected}); it is an older build — rebuild it (`cargo build --release -p \
             lcg-service`) or pass a current --service-bin"
        ));
    };
    if actual != expected {
        return Err(format!(
            "ontology verification failed: the service loaded ontology hash {actual}, but this \
             run staged hash {expected}"
        ));
    }
    Ok(ServiceOntology {
        hash: actual.to_string(),
        mode: view["mode"].as_str().map(str::to_string),
    })
}

/// Queries `knowledge_get_ontology` for [`EVAL_GROUP`] and applies [`verify_ontology`]. With an
/// expectation, a failed call is an error naming this step; without one it degrades to free-form
/// so an older service never fails a run that asked for no ontology.
pub async fn read_service_ontology(
    t: &dyn RpcTransport,
    expected: Option<&str>,
) -> Result<ServiceOntology, String> {
    match t
        .call("knowledge_get_ontology", json!({"group_id": EVAL_GROUP}))
        .await
    {
        Ok(view) => verify_ontology(expected, &view),
        Err(e) if expected.is_some() => Err(format!(
            "ontology verification failed: knowledge_get_ontology: {e}"
        )),
        Err(_) => Ok(ServiceOntology::free_form()),
    }
}

/// Pins the child's instruction config to the requested profile (#790). The child inherits the
/// parent's environment, so a stray `LCG_EMBEDDING_QUERY_PREFIX` / `LCG_EMBEDDING_DOCUMENT_PREFIX`
/// would silently override the profile's prefixes on that side while the service still reports
/// the requested profile name — a mislabeled row. Both overrides are therefore removed whenever
/// a profile is requested; with none requested the child keeps the operator's environment.
fn embedding_profile_env(profile: Option<&str>) -> Vec<(&'static str, Option<String>)> {
    match profile {
        Some(p) => vec![
            ("LCG_EMBEDDING_PROFILE", Some(p.to_string())),
            ("LCG_EMBEDDING_QUERY_PREFIX", None),
            ("LCG_EMBEDDING_DOCUMENT_PREFIX", None),
        ],
        None => Vec::new(),
    }
}

/// Points the child at the eval workspace for ontology discovery (#881). The service finds its
/// ontology (and corrections store) only through `LIMINIS_WORKSPACE_ROOT`, read once at startup:
/// unset it starts free-form even with `.lcg/ontology.yaml` staged, and an inherited value would
/// load an unrelated workspace's ontology. So it is always set, overriding the operator's.
fn apply_workspace_root_env(cmd: &mut tokio::process::Command, ws: &Path) {
    cmd.env("LIMINIS_WORKSPACE_ROOT", ws);
}

/// Every environment variable `spawn_service` sets (`Some`) or removes (`None`) on the child, in
/// application order. The single definition of the child's environment edits: `spawn_service`
/// applies it to the `Command`, and [`effective_service_env`] applies it to a map for the report's
/// `inputs.service_env` digest, so the digest cannot drift from what actually runs.
pub fn service_env_overrides(o: &ServiceOpts) -> Vec<(&'static str, Option<String>)> {
    let mut v: Vec<(&'static str, Option<String>)> = Vec::new();
    if let Some(p) = &o.replay_cassette {
        v.push(("LCG_REPLAY_LLM", Some(p.clone())));
    }
    if let Some(p) = &o.record_cassette {
        v.push(("LCG_RECORD_LLM", Some(p.clone())));
    }
    v.extend(embedding_profile_env(o.embedding_profile.as_deref()));
    // `lcg-passages` measures the shipped default (#806): an operator's passage-search overrides
    // must not leak into the child and silently change what it measures.
    // The DB, WAL and socket must live in this workspace (#821): an operator's overrides would put
    // the DB outside a kept workspace, or point the eval at another service.
    // The service also reads the legacy `GRAPHITI_*` names as fallbacks (`lcg_env_var`).
    for k in [
        "LCG_PASSAGE_SEARCH_MODE",
        "LCG_PASSAGE_BELIEF_AWARE",
        "LCG_SEARCH_MIN_SCORE",
        "LCG_DB_PATH",
        "LCG_WAL_DIR",
        "LCG_SOCKET_PATH",
        "GRAPHITI_DB_PATH",
        "GRAPHITI_WAL_DIR",
        "GRAPHITI_SOCKET_PATH",
    ] {
        v.push((k, None));
    }
    v
}

/// The child's environment after [`service_env_overrides`], given the `inherited` environment.
pub fn effective_service_env<I>(o: &ServiceOpts, inherited: I) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (String, String)>,
{
    let mut env: BTreeMap<String, String> = inherited.into_iter().collect();
    for (k, v) in service_env_overrides(o) {
        match v {
            Some(v) => {
                env.insert(k.to_string(), v);
            }
            None => {
                env.remove(k);
            }
        }
    }
    env
}

pub async fn spawn_service(o: &ServiceOpts) -> Result<ServiceGuard, String> {
    validate_embedder(o, std::env::var("LCG_EMBEDDING_URL").ok().as_deref())?;
    let ws = tempfile::tempdir().map_err(|e| format!("cannot create workspace: {e}"))?;
    if let Some(seed) = &o.seed_workspace {
        super::workspace::copy_workspace(seed, ws.path()).map_err(|e| {
            format!(
                "cannot copy the workspace {} to run on: {e}",
                seed.display()
            )
        })?;
    }
    if let (Some(f), Some(m), Some(h)) = (&o.ontology_file, &o.ontology_mode, &o.ontology_hash) {
        super::workspace::stage_ontology(f, m, ws.path(), h)?;
    }
    // Keep the service's stderr so a startup failure can be reported with its real cause.
    let stderr_path = ws.path().join("service.stderr.log");
    let stderr_file = std::fs::File::create(&stderr_path)
        .map_err(|e| format!("cannot create stderr log: {e}"))?;
    let mut cmd = tokio::process::Command::new(&o.bin);
    cmd.args(service_args(o))
        .current_dir(ws.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(stderr_file)
        .kill_on_drop(true);
    for (k, v) in service_env_overrides(o) {
        match v {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
    apply_workspace_root_env(&mut cmd, ws.path());
    let mut child = cmd.spawn().map_err(|e| {
        format!(
            "cannot start service '{}': {e} (pass --service-bin, or build with `cargo build --release -p lcg-service`)",
            o.bin.display()
        )
    })?;
    let sock = ws.path().join(super::workspace::SOCKET_FILE);
    let deadline = Instant::now() + Duration::from_secs(120);
    let ontology;
    let (client, embedder) = loop {
        // Fail fast if the service died at startup (bad embedder URL, conflicting record/replay
        // env, workspace error) instead of polling for the whole deadline.
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!(
                "service exited during startup ({status}): {}",
                stderr_tail(&stderr_path)
            ));
        }
        if sock.exists() {
            if let Ok(c) = UdsClient::connect(&sock).await {
                // The socket can be bound before the service answers; bound the probe by what is
                // left of the startup deadline so a silent service cannot outlive it.
                let remaining = deadline.saturating_duration_since(Instant::now());
                if let Ok(Ok(status)) =
                    tokio::time::timeout(remaining, c.call("knowledge_status", json!({}))).await
                {
                    // #790: the service falls back to profile `none` (stderr warning only) when
                    // e.g. `embedder` is requested of an embedder that advertises no roles.
                    // Refuse to measure under a label the service is not actually running.
                    verify_embedding_profile(o.embedding_profile.as_deref(), &status)?;
                    // #881: confirm the service loaded the ontology this run staged, before any
                    // ingest — a free-form service would otherwise extract silently unconstrained.
                    ontology = read_service_ontology(&c, o.expect_ontology_hash.as_deref()).await?;
                    break (c, EmbedderIdentity::from_status(&status));
                }
            }
        }
        if Instant::now() > deadline {
            return Err(format!(
                "service did not become ready within 120s; stderr: {}",
                stderr_tail(&stderr_path)
            ));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    Ok(ServiceGuard {
        client: Arc::new(client),
        _child: child,
        _workspace: ws,
        version: service_version(&o.bin).await,
        ontology,
        embedder,
    })
}

/// Ingest-time lookup tables plus the cost of building them.
#[derive(Debug, Default)]
pub struct IngestMap {
    pub episode_note: HashMap<String, String>,
    pub entity_notes: HashMap<String, BTreeSet<String>>,
    pub chunks: usize,
    pub supersessions: usize,
    /// Episodes whose belief the supersede calls ended, summed over all calls (issue #787). A
    /// call that ends belief in nothing aborts the ingest, so for a run that completed this is
    /// ≥ the number of non-future, non-replayed supersessions.
    pub superseded_episodes: usize,
    /// One record per supersede call, in manifest order.
    pub supersede_outcomes: Vec<SupersedeOutcome>,
    /// `knowledge_process_chunk` calls — each makes ≥1 extraction-LLM call (not individually counted).
    pub extraction_requests: usize,
    pub rpc_calls: usize,
    /// Entity→note links accepted although the service reported no `episode_uuids` to confirm
    /// them (the `source` filter is a CONTAINS match). Non-zero means `lcg-entities-facts`
    /// note credit may be over-attributed; surfaced in the report.
    pub unconfirmed_entity_links: usize,
    pub seconds: f64,
}

/// What one `knowledge_supersede_document` call did, as reported by the service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupersedeOutcome {
    pub old_note: String,
    pub new_note: String,
    /// Episodes whose belief this call ended.
    pub ended: usize,
    /// The service already had an identical record (a replay); ended nothing by design.
    pub already_recorded: bool,
    /// `effective_at` was in the future at call time, so belief legitimately has not ended yet.
    pub future_dated: bool,
}

/// Validates one `knowledge_supersede_document` response (issue #787). The original harness
/// discarded it, so a call that did nothing was indistinguishable from one that worked and the
/// belief configuration silently measured nothing. Fails — naming both note ids — on a response
/// that is not a success, on `superseded_count == 0` (unless the call was a replay or is
/// future-dated), and on `superseded_uuids` that disagree with the count or do not map to the
/// superseded note in `episode_note`.
pub fn check_supersede_response(
    resp: &Value,
    new_note: &str,
    old_note: &str,
    effective_at: &str,
    now: chrono::DateTime<chrono::Utc>,
    episode_note: &HashMap<String, String>,
) -> Result<SupersedeOutcome, String> {
    let who = format!("supersede {old_note}→{new_note}");
    if resp["success"] != json!(true) {
        return Err(format!(
            "{who}: response is not a success (expected {{\"success\":true,..}}): {resp}"
        ));
    }
    let count = resp["superseded_count"]
        .as_u64()
        .ok_or_else(|| format!("{who}: response has no superseded_count: {resp}"))?
        as usize;
    let uuids: Vec<&str> = resp["superseded_uuids"]
        .as_array()
        .ok_or_else(|| format!("{who}: response has no superseded_uuids: {resp}"))?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    if uuids.len() != count {
        return Err(format!(
            "{who}: superseded_count {count} disagrees with {} superseded_uuids",
            uuids.len()
        ));
    }
    let already_recorded = resp["already_recorded"] == json!(true);
    let future_dated = chrono::DateTime::parse_from_rfc3339(effective_at)
        .map_err(|e| format!("{who}: effective_at '{effective_at}' is not RFC 3339: {e}"))?
        .with_timezone(&chrono::Utc)
        > now;
    if count == 0 && !already_recorded && !future_dated {
        return Err(format!(
            "{who}: ended belief for 0 episodes (effective_at {effective_at} is not in the \
             future and the call was not a replay) — document '{old_note}' has no live \
             episodes under this doc_id, so the belief configuration would measure nothing"
        ));
    }
    for u in &uuids {
        match episode_note.get(*u) {
            Some(n) if n == old_note => {}
            Some(n) => {
                return Err(format!(
                    "{who}: ended belief for episode {u}, which the harness ingested as note '{n}'"
                ))
            }
            None => {
                return Err(format!(
                    "{who}: ended belief for episode {u}, which the harness did not ingest"
                ))
            }
        }
    }
    Ok(SupersedeOutcome {
        old_note: old_note.to_string(),
        new_note: new_note.to_string(),
        ended: count,
        already_recorded,
        future_dated,
    })
}

pub async fn ingest(t: &dyn RpcTransport, fx: &Fixture) -> Result<IngestMap, String> {
    ingest_with(t, fx, 1).await
}

/// Parses `--ingest-concurrency` (#900): a positive integer. Zero, negative and non-numeric values
/// are a usage error rather than silently becoming 1.
pub fn parse_ingest_concurrency(v: &str) -> Result<usize, String> {
    match v.trim().parse::<usize>() {
        Ok(n) if n >= 1 => Ok(n),
        _ => Err(format!(
            "--ingest-concurrency must be an integer >= 1, got '{v}'"
        )),
    }
}

/// The ingest concurrency a run actually uses (#900), and a note when that is not what was asked
/// for. A replayed cassette is always ingested sequentially: its `consolidate_summary` and
/// `judge_duplicates` keys hash graph state, so which state each concurrent call sees would vary
/// with timing and the replay would not be deterministic.
pub fn effective_ingest_concurrency(requested: usize, replaying: bool) -> (usize, Option<String>) {
    let requested = requested.max(1);
    if replaying && requested > 1 {
        return (
            1,
            Some(format!(
                "--ingest-concurrency {requested} is ignored under a replayed cassette: replay \
                 always ingests sequentially (effective ingest concurrency 1) so it stays \
                 deterministic"
            )),
        );
    }
    (requested, None)
}

/// [`effective_ingest_concurrency`] for a run that may take the ordered path (#1006, ADR-1006).
/// The ordered path commits in manifest order whatever N is, so its replay is as deterministic as
/// a sequential one and keeps the requested N; the pool path is still forced to 1 under replay.
pub fn effective_ingest_concurrency_for(
    requested: usize,
    replaying: bool,
    ordered: bool,
) -> (usize, Option<String>) {
    if ordered {
        return (requested.max(1), None);
    }
    effective_ingest_concurrency(requested, replaying)
}

/// One `knowledge_process_chunk` call to make, in manifest order.
struct ChunkJob {
    note_id: String,
    chunk_idx: usize,
    params: Value,
}

/// Every chunk call the fixture needs, in manifest order. The pool path and the ordered path
/// (#1006) send exactly these params, so both replay the same cassette.
fn chunk_jobs(fx: &Fixture) -> Vec<ChunkJob> {
    let mut jobs: Vec<ChunkJob> = Vec::new();
    for n in &fx.manifest.notes {
        let body = &fx.notes[&n.id];
        for (i, chunk) in chunk_markdown(body, fx.manifest.max_chunk_tokens)
            .iter()
            .enumerate()
        {
            let mut params = json!({
                "chunk_text": chunk,
                "chunk_id": format!("{}#{i}", n.id),
                "source_file": n.id,
                "group_id": EVAL_GROUP,
                "doc_id": n.id,
            });
            if let Some(rt) = &n.reference_time {
                params["reference_time"] = json!(rt);
            }
            // ADR-0752: stamp the declared origin on every chunk of the note, so a `derived` page
            // is ingested as derived and cannot corroborate itself. Notes without a declared
            // origin (all of v1) send no `origin` and ingest exactly as before.
            if let Some(o) = &n.origin {
                params["origin"] = json!(o);
            }
            jobs.push(ChunkJob {
                note_id: n.id.clone(),
                chunk_idx: i,
                params,
            });
        }
    }
    jobs
}

/// Folds one chunk result (a `knowledge_process_chunk` result body) into the map.
fn fold_chunk_result(
    map: &mut IngestMap,
    note_episodes: &mut HashMap<String, BTreeSet<String>>,
    note_id: &str,
    r: &Value,
) -> Result<(), String> {
    // An `unchanged` resubmission (issue #858) makes no extraction call.
    if r["status"].as_str() != Some("unchanged") {
        map.extraction_requests += 1;
    }
    map.chunks += 1;
    let ep = r["episode_uuid"]
        .as_str()
        .ok_or_else(|| format!("ingest of '{note_id}': response has no episode_uuid"))?;
    map.episode_note.insert(ep.to_string(), note_id.to_string());
    note_episodes
        .entry(note_id.to_string())
        .or_default()
        .insert(ep.to_string());
    Ok(())
}

/// [`ingest`] with up to `concurrency` chunk calls in flight (#900). Results are folded in
/// manifest order (`buffered`, not `buffer_unordered`), so the per-chunk accumulation, the
/// `episode_note` map and which error is reported do not depend on completion order. The
/// supersession, index-build and entity-link passes run only after every chunk has finished.
pub async fn ingest_with(
    t: &dyn RpcTransport,
    fx: &Fixture,
    concurrency: usize,
) -> Result<IngestMap, String> {
    use futures::StreamExt;

    let started = Instant::now();
    let mut map = IngestMap::default();
    let mut note_episodes: HashMap<String, BTreeSet<String>> = HashMap::new();

    {
        let mut results = futures::stream::iter(chunk_jobs(fx))
            .map(|job| async move {
                let r = t.call("knowledge_process_chunk", job.params).await;
                (job.note_id, job.chunk_idx, r)
            })
            .buffered(concurrency.max(1));
        // Returning early on the first `Err` drops `results`: no new chunk call starts and the
        // client abandons the in-flight ones (their connections are closed). The service cancels
        // an abandoned chunk that is not yet committing (cancel-on-disconnect, #861) and finishes
        // any commit already started; callers on the error path should stop the service
        // gracefully ([`ServiceGuard::stop_gracefully`]) rather than kill it mid-commit.
        while let Some((note_id, i, r)) = results.next().await {
            let r = r.map_err(|e| format!("ingest of note '{note_id}' chunk {i}: {e}"))?;
            map.rpc_calls += 1;
            fold_chunk_result(&mut map, &mut note_episodes, &note_id, &r)?;
        }
    }

    finish_ingest(t, fx, &mut map, &note_episodes).await?;
    map.seconds = started.elapsed().as_secs_f64();
    Ok(map)
}

/// Default `--ordered-batch-size` (#1006): chunk items per `knowledge_process_batch` call.
pub const DEFAULT_ORDERED_BATCH_SIZE: usize = 128;

/// The per-call timeout for one `knowledge_process_batch` call of `batch_size` items (#1006).
/// A batch carries up to `batch_size` chunk ingests, so it gets a per-item budget rather than one
/// chunk's [`RPC_TIMEOUT`]; never less than that.
pub fn ordered_batch_timeout(batch_size: usize) -> Duration {
    (Duration::from_secs(120) * batch_size.max(1) as u32).max(RPC_TIMEOUT)
}

/// The batch request for `jobs`: one `chunk` item per job, with the job's own params unchanged.
fn batch_request(jobs: &[ChunkJob], concurrency: usize) -> Value {
    let items: Vec<Value> = jobs
        .iter()
        .map(|j| json!({"kind": "chunk", "params": j.params}))
        .collect();
    json!({"items": items, "extraction_concurrency": concurrency.max(1)})
}

/// Checks one `knowledge_process_batch` result against the jobs it was sent for and returns each
/// item's chunk result in order. Any item that is not `ok` fails the ingest, naming the note and
/// chunk, exactly as a failed `knowledge_process_chunk` call does on the pool path.
fn batch_item_results<'r>(jobs: &[ChunkJob], r: &'r Value) -> Result<Vec<&'r Value>, String> {
    let items = r["items"]
        .as_array()
        .ok_or_else(|| format!("knowledge_process_batch: result has no items array: {r}"))?;
    if items.len() != jobs.len() {
        return Err(format!(
            "knowledge_process_batch: sent {} items, got {} results",
            jobs.len(),
            items.len()
        ));
    }
    let mut out = Vec::with_capacity(items.len());
    for (job, item) in jobs.iter().zip(items) {
        let who = format!("ingest of note '{}' chunk {}", job.note_id, job.chunk_idx);
        match item["status"].as_str() {
            Some("ok") => out.push(&item["result"]),
            Some("blocked") => {
                return Err(format!(
                    "{who}: blocked behind failed batch item {}",
                    item["blocked_by_item"]
                ))
            }
            Some(other) => {
                return Err(format!(
                    "{who}: batch item {other}: {}",
                    item["error"]["message"]
                        .as_str()
                        .unwrap_or("no error message")
                ))
            }
            None => return Err(format!("{who}: batch item has no status: {item}")),
        }
    }
    Ok(out)
}

/// The ordered ingest path (#1006, ADR-1006): the same chunk calls as [`ingest_with`], sent in
/// manifest order through `knowledge_process_batch` in batches of `batch_size`, with
/// `extraction_concurrency = concurrency`. The service extracts up to N chunks at once but
/// resolves and commits them in list order, so the graph is the one N = 1 builds — which is why
/// this path, unlike the pool path, may replay a cassette at N > 1. Batches are sent one after
/// another on one connection, so commit order holds across batch boundaries too.
pub async fn ingest_ordered(
    t: &dyn RpcTransport,
    fx: &Fixture,
    concurrency: usize,
    batch_size: usize,
) -> Result<IngestMap, String> {
    let started = Instant::now();
    let mut map = IngestMap::default();
    let mut note_episodes: HashMap<String, BTreeSet<String>> = HashMap::new();
    let jobs = chunk_jobs(fx);
    for batch in jobs.chunks(batch_size.max(1)) {
        let r = t
            .call("knowledge_process_batch", batch_request(batch, concurrency))
            .await
            .map_err(|e| {
                format!(
                    "ordered ingest of note '{}' chunk {} onwards: {e}",
                    batch[0].note_id, batch[0].chunk_idx
                )
            })?;
        map.rpc_calls += 1;
        for (job, result) in batch.iter().zip(batch_item_results(batch, &r)?) {
            fold_chunk_result(&mut map, &mut note_episodes, &job.note_id, result)?;
        }
    }
    finish_ingest(t, fx, &mut map, &note_episodes).await?;
    map.seconds = started.elapsed().as_secs_f64();
    Ok(map)
}

/// `knowledge_status.cassette_misses.total` (#1006): `Some` only while the service replays a
/// cassette, else `None`.
pub async fn cassette_misses_total(t: &dyn RpcTransport) -> Result<Option<u64>, String> {
    let s = t.call("knowledge_status", json!({})).await?;
    Ok(s["cassette_misses"]["total"].as_u64())
}

/// The ingested graph's [`GraphSnapshot`](lcg_core::graph_fingerprint::GraphSnapshot) (#1006),
/// read over the socket from the eval group, for the graph-equivalence check between runs.
pub async fn graph_snapshot(
    t: &dyn RpcTransport,
    episodes: usize,
) -> Result<lcg_core::graph_fingerprint::GraphSnapshot, String> {
    let g = json!([EVAL_GROUP]);
    let nodes = t
        .call("knowledge_get_nodes_by_group", json!({"group_ids": g}))
        .await?;
    let edges = t
        .call("knowledge_get_edges_by_group", json!({"group_ids": g}))
        .await?;
    let eps = t
        .call(
            "knowledge_get_episodes",
            json!({"group_ids": g, "last_n": episodes + 1000}),
        )
        .await?;
    lcg_core::graph_fingerprint::GraphSnapshot::from_reads(&nodes, &edges, &eps)
}

/// The passes after every chunk is in: supersessions, the index build and the entity→note links.
async fn finish_ingest(
    t: &dyn RpcTransport,
    fx: &Fixture,
    map: &mut IngestMap,
    note_episodes: &HashMap<String, BTreeSet<String>>,
) -> Result<(), String> {
    for s in &fx.manifest.supersedes {
        let resp = t
            .call(
                "knowledge_supersede_document",
                json!({
                    "group_id": EVAL_GROUP,
                    "superseding_doc_id": s.new_note,
                    "superseded_doc_id": s.old_note,
                    "effective_at": s.effective_at,
                }),
            )
            .await
            .map_err(|e| format!("supersede {}→{}: {e}", s.old_note, s.new_note))?;
        map.rpc_calls += 1;
        map.supersessions += 1;
        let outcome = check_supersede_response(
            &resp,
            &s.new_note,
            &s.old_note,
            &s.effective_at,
            chrono::Utc::now(),
            &map.episode_note,
        )?;
        map.superseded_episodes += outcome.ended;
        map.supersede_outcomes.push(outcome);
    }

    // Explicit index build so the lazy first-search build never lands in a timed query.
    t.call("knowledge_build_indices", json!({})).await?;
    map.rpc_calls += 1;

    for n in &fx.manifest.notes {
        let r = t
            .call(
                "knowledge_get_entities_by_source",
                json!({"source": format!("{}:", n.id), "num_results": 1000, "group_ids": [EVAL_GROUP],
                       // Entity mention lists are capped (#1033); ask for the maximum.
                       "mentions_limit": 500}),
            )
            .await?;
        map.rpc_calls += 1;
        let mine = note_episodes.get(&n.id);
        for node in r["nodes"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
            let Some(uuid) = node["uuid"].as_str() else {
                continue;
            };
            // `source` is a CONTAINS match, so confirm via episode uuids when they are reported.
            let eps: Vec<&str> = node["episode_uuids"]
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let matched = mine.is_some_and(|m| eps.iter().any(|e| m.contains(*e)));
            // A truncated list (more than 500 mentions) that does not name this note cannot
            // disprove the link, so it counts as unconfirmed, like an empty list (#1033).
            let truncated = node["mentions_truncated"].as_bool().unwrap_or(false);
            let unconfirmed = eps.is_empty() || (truncated && !matched);
            let belongs = unconfirmed || matched;
            if belongs {
                if unconfirmed {
                    map.unconfirmed_entity_links += 1;
                }
                map.entity_notes
                    .entry(uuid.to_string())
                    .or_default()
                    .insert(n.id.clone());
            }
        }
    }
    Ok(())
}

fn items(v: &Value, key: &str) -> Vec<Value> {
    v[key].as_array().cloned().unwrap_or_default()
}

/// How a [`LcgPassages`] configuration reads `knowledge_search_passages` (#789, #806).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassageMode {
    /// Neither `mode` nor `belief_aware` is sent: exactly what a default client sends, so this
    /// measures the shipped default (belief-aware vector since #806) (`lcg-passages`).
    Default,
    /// `mode: "vector"`, `belief_aware: false` — cosine only, the pre-#806 default
    /// (`lcg-passages-raw`).
    Raw,
    /// `mode: "vector"`, `belief_aware: true` — cosine plus the belief-aware rules.
    VectorBelief,
    /// `mode: "hybrid"`, `belief_aware: false` — BM25 + vector with weighted RRF.
    Hybrid,
    /// `mode: "hybrid"`, `belief_aware: true` — weighted RRF plus the belief-aware rules.
    HybridBelief,
}

impl PassageMode {
    /// True for the modes that send `mode: "hybrid"`, the only ones whose passages carry `legs`.
    pub fn is_hybrid(self) -> bool {
        matches!(self, PassageMode::Hybrid | PassageMode::HybridBelief)
    }

    pub fn config_id(self) -> &'static str {
        match self {
            PassageMode::Default => "lcg-passages",
            PassageMode::Raw => "lcg-passages-raw",
            PassageMode::VectorBelief => "lcg-passages-belief",
            PassageMode::Hybrid => "lcg-passages-hybrid",
            PassageMode::HybridBelief => "lcg-passages-hybrid-belief",
        }
    }

    /// The config id of this mode plus the caller-supplied query variants (#802): every query
    /// runs this mode's pipeline, so the row is read against [`Self::config_id`]. `None` for
    /// `lcg-passages-raw`, which has no variants row.
    pub fn variants_config_id(self) -> Option<&'static str> {
        match self {
            PassageMode::Default => Some("lcg-passages-variants"),
            PassageMode::Raw => None,
            PassageMode::VectorBelief => Some("lcg-passages-belief-variants"),
            PassageMode::Hybrid => Some("lcg-passages-hybrid-variants"),
            PassageMode::HybridBelief => Some("lcg-passages-hybrid-belief-variants"),
        }
    }

    /// The mode whose [`Self::variants_config_id`] is `id`, `None` for any other id.
    pub fn from_variants_id(id: &str) -> Option<Self> {
        [
            PassageMode::Default,
            PassageMode::VectorBelief,
            PassageMode::Hybrid,
            PassageMode::HybridBelief,
        ]
        .into_iter()
        .find(|m| m.variants_config_id() == Some(id))
    }

    /// The `knowledge_search_passages` request. `Default` omits `mode` and `belief_aware` so it
    /// tracks the service's default; every other configuration sends both explicitly so it keeps
    /// its meaning if the default changes again. (`spawn_service` removes `LCG_PASSAGE_SEARCH_MODE`
    /// and `LCG_PASSAGE_BELIEF_AWARE` from the child's environment, so "the default" is the
    /// shipped one, not the operator's.)
    pub fn request(self, q: &str, k: usize) -> Value {
        let mut p =
            json!({"query": q, "num_results": k, "min_score": 0.0, "group_ids": [EVAL_GROUP]});
        // The baselines never run a #796 stage, whatever the service's workspace default (an
        // inherited `LCG_RERANK=on` would otherwise rerank them and make every stage comparison
        // meaningless). These are not `mode` / `belief_aware`, so `Default` still tracks the
        // shipped ranking default.
        p["rerank"] = json!(false);
        p["expand"] = json!(false);
        // #1054: the service now leaves superseded passages out by default. The harness opts in so
        // the committed baselines (which scored them, ranked below their successor) stay
        // comparable; re-baselining without it is a deliberate, separate step (ADR-1054).
        p["include_superseded"] = json!(true);
        let (mode, belief) = match self {
            PassageMode::Default => return p,
            PassageMode::Raw => ("vector", false),
            PassageMode::VectorBelief => ("vector", true),
            PassageMode::Hybrid => ("hybrid", false),
            PassageMode::HybridBelief => ("hybrid", true),
        };
        p["mode"] = json!(mode);
        p["belief_aware"] = json!(belief);
        p
    }
}

/// `lcg-passages` (the shipped default), `lcg-passages-raw` (the pre-#806 vector baseline) and the
/// opt-in #789 variants (`lcg-passages-belief`, `lcg-passages-hybrid`,
/// `lcg-passages-hybrid-belief`): `knowledge_search_passages` in each retrieval mode.
pub struct LcgPassages {
    pub t: Arc<dyn RpcTransport>,
    pub mode: PassageMode,
}

impl Retriever for LcgPassages {
    fn id(&self) -> &str {
        self.mode.config_id()
    }
    fn description(&self) -> String {
        match self.mode {
            PassageMode::Default => {
                "knowledge_search_passages (service default: mode=vector, belief_aware: derived below cited primary, superseded below successor), min_score=0"
            }
            PassageMode::Raw => {
                "knowledge_search_passages (mode=vector, belief_aware=false: vector-only, no FTS, no RRF), min_score=0"
            }
            PassageMode::VectorBelief => {
                "knowledge_search_passages (mode=vector, belief_aware: derived below cited primary, superseded below successor), min_score=0"
            }
            PassageMode::Hybrid => {
                "knowledge_search_passages (mode=hybrid: BM25 + vector, weighted RRF, belief_aware=false), min_score=0"
            }
            PassageMode::HybridBelief => {
                "knowledge_search_passages (mode=hybrid: BM25 + vector, weighted RRF, belief_aware=true), min_score=0"
            }
        }
        .into()
    }
    fn retrieve<'a>(&'a self, q: &'a str, k: usize) -> BoxFuture<'a, Result<RankedResult, String>> {
        Box::pin(async move {
            let t0 = Instant::now();
            let r = self
                .t
                .call("knowledge_search_passages", self.mode.request(q, k))
                .await?;
            let latency = t0.elapsed();
            let passages = items(&r, "passages");
            let (notes, evidence) = map_passages(&passages);
            Ok(RankedResult {
                notes,
                evidence,
                model_calls: Some(1),
                lookup_calls: 0,
                evidence_gaps: 0,
                legs_tally: self.mode.is_hybrid().then(|| tally_legs(&passages)),
                hits: Some(map_hits(&passages)),
                latency,
            })
        })
    }
}

/// The caller-supplied-variants passage configs (issue #802): `knowledge_search_passages` with the
/// question's variants from `query-variants.jsonl` passed as `queries`, on top of the same request
/// as the matching [`LcgPassages`] row (`mode`, `belief_aware`, `min_score` 0). Any difference
/// between the two rows is therefore the variants and the weighted fusion. The variants are keyed
/// by question id, so scoring goes through [`Retriever::retrieve_for`]; a question with no
/// variants sends no `queries` at all.
pub struct LcgVariants {
    pub t: Arc<dyn RpcTransport>,
    pub mode: PassageMode,
    pub variants: super::variants::VariantsFixture,
}

impl LcgVariants {
    async fn search(&self, q: &str, variants: &[String], k: usize) -> Result<RankedResult, String> {
        let mut params = self.mode.request(q, k);
        if !variants.is_empty() {
            params["queries"] = json!(variants);
        }
        let t0 = Instant::now();
        let r = self.t.call("knowledge_search_passages", params).await?;
        let latency = t0.elapsed();
        let passages = items(&r, "passages");
        let (notes, evidence) = map_passages(&passages);
        Ok(RankedResult {
            notes,
            evidence,
            // One batched embed call, however many variants.
            model_calls: Some(1),
            lookup_calls: 0,
            evidence_gaps: 0,
            legs_tally: self.mode.is_hybrid().then(|| tally_legs(&passages)),
            hits: Some(map_hits(&passages)),
            latency,
        })
    }
}

impl Retriever for LcgVariants {
    fn id(&self) -> &str {
        self.mode
            .variants_config_id()
            .expect("a variants retriever is built only for a mode with a variants config")
    }
    fn description(&self) -> String {
        format!(
            "{} plus caller-supplied query variants from query-variants.jsonl (every query runs the same pipeline; weighted RRF, primary 2, variants share 1)",
            self.mode.config_id()
        )
    }
    /// Without a question id there are no variants to look up: the plain request of the mode.
    fn retrieve<'a>(&'a self, q: &'a str, k: usize) -> BoxFuture<'a, Result<RankedResult, String>> {
        Box::pin(async move { self.search(q, &[], k).await })
    }
    fn retrieve_for<'a>(
        &'a self,
        q: &'a super::fixture::Question,
        k: usize,
    ) -> BoxFuture<'a, Result<RankedResult, String>> {
        Box::pin(async move {
            self.search(&q.text, self.variants.for_question(&q.id), k)
                .await
        })
    }
}

/// The passage-search stage configurations (#796): `lcg-passages-rerank`, `lcg-passages-expand`
/// and `lcg-passages-expand-rerank` — `knowledge_search_passages` with `rerank` and/or `expand`.
///
/// A stage that was requested but did not apply (sidecar down, model absent) must not be scored as
/// if it had: the service degrades to first-stage results, which would silently report
/// `lcg-passages` numbers under the stage's name. So an unapplied stage is a **query error** here,
/// and the run's failed-query count says so.
pub struct LcgPassagesStaged {
    pub t: Arc<dyn RpcTransport>,
    pub rerank: bool,
    pub expand: bool,
    /// Sends `belief_aware: true` for the first stage (`lcg-passages-belief-rerank`): the rerank
    /// candidates then come from the belief-aware ordering rather than plain cosine.
    pub belief_aware: bool,
}

impl LcgPassagesStaged {
    pub fn config_id(rerank: bool, expand: bool) -> &'static str {
        match (rerank, expand) {
            (true, false) => "lcg-passages-rerank",
            (false, true) => "lcg-passages-expand",
            (true, true) => "lcg-passages-expand-rerank",
            (false, false) => "lcg-passages",
        }
    }

    /// This configuration's id, including the belief-aware first-stage variant.
    fn id_str(&self) -> &'static str {
        if self.belief_aware && self.rerank && !self.expand {
            "lcg-passages-belief-rerank"
        } else {
            Self::config_id(self.rerank, self.expand)
        }
    }

    /// `Err` when a requested stage reports that it did not apply.
    pub fn check_applied(&self, resp: &Value) -> Result<(), String> {
        for (wanted, key) in [(self.rerank, "rerank"), (self.expand, "expansion")] {
            if !wanted {
                continue;
            }
            let block = &resp[key];
            // `no_candidates` means the first stage returned nothing, so there was nothing to
            // rescore: the empty result is the genuine first-stage answer, not a failed stage.
            if key == "rerank" && block["reason"].as_str() == Some("no_candidates") {
                continue;
            }
            if block["applied"].as_bool() != Some(true) {
                return Err(format!(
                    "{key} did not apply ({}); refusing to score first-stage results as {}",
                    block["reason"]
                        .as_str()
                        .unwrap_or("no `applied` report in the response"),
                    self.id_str()
                ));
            }
        }
        Ok(())
    }
}

impl Retriever for LcgPassagesStaged {
    fn id(&self) -> &str {
        self.id_str()
    }
    fn description(&self) -> String {
        let stages = match (self.rerank, self.expand) {
            (true, false) if self.belief_aware => "rerank over a belief-aware first stage: top-N candidates rescored by the local cross-encoder, blended with belief and recency",
            (true, false) => "rerank: top-N candidates rescored by the local cross-encoder, blended with belief and recency",
            (false, true) => "expand: query rewritten by a local LLM into lexical/semantic/HyDE variants, fused with RRF",
            _ => "expand then rerank: LLM query variants fused with RRF, then cross-encoder rescoring blended with belief and recency",
        };
        format!("knowledge_search_passages (vector first stage) + {stages}, min_score=0")
    }
    fn retrieve<'a>(&'a self, q: &'a str, k: usize) -> BoxFuture<'a, Result<RankedResult, String>> {
        Box::pin(async move {
            let t0 = Instant::now();
            let r = self
                .t
                .call(
                    "knowledge_search_passages",
                    // `mode` and `belief_aware` are pinned: a raw cosine first stage (`belief_aware:
                    // false`) for `-rerank` / `-expand` / `-expand-rerank`, and `true` only for
                    // `lcg-passages-belief-rerank`. The report pairs each with the baseline that has
                    // the same first stage (`lcg-passages-raw`, `lcg-passages-belief`), so the paired
                    // delta isolates the stage. `lcg-passages` itself is the shipped (belief-aware)
                    // default since #806 and is only the fallback pairing.
                    json!({"query": q, "num_results": k, "min_score": 0.0,
                           "group_ids": [EVAL_GROUP], "mode": "vector",
                           "belief_aware": self.belief_aware,
                           "rerank": self.rerank, "expand": self.expand,
                           // #1054: keep the baselines comparable (see `PassageMode::request`).
                           "include_superseded": true}),
                )
                .await?;
            let latency = t0.elapsed();
            self.check_applied(&r)?;
            let passages = items(&r, "passages");
            let (notes, evidence) = map_passages(&passages);
            Ok(RankedResult {
                notes,
                evidence,
                // Expansion's variant embeddings are not exposed per query, so a count would be a
                // guess; report it as not exposed rather than invent one.
                model_calls: (!self.expand).then_some(1 + u64::from(self.rerank)),
                lookup_calls: 0,
                evidence_gaps: 0,
                legs_tally: None,
                hits: Some(map_hits(&passages)),
                latency,
            })
        })
    }
}

/// `lcg-entities-facts` (default reads) and `lcg-entities-facts-belief` (`believed_only=true` on
/// the fact read — only edge reads can express belief, ADR-0705).
pub struct LcgEntitiesFacts {
    pub t: Arc<dyn RpcTransport>,
    pub map: Arc<IngestMap>,
    pub belief: bool,
}

/// Per-read `num_results` for the entities+facts configurations: k is split across the entity and
/// fact reads (rounding up, so an odd k asks for one extra) so the retrieval budget is about k, the
/// same as the single-read configurations. An entity can still expand to several notes.
pub fn per_read_budget(k: usize) -> usize {
    k.div_ceil(2).max(1)
}

/// Interleaves two ranked lists (a0, b0, a1, b1, …) so neither dominates the top ranks.
pub fn interleave<T: Clone>(a: &[T], b: &[T]) -> Vec<T> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    for i in 0..a.len().max(b.len()) {
        if let Some(x) = a.get(i) {
            out.push(x.clone());
        }
        if let Some(x) = b.get(i) {
            out.push(x.clone());
        }
    }
    out
}

impl Retriever for LcgEntitiesFacts {
    fn id(&self) -> &str {
        if self.belief {
            "lcg-entities-facts-belief"
        } else {
            "lcg-entities-facts"
        }
    }
    fn description(&self) -> String {
        format!(
            "knowledge_find_entities + knowledge_find_relationships (hybrid, RRF), min_similarity=0, {}; k split across the two reads (ceil(k/2) each), ranks interleaved",
            if self.belief { "facts read with believed_only=true" } else { "default reads (facts read annotation-only, believed_only=false, for provenance)" }
        )
    }
    fn retrieve<'a>(&'a self, q: &'a str, k: usize) -> BoxFuture<'a, Result<RankedResult, String>> {
        Box::pin(async move {
            let t0 = Instant::now();
            // Split k across the two reads so this configuration spends the same retrieval budget
            // (k results) as `lcg-passages` and qmd, instead of 2k entity + fact results.
            let per_read = per_read_budget(k);
            let ents = self
                .t
                .call(
                    "knowledge_find_entities",
                    json!({"query": q, "num_results": per_read, "min_similarity": 0.0, "group_ids": [EVAL_GROUP]}),
                )
                .await?;
            // The belief parameter is always sent: it is what makes the read carry
            // `belief.producing_episode_uuids`, the only edge→episode provenance these reads
            // return (issue #787). `false` annotates without filtering, so the non-belief
            // configuration's results are unchanged.
            let fact_params = json!({"query": q, "num_results": per_read, "min_similarity": 0.0,
                "group_ids": [EVAL_GROUP], "believed_only": self.belief});
            let facts = self
                .t
                .call("knowledge_find_relationships", fact_params)
                .await?;
            let mut latency = t0.elapsed();

            let ent_nodes = items(&ents, "nodes");
            let (_, ent_evidence) = map_entities(&ent_nodes, &self.map.entity_notes);
            let ent_groups = entity_groups(&ent_nodes, &self.map.entity_notes);

            let mut edges = items(&facts, "edges");
            let unmapped = map_edges(&edges, &self.map.episode_note).unmapped;
            let mut lookup_calls = 0;
            // Fallback (counted): the read path did not carry `episodes`, so fetch them.
            if !unmapped.is_empty() {
                let t1 = Instant::now();
                let r = self
                    .t
                    .call(
                        "knowledge_get_edges_by_uuids",
                        json!({"uuids": unmapped, "believed_only": false}),
                    )
                    .await?;
                latency += t1.elapsed();
                lookup_calls = 1;
                let fetched: HashMap<String, Value> = items(&r, "edges")
                    .into_iter()
                    .filter_map(|e| Some((e["uuid"].as_str()?.to_string(), e)))
                    .collect();
                for e in edges.iter_mut() {
                    if edge_producers(e).is_empty() {
                        if let Some(f) = e["uuid"].as_str().and_then(|u| fetched.get(u)) {
                            e["belief"] = f["belief"].clone();
                            e["episodes"] = f["episodes"].clone();
                        }
                    }
                }
            }
            let fact_evidence = map_edges(&edges, &self.map.episode_note).evidence;
            let fact_groups = edge_groups(&edges, &self.map.episode_note);
            let notes: Vec<String> = interleave(&ent_groups, &fact_groups)
                .into_iter()
                .flatten()
                .collect();
            let evidence = interleave(&ent_evidence, &fact_evidence);
            Ok(RankedResult {
                notes,
                evidence,
                model_calls: Some(2),
                lookup_calls,
                evidence_gaps: 0,
                legs_tally: None,
                hits: None,
                latency,
            })
        })
    }
}

#[cfg(test)]
pub mod testing {
    use super::*;
    use std::sync::Mutex as StdMutex;

    /// Canned transport: `handler(method, params)`; every call is logged.
    type Handler = Box<dyn Fn(&str, &Value) -> Result<Value, String> + Send + Sync>;

    pub struct FakeTransport {
        pub handler: Handler,
        pub log: StdMutex<Vec<(String, Value)>>,
    }
    impl FakeTransport {
        pub fn new(
            f: impl Fn(&str, &Value) -> Result<Value, String> + Send + Sync + 'static,
        ) -> Self {
            Self {
                handler: Box::new(f),
                log: StdMutex::new(Vec::new()),
            }
        }
    }
    impl RpcTransport for FakeTransport {
        fn call<'a>(&'a self, m: &'a str, p: Value) -> BoxFuture<'a, Result<Value, String>> {
            self.log.lock().unwrap().push((m.to_string(), p.clone()));
            let r = (self.handler)(m, &p);
            Box::pin(async move { r })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::FakeTransport;
    use super::*;

    #[test]
    fn requested_profile_strips_inherited_prefix_overrides() {
        let envs = |profile: Option<&str>| {
            service_env_overrides(&ServiceOpts {
                embedding_profile: profile.map(str::to_string),
                ..Default::default()
            })
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>()
        };
        let e = envs(Some("none"));
        assert_eq!(e["LCG_EMBEDDING_PROFILE"].as_deref(), Some("none"));
        // `None` is an explicit removal from the inherited environment.
        assert_eq!(e["LCG_EMBEDDING_QUERY_PREFIX"], None);
        assert_eq!(e["LCG_EMBEDDING_DOCUMENT_PREFIX"], None);
        // No profile requested: the operator's prefixes are left alone (not in the edit list).
        assert!(!envs(None).contains_key("LCG_EMBEDDING_QUERY_PREFIX"));
        assert!(!envs(None).contains_key("LCG_EMBEDDING_PROFILE"));
    }

    #[test]
    fn embedder_identity_comes_from_knowledge_status() {
        let id = EmbedderIdentity::from_status(&json!({
            "embedding_model": " bge-small ", "embedding_dim": 384,
            "embedding_instructions": {"profile": "none"}
        }));
        assert_eq!(id.model.as_deref(), Some("bge-small"));
        assert_eq!(id.dim, Some(384));
        assert_eq!(id.profile.as_deref(), Some("none"));
        for status in [
            json!({}),
            json!({"embedding_model": ""}),
            json!({"embedding_model": null}),
        ] {
            assert_eq!(EmbedderIdentity::from_status(&status).model, None);
        }
    }

    #[test]
    fn effective_env_drops_removed_vars_and_applies_sets() {
        let inherited = [
            ("LCG_DB_PATH", "/x"),
            ("LCG_SOCKET_PATH", "/s"),
            ("GRAPHITI_WAL_DIR", "/w"),
            ("LCG_PASSAGE_SEARCH_MODE", "vector"),
            ("LCG_SEARCH_MIN_SCORE", "0.3"),
            ("LCG_EMBEDDING_QUERY_PREFIX", "q: "),
            ("LCG_RERANK_TOP_N", "40"),
            ("HOME", "/h"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()));
        let o = ServiceOpts {
            embedding_profile: Some("embedder".into()),
            replay_cassette: Some("/c.json".into()),
            ..Default::default()
        };
        let e = effective_service_env(&o, inherited);
        for gone in [
            "LCG_DB_PATH",
            "LCG_SOCKET_PATH",
            "GRAPHITI_WAL_DIR",
            "LCG_PASSAGE_SEARCH_MODE",
            "LCG_SEARCH_MIN_SCORE",
            "LCG_EMBEDDING_QUERY_PREFIX",
        ] {
            assert!(!e.contains_key(gone), "{gone} must be removed");
        }
        assert_eq!(e["LCG_EMBEDDING_PROFILE"], "embedder");
        assert_eq!(e["LCG_REPLAY_LLM"], "/c.json");
        assert_eq!(e["LCG_RERANK_TOP_N"], "40", "unrelated vars are inherited");
    }

    #[test]
    fn requested_embedding_profile_must_be_the_one_in_effect() {
        let status = |p: &str| json!({"embedding_instructions": {"profile": p, "source": "none"}});
        // No profile requested: nothing to verify, even on an old service.
        assert!(verify_embedding_profile(None, &json!({})).is_ok());
        assert!(verify_embedding_profile(Some("bge-v1.5"), &status("bge-v1.5")).is_ok());
        // `embedder` requested but the service fell back to `none` (embedder advertised nothing).
        let e = verify_embedding_profile(Some("embedder"), &status("none")).unwrap_err();
        assert!(e.contains("'embedder'") && e.contains("'none'"), "{e}");
        // Service that does not report the field at all.
        assert!(verify_embedding_profile(Some("none"), &json!({}))
            .unwrap_err()
            .contains("no profile"));
    }

    #[test]
    fn child_workspace_root_is_always_the_eval_workspace() {
        let mut cmd = tokio::process::Command::new("true");
        // An inherited value is overridden, not left in place.
        cmd.env("LIMINIS_WORKSPACE_ROOT", "/somewhere/else");
        apply_workspace_root_env(&mut cmd, Path::new("/eval/ws"));
        let v = cmd
            .as_std()
            .get_envs()
            .find(|(k, _)| *k == "LIMINIS_WORKSPACE_ROOT")
            .and_then(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()));
        assert_eq!(v.as_deref(), Some("/eval/ws"));
    }

    fn onto_view(hash: &str) -> Value {
        json!({"has_ontology": true, "mode": "strict", "ontology_hash": hash})
    }

    #[test]
    fn expected_ontology_must_be_the_one_the_service_reports() {
        // Match: the service-reported hash and mode are returned.
        let ok = verify_ontology(Some("abc"), &onto_view("abc")).unwrap();
        assert_eq!(ok.hash, "abc");
        assert_eq!(ok.mode.as_deref(), Some("strict"));
        // Mismatch: both hashes are named.
        let e = verify_ontology(Some("abc"), &onto_view("def")).unwrap_err();
        assert!(e.contains("abc") && e.contains("def"), "{e}");
        // The service has no ontology: says so and names the expected hash.
        let none = json!({"has_ontology": false, "mode": "free-form", "ontology_hash": "none"});
        let e = verify_ontology(Some("abc"), &none).unwrap_err();
        assert!(e.contains("no ontology") && e.contains("abc"), "{e}");
        // An older service reports no hash at all: a hard error, not a silent pass.
        let old = json!({"has_ontology": true, "mode": "strict"});
        let e = verify_ontology(Some("abc"), &old).unwrap_err();
        assert!(e.contains("does not report an ontology hash"), "{e}");
    }

    #[test]
    fn without_an_expectation_the_reported_ontology_is_only_recorded() {
        let none = json!({"has_ontology": false, "mode": "free-form", "ontology_hash": "none"});
        let r = verify_ontology(None, &none).unwrap();
        assert!(r.is_free_form() && r.mode.is_none());
        // An old service (no field) or a malformed view never fails a free-form run.
        assert!(verify_ontology(None, &json!({})).unwrap().is_free_form());
        assert_eq!(
            verify_ontology(None, &onto_view("abc")).unwrap().hash,
            "abc"
        );
    }

    #[tokio::test]
    async fn read_service_ontology_queries_the_eval_group_and_degrades_without_expectation() {
        let t = FakeTransport::new(|m, _| {
            assert_eq!(m, "knowledge_get_ontology");
            Ok(onto_view("abc"))
        });
        let r = read_service_ontology(&t, Some("abc")).await.unwrap();
        assert_eq!(r.hash, "abc");
        assert_eq!(t.log.lock().unwrap()[0].1["group_id"], EVAL_GROUP);

        let failing = FakeTransport::new(|_, _| Err("boom".to_string()));
        let e = read_service_ontology(&failing, Some("abc"))
            .await
            .unwrap_err();
        assert!(
            e.contains("knowledge_get_ontology") && e.contains("boom"),
            "{e}"
        );
        assert!(read_service_ontology(&failing, None)
            .await
            .unwrap()
            .is_free_form());
    }

    #[test]
    fn embedder_is_required() {
        let o = ServiceOpts::default();
        assert!(validate_embedder(&o, None)
            .unwrap_err()
            .contains("no real embedder"));
        assert!(validate_embedder(&o, Some("")).is_err());
        assert!(validate_embedder(&o, Some("http://x")).is_ok());
        let o = ServiceOpts {
            embedder_http: Some("http://e".into()),
            ..Default::default()
        };
        assert!(validate_embedder(&o, None).is_ok());
        let both = ServiceOpts {
            embedder_http: Some("a".into()),
            embedder_uds: Some("b".into()),
            ..Default::default()
        };
        assert!(validate_embedder(&both, None)
            .unwrap_err()
            .contains("exclusive"));
    }

    #[test]
    fn service_args_pass_flags() {
        let o = ServiceOpts {
            embedder_http: Some("http://e".into()),
            extractor_uds: Some("/s".into()),
            ..Default::default()
        };
        assert_eq!(
            service_args(&o),
            vec!["--embedder-http", "http://e", "--extractor-uds", "/s"]
        );
    }

    #[test]
    fn interleave_alternates() {
        assert_eq!(interleave(&[1, 2, 3], &[10, 20]), vec![1, 10, 2, 20, 3]);
        assert_eq!(interleave::<i32>(&[], &[]), Vec::<i32>::new());
    }

    #[test]
    fn passage_modes_send_mode_and_belief_as_documented() {
        // `Default` sends neither: it is what a default client sends (#806).
        let r = PassageMode::Default.request("q", 5);
        assert!(
            r.get("mode").is_none() && r.get("belief_aware").is_none(),
            "{r}"
        );
        // Every other configuration sends both explicitly.
        let cases = [
            (PassageMode::Raw, "vector", false),
            (PassageMode::VectorBelief, "vector", true),
            (PassageMode::Hybrid, "hybrid", false),
            (PassageMode::HybridBelief, "hybrid", true),
        ];
        for (m, mode, belief) in cases {
            let r = m.request("q", 5);
            assert_eq!(
                (r["mode"].as_str(), r["belief_aware"].as_bool()),
                (Some(mode), Some(belief)),
                "{m:?}"
            );
            assert!(r.get("top_rank_bonus").is_none());
        }
        for m in [
            PassageMode::Default,
            PassageMode::Raw,
            PassageMode::VectorBelief,
            PassageMode::Hybrid,
            PassageMode::HybridBelief,
        ] {
            let r = m.request("q", 5);
            assert_eq!(r["min_score"], 0.0);
            assert_eq!(r["num_results"], 5);
        }
    }

    #[test]
    fn passage_config_ids_are_distinct() {
        assert_eq!(PassageMode::Default.config_id(), "lcg-passages");
        assert_eq!(PassageMode::Raw.config_id(), "lcg-passages-raw");
    }

    #[tokio::test]
    async fn passages_retriever_sets_k_and_zero_floor() {
        let t = Arc::new(FakeTransport::new(|m, _| {
            assert_eq!(m, "knowledge_search_passages");
            Ok(json!({"passages":[{"content":"c","source_description":"n1:n1#0"}],"count":1}))
        }));
        let r = LcgPassages {
            t: t.clone(),
            mode: PassageMode::Default,
        }
        .retrieve("q", 7)
        .await
        .unwrap();
        assert_eq!(r.notes, vec!["n1"]);
        assert_eq!(r.model_calls, Some(1));
        let log = t.log.lock().unwrap();
        assert_eq!(log[0].1["num_results"], 7);
        assert_eq!(log[0].1["min_score"], 0.0);
        assert_eq!(log[0].1["group_ids"], json!([EVAL_GROUP]));
    }

    #[tokio::test]
    async fn variants_retriever_sends_the_question_s_variants_keyed_by_id() {
        let t = Arc::new(FakeTransport::new(|m, _| {
            assert_eq!(m, "knowledge_search_passages");
            Ok(json!({"passages":[{"content":"c","source_description":"n1:n1#0"}],"count":1}))
        }));
        let mut vf = crate::retrieval::variants::VariantsFixture::default();
        vf.by_id
            .insert("q1".into(), vec!["alt one".into(), "alt two".into()]);
        let rt = LcgVariants {
            t: t.clone(),
            mode: PassageMode::HybridBelief,
            variants: vf,
        };
        let mk = |id: &str| crate::retrieval::fixture::Question {
            id: id.into(),
            category: crate::retrieval::fixture::Category::Paraphrase,
            text: "same text".into(),
            relevant: vec![],
            evidence: vec![],
            current: vec![],
            stale: vec![],
            negative: false,
        };
        let with = rt.retrieve_for(&mk("q1"), 7).await.unwrap();
        assert_eq!(with.notes, vec!["n1"]);
        assert_eq!(with.model_calls, Some(1));
        // Two questions can share text; only the id decides which variants apply.
        rt.retrieve_for(&mk("q2"), 7).await.unwrap();
        let log = t.log.lock().unwrap();
        assert_eq!(log[0].1["query"], "same text");
        assert_eq!(log[0].1["queries"], json!(["alt one", "alt two"]));
        assert_eq!(log[0].1["num_results"], 7);
        assert_eq!(log[0].1["min_score"], 0.0);
        assert_eq!(log[0].1["group_ids"], json!([EVAL_GROUP]));
        // The variants ride on the mode's own request (#802): the pipeline is not vector-only.
        assert_eq!(log[0].1["mode"], "hybrid");
        assert_eq!(log[0].1["belief_aware"], true);
        assert!(
            log[1].1.get("queries").is_none(),
            "no variants: no queries key"
        );
        assert_eq!(rt.id(), "lcg-passages-hybrid-belief-variants");
        assert_eq!(
            PassageMode::from_variants_id("lcg-passages-variants"),
            Some(PassageMode::Default)
        );
        assert_eq!(PassageMode::from_variants_id("lcg-passages"), None);
        assert_eq!(PassageMode::Raw.variants_config_id(), None);
    }

    #[tokio::test]
    async fn belief_rerank_sends_belief_aware_true_and_reports_its_id() {
        let t = Arc::new(FakeTransport::new(|_, _| {
            Ok(
                json!({"passages":[{"content":"c","source_description":"n1:n1#0"}],"count":1,
                      "rerank":{"applied":true,"candidates":1}}),
            )
        }));
        let rt = LcgPassagesStaged {
            t: t.clone(),
            rerank: true,
            expand: false,
            belief_aware: true,
        };
        assert_eq!(rt.id(), "lcg-passages-belief-rerank");
        rt.retrieve("q", 5).await.unwrap();
        let log = t.log.lock().unwrap();
        assert_eq!(log[0].1["belief_aware"], true);
        assert_eq!(log[0].1["rerank"], true);
        assert_eq!(log[0].1["mode"], "vector");
    }

    #[tokio::test]
    async fn staged_passages_send_the_stage_flags_and_report_their_ids() {
        for (rerank, expand, id) in [
            (true, false, "lcg-passages-rerank"),
            (false, true, "lcg-passages-expand"),
            (true, true, "lcg-passages-expand-rerank"),
        ] {
            let t = Arc::new(FakeTransport::new(move |_, _| {
                let mut r =
                    json!({"passages":[{"content":"c","source_description":"n1:n1#0"}],"count":1});
                if rerank {
                    r["rerank"] = json!({"applied": true, "candidates": 1});
                }
                if expand {
                    r["expansion"] = json!({"applied": true, "variants": 2});
                }
                Ok(r)
            }));
            let rt = LcgPassagesStaged {
                t: t.clone(),
                rerank,
                expand,
                belief_aware: false,
            };
            assert_eq!(rt.id(), id);
            let r = rt.retrieve("q", 5).await.unwrap();
            assert_eq!(r.notes, vec!["n1"]);
            assert_eq!(r.model_calls.is_some(), !expand);
            let log = t.log.lock().unwrap();
            assert_eq!(log[0].1["rerank"], rerank);
            assert_eq!(log[0].1["expand"], expand);
            assert_eq!(log[0].1["min_score"], 0.0);
        }
    }

    /// A stage that did not apply must be an error — never first-stage results scored under the
    /// stage's name.
    #[tokio::test]
    async fn an_unapplied_stage_is_a_query_error_not_a_silent_first_stage_score() {
        for resp in [
            json!({"passages":[],"count":0,"rerank":{"applied":false,"candidates":0,"reason":"unavailable"}}),
            json!({"passages":[],"count":0}),
        ] {
            let t = Arc::new(FakeTransport::new(move |_, _| Ok(resp.clone())));
            let rt = LcgPassagesStaged {
                t,
                rerank: true,
                expand: false,
                belief_aware: false,
            };
            let e = rt.retrieve("q", 5).await.expect_err("must fail");
            assert!(e.contains("rerank did not apply"), "{e}");
        }
        // Expansion unapplied while rerank applied still fails.
        let t = Arc::new(FakeTransport::new(|_, _| {
            Ok(json!({"passages":[],"count":0,
                "rerank":{"applied":true,"candidates":1},
                "expansion":{"applied":false,"variants":0,"reason":"not_configured"}}))
        }));
        let rt = LcgPassagesStaged {
            t,
            rerank: true,
            expand: true,
            belief_aware: false,
        };
        let e = rt.retrieve("q", 5).await.expect_err("must fail");
        assert!(
            e.contains("expansion did not apply") && e.contains("not_configured"),
            "{e}"
        );
    }

    /// A rerank over an empty first stage reports `no_candidates`; that is an empty result, not a
    /// stage failure, so it must not count as a failed query.
    #[tokio::test]
    async fn rerank_with_no_candidates_is_an_empty_result_not_a_failed_query() {
        let t = Arc::new(FakeTransport::new(|_, _| {
            Ok(json!({"passages":[],"count":0,
                "rerank":{"applied":false,"candidates":0,"reason":"no_candidates"}}))
        }));
        let rt = LcgPassagesStaged {
            t,
            rerank: true,
            expand: false,
            belief_aware: false,
        };
        let r = rt
            .retrieve("q", 5)
            .await
            .expect("empty result, not an error");
        assert!(r.notes.is_empty());
    }

    #[test]
    fn service_args_pass_reranker_and_expander_endpoints() {
        let o = ServiceOpts {
            reranker_uds: Some("/r.sock".into()),
            expander_http: Some("http://llm".into()),
            ..Default::default()
        };
        assert_eq!(
            service_args(&o),
            vec!["--reranker-uds", "/r.sock", "--expander-http", "http://llm"]
        );
    }

    fn map() -> Arc<IngestMap> {
        let mut m = IngestMap::default();
        m.episode_note.insert("ep1".into(), "note-a".into());
        m.episode_note.insert("ep2".into(), "note-b".into());
        m.entity_notes
            .insert("e1".into(), ["note-b".to_string()].into_iter().collect());
        Arc::new(m)
    }

    /// Issue #787: the service returns no `episodes` on fact reads; provenance is
    /// `belief.producing_episode_uuids`, which is only present when a belief param is sent — so the
    /// default configuration must send `believed_only: false` (annotate, don't filter).
    #[tokio::test]
    async fn facts_are_mapped_through_belief_provenance_and_default_config_annotates() {
        let t = Arc::new(FakeTransport::new(|m, _| match m {
            "knowledge_find_entities" => Ok(json!({"nodes":[]})),
            "knowledge_find_relationships" => Ok(json!({"edges":[
                {"uuid":"f1","fact":"F","episode_uuids":[],
                 "belief":{"believed":true,"producing_episode_uuids":["ep1"]}}]})),
            other => Err(format!("unexpected {other}")),
        }));
        let rt = LcgEntitiesFacts {
            t: t.clone(),
            map: map(),
            belief: false,
        };
        let r = rt.retrieve("q", 5).await.unwrap();
        assert_eq!(r.notes, vec!["note-a"]);
        assert_eq!(r.lookup_calls, 0, "no fallback lookup needed");
        let log = t.log.lock().unwrap();
        let fact_call = log
            .iter()
            .find(|(m, _)| m == "knowledge_find_relationships")
            .unwrap();
        assert_eq!(fact_call.1["believed_only"], false);
    }

    #[tokio::test]
    async fn entities_facts_interleave_and_belief_flag() {
        let t = Arc::new(FakeTransport::new(|m, _| match m {
            "knowledge_find_entities" => {
                Ok(json!({"nodes":[{"uuid":"e1","name":"E","summary":"s"}]}))
            }
            "knowledge_find_relationships" => {
                Ok(json!({"edges":[{"uuid":"f1","fact":"F","episodes":["ep1"]}]}))
            }
            other => Err(format!("unexpected {other}")),
        }));
        let rt = LcgEntitiesFacts {
            t: t.clone(),
            map: map(),
            belief: true,
        };
        assert_eq!(rt.id(), "lcg-entities-facts-belief");
        let r = rt.retrieve("q", 5).await.unwrap();
        assert_eq!(r.notes, vec!["note-b", "note-a"]);
        assert_eq!(r.evidence, vec!["E: s", "F"]);
        assert_eq!(r.lookup_calls, 0);
        let log = t.log.lock().unwrap();
        let fact_call = log
            .iter()
            .find(|(m, _)| m == "knowledge_find_relationships")
            .unwrap();
        assert_eq!(fact_call.1["believed_only"], true);
        let ent_call = log
            .iter()
            .find(|(m, _)| m == "knowledge_find_entities")
            .unwrap();
        assert!(ent_call.1.get("believed_only").is_none());
        assert_eq!(
            ent_call.1["num_results"], 3,
            "k=5 is split across the entity and fact reads (ceil(5/2))"
        );
        assert_eq!(fact_call.1["num_results"], 3);
        assert_eq!(per_read_budget(10), 5);
        assert_eq!(per_read_budget(1), 1);
    }

    #[tokio::test]
    async fn missing_episodes_triggers_counted_fallback_lookup() {
        let t = Arc::new(FakeTransport::new(|m, _| match m {
            "knowledge_find_entities" => Ok(json!({"nodes":[]})),
            "knowledge_find_relationships" => Ok(json!({"edges":[{"uuid":"f1","fact":"F"}]})),
            "knowledge_get_edges_by_uuids" => {
                Ok(json!({"edges":[{"uuid":"f1","episodes":["ep2"]}]}))
            }
            other => Err(format!("unexpected {other}")),
        }));
        let rt = LcgEntitiesFacts {
            t,
            map: map(),
            belief: false,
        };
        let r = rt.retrieve("q", 5).await.unwrap();
        assert_eq!(r.notes, vec!["note-b"]);
        assert_eq!(r.lookup_calls, 1);
    }

    fn fixture() -> Fixture {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("notes")).unwrap();
        std::fs::write(
            d.path().join("manifest.json"),
            r#"{"corpus_version":"v1","notes":[{"id":"old","reference_time":"2026-01-01T00:00:00Z"},{"id":"new"}],
               "supersedes":[{"old_note":"old","new_note":"new","effective_at":"2026-02-01T00:00:00Z"}]}"#,
        )
        .unwrap();
        std::fs::write(d.path().join("notes/old.md"), "# Old\nuse vendor X").unwrap();
        std::fs::write(d.path().join("notes/new.md"), "# New\nuse vendor Y").unwrap();
        std::fs::write(
            d.path().join("questions.jsonl"),
            r#"{"id":"q1","category":"direct","text":"hi","relevant_notes":[{"note":"new"}]}"#,
        )
        .unwrap();
        let f = super::super::fixture::load(d.path()).unwrap();
        std::mem::forget(d);
        f
    }

    fn now() -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339("2026-11-18T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    fn eps() -> HashMap<String, String> {
        HashMap::from([("ep0".to_string(), "old".to_string())])
    }

    fn check(resp: Value, eff: &str) -> Result<SupersedeOutcome, String> {
        check_supersede_response(&resp, "new", "old", eff, now(), &eps())
    }

    const PAST: &str = "2026-02-01T00:00:00Z";

    #[test]
    fn supersede_check_accepts_a_call_that_ended_belief() {
        let o = check(
            json!({"success": true, "superseded_count": 1, "superseded_uuids": ["ep0"]}),
            PAST,
        )
        .unwrap();
        assert_eq!(
            (o.ended, o.already_recorded, o.future_dated),
            (1, false, false)
        );
    }

    #[test]
    fn supersede_check_rejects_empty_and_unsuccessful_responses_naming_the_notes() {
        for resp in [
            json!({}),
            json!({"success": false}),
            json!({"success": true}),
            json!({"success": true, "superseded_count": 1, "superseded_uuids": []}),
        ] {
            let e = check(resp.clone(), PAST).unwrap_err();
            assert!(e.contains("old→new"), "{resp}: {e}");
        }
    }

    #[test]
    fn supersede_check_rejects_zero_episodes_ended() {
        let e = check(
            json!({"success": true, "already_recorded": false, "superseded_count": 0, "superseded_uuids": []}),
            PAST,
        )
        .unwrap_err();
        assert!(e.contains("old→new") && e.contains("0 episodes"), "{e}");
    }

    #[test]
    fn supersede_check_tolerates_replays_and_future_dated_calls() {
        let zero = json!({"success": true, "superseded_count": 0, "superseded_uuids": []});
        let mut replay = zero.clone();
        replay["already_recorded"] = json!(true);
        let o = check(replay, PAST).unwrap();
        assert!(o.already_recorded && o.ended == 0);
        let o = check(zero, "2027-01-01T00:00:00Z").unwrap();
        assert!(o.future_dated && o.ended == 0);
    }

    #[test]
    fn supersede_check_rejects_uuids_that_do_not_map_to_the_superseded_note() {
        let unknown = json!({"success": true, "superseded_count": 1, "superseded_uuids": ["zz"]});
        assert!(check(unknown, PAST).unwrap_err().contains("did not ingest"));
        let mut other = eps();
        other.insert("ep0".into(), "someone-else".into());
        let e = check_supersede_response(
            &json!({"success": true, "superseded_count": 1, "superseded_uuids": ["ep0"]}),
            "new",
            "old",
            PAST,
            now(),
            &other,
        )
        .unwrap_err();
        assert!(e.contains("someone-else"), "{e}");
    }

    #[tokio::test]
    async fn ingest_aborts_when_a_supersede_call_ended_nothing() {
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let t = FakeTransport::new(move |m, _p| match m {
            "knowledge_process_chunk" => {
                let n = counter.fetch_add(1, Ordering::Relaxed);
                Ok(json!({"episode_uuid": format!("ep{n}")}))
            }
            "knowledge_supersede_document" => Ok(json!({})),
            other => Err(format!("unexpected {other}")),
        });
        let e = ingest(&t, &fixture()).await.unwrap_err();
        assert!(e.contains("old→new"), "{e}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_silent_service_times_out_instead_of_hanging() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("s.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        // Accepts the connection, reads nothing back, never answers.
        let _server = tokio::spawn(async move {
            let (_s, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let c = UdsClient::connect(&sock)
            .await
            .unwrap()
            .with_timeout(Duration::from_millis(100));
        let started = Instant::now();
        let e = c.call("knowledge_status", json!({})).await.unwrap_err();
        assert!(e.contains("no response"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn ingest_builds_maps_supersedes_and_builds_indices() {
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c2 = counter.clone();
        let t = FakeTransport::new(move |m, p| match m {
            "knowledge_process_chunk" => {
                let n = c2.fetch_add(1, Ordering::Relaxed);
                assert_eq!(p["group_id"], EVAL_GROUP);
                assert_eq!(p["doc_id"], p["source_file"]);
                Ok(json!({"episode_uuid": format!("ep{n}")}))
            }
            "knowledge_supersede_document" => Ok(
                json!({"success": true, "already_recorded": false, "superseded_count": 1, "superseded_uuids": ["ep0"]}),
            ),
            "knowledge_build_indices" => Ok(json!({})),
            "knowledge_get_entities_by_source" => {
                if p["source"] == "old:" {
                    Ok(
                        json!({"nodes":[{"uuid":"e1","episode_uuids":["ep0"]},{"uuid":"e9","episode_uuids":["ep1"]}]}),
                    )
                } else {
                    Ok(json!({"nodes":[{"uuid":"e2"}]}))
                }
            }
            other => Err(format!("unexpected {other}")),
        });
        let m = ingest(&t, &fixture()).await.unwrap();
        assert_eq!(m.chunks, 2);
        assert_eq!(m.supersessions, 1);
        assert_eq!(m.superseded_episodes, 1);
        assert_eq!(m.supersede_outcomes[0].old_note, "old");
        assert_eq!(m.episode_note["ep0"], "old");
        // e9's episodes belong to note "new", so CONTAINS over-matching must not credit "old".
        assert!(m.entity_notes["e1"].contains("old"));
        assert!(!m.entity_notes.contains_key("e9"));
        assert!(
            m.entity_notes["e2"].contains("new"),
            "no episode_uuids reported → accepted"
        );
        assert_eq!(
            m.unconfirmed_entity_links, 1,
            "the link accepted without episode_uuids is counted, not hidden"
        );
        let log = t.log.lock().unwrap();
        let order: Vec<&str> = log.iter().map(|(m, _)| m.as_str()).collect();
        let sup = order
            .iter()
            .position(|m| *m == "knowledge_supersede_document")
            .unwrap();
        let idx = order
            .iter()
            .position(|m| *m == "knowledge_build_indices")
            .unwrap();
        assert!(sup < idx);
        assert_eq!(log[0].1["reference_time"], "2026-01-01T00:00:00Z");
    }

    fn origin_fixture() -> Fixture {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("notes")).unwrap();
        std::fs::write(
            d.path().join("manifest.json"),
            r#"{"corpus_version":"v2","notes":[{"id":"src","origin":"primary"},{"id":"page","origin":"derived","cites":["src"]},{"id":"plain"}]}"#,
        )
        .unwrap();
        for n in ["src", "page", "plain"] {
            std::fs::write(
                d.path().join(format!("notes/{n}.md")),
                format!("# {n}\nbody"),
            )
            .unwrap();
        }
        std::fs::write(
            d.path().join("questions.jsonl"),
            r#"{"id":"q1","category":"direct","text":"hi","relevant_notes":[{"note":"src"}]}"#,
        )
        .unwrap();
        let f = super::super::fixture::load(d.path()).unwrap();
        std::mem::forget(d);
        f
    }

    #[tokio::test]
    async fn ingest_sends_the_declared_origin_and_nothing_for_undeclared_notes() {
        let t = FakeTransport::new(|m, _| match m {
            "knowledge_process_chunk" => Ok(json!({"episode_uuid": "ep"})),
            "knowledge_build_indices" => Ok(json!({})),
            "knowledge_get_entities_by_source" => Ok(json!({"nodes": []})),
            other => Err(format!("unexpected {other}")),
        });
        ingest(&t, &origin_fixture()).await.unwrap();
        {
            let log = t.log.lock().unwrap();
            let by_note = |n: &str| {
                log.iter()
                    .find(|(m, p)| m == "knowledge_process_chunk" && p["doc_id"] == n)
                    .map(|(_, p)| p.clone())
                    .unwrap()
            };
            assert_eq!(by_note("src")["origin"], "primary");
            assert_eq!(by_note("page")["origin"], "derived");
            assert!(by_note("plain").get("origin").is_none());
        }
        // v1-style fixture: no origin key anywhere.
        let n2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let t2 = FakeTransport::new(move |m, _| match m {
            "knowledge_process_chunk" => {
                let n = n2.fetch_add(1, Ordering::Relaxed);
                Ok(json!({"episode_uuid": format!("ep{n}")}))
            }
            "knowledge_supersede_document" => Ok(
                json!({"success": true, "already_recorded": false, "superseded_count": 1, "superseded_uuids": ["ep0"]}),
            ),
            _ => Ok(json!({"nodes": []})),
        });
        ingest(&t2, &fixture()).await.unwrap();
        assert!(t2
            .log
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == "knowledge_process_chunk")
            .all(|(_, p)| p.get("origin").is_none()));
    }

    #[tokio::test]
    async fn a_cassette_miss_aborts_ingest_naming_note_and_chunk() {
        // FR-023: with a replayed cassette that lacks an entry (changed corpus), the service
        // returns an error from knowledge_process_chunk; ingest must stop, not fall back.
        let t = FakeTransport::new(|m, p| match m {
            "knowledge_process_chunk" if p["doc_id"] == "new" => {
                Err("cassette miss: no recorded LLM response for this request".into())
            }
            "knowledge_process_chunk" => Ok(json!({"episode_uuid": "ep"})),
            other => Err(format!("unexpected {other}")),
        });
        let e = ingest(&t, &fixture()).await.unwrap_err();
        assert!(
            e.contains("'new'") && e.contains("chunk 0") && e.contains("cassette miss"),
            "{e}"
        );
        let calls = t.log.lock().unwrap().len();
        assert_eq!(calls, 2, "no further calls after the miss: {calls}");
    }

    #[tokio::test]
    async fn ingest_failure_names_the_note() {
        let t = FakeTransport::new(|_, _| Err("boom".into()));
        let e = ingest(&t, &fixture()).await.unwrap_err();
        assert!(e.contains("'old'") && e.contains("boom"), "{e}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn service_that_dies_at_startup_fails_fast_with_its_stderr() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("fake-service");
        std::fs::write(
            &bin,
            "#!/bin/sh\necho 'embedder unreachable: boom' >&2\nexit 3\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let o = ServiceOpts {
            bin,
            embedder_http: Some("http://127.0.0.1:1".into()),
            ..Default::default()
        };
        let t0 = Instant::now();
        let e = match spawn_service(&o).await {
            Err(e) => e,
            Ok(_) => panic!("expected startup failure"),
        };
        assert!(
            t0.elapsed() < Duration::from_secs(20),
            "must not wait out the deadline"
        );
        assert!(
            e.contains("exited during startup") && e.contains("embedder unreachable: boom"),
            "{e}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn uds_client_round_trips_and_skips_progress_lines() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("s.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let mut r = BufReader::new(s);
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).await.unwrap() == 0 {
                    break;
                }
                let req: Value = serde_json::from_str(&line).unwrap();
                let id = req["id"].clone();
                let out = if req["method"] == "fail" {
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-1,"message":"nope"}})
                } else {
                    json!({"jsonrpc":"2.0","id":id,"result":{"echo":req["method"]}})
                };
                let w = r.get_mut();
                w.write_all(b"{\"type\":\"progress\",\"n\":1}\n")
                    .await
                    .unwrap();
                w.write_all(format!("{out}\n").as_bytes()).await.unwrap();
            }
        });
        let c = UdsClient::connect(&path).await.unwrap();
        assert_eq!(c.call("hello", json!({})).await.unwrap()["echo"], "hello");
        assert!(c
            .call("fail", json!({}))
            .await
            .unwrap_err()
            .contains("nope"));
    }

    #[test]
    fn ingest_concurrency_flag_values_are_validated() {
        assert_eq!(parse_ingest_concurrency("1").unwrap(), 1);
        assert_eq!(parse_ingest_concurrency("8").unwrap(), 8);
        for bad in ["0", "-1", "abc", "", "1.5"] {
            let e = parse_ingest_concurrency(bad).unwrap_err();
            assert!(
                e.contains("--ingest-concurrency") && e.contains(&format!("'{bad}'")),
                "{e}"
            );
        }
    }

    #[test]
    fn replay_forces_sequential_ingest_and_says_so() {
        assert_eq!(effective_ingest_concurrency(4, false), (4, None));
        assert_eq!(effective_ingest_concurrency(1, true), (1, None));
        let (n, note) = effective_ingest_concurrency(4, true);
        assert_eq!(n, 1);
        assert!(note.unwrap().contains("--ingest-concurrency 4"));
    }

    #[test]
    fn ordered_path_keeps_n_under_replay_and_pool_path_does_not() {
        assert_eq!(effective_ingest_concurrency_for(4, true, true), (4, None));
        assert_eq!(effective_ingest_concurrency_for(8, false, true), (8, None));
        assert_eq!(effective_ingest_concurrency_for(0, true, true), (1, None));
        let (n, note) = effective_ingest_concurrency_for(4, true, false);
        assert_eq!(n, 1);
        assert!(note.is_some());
    }

    /// Answers `knowledge_process_batch` like the service: one result per item, in order, with a
    /// chosen item failing. Records each batch's item chunk ids and `extraction_concurrency`.
    struct BatchTransport {
        fail_chunk: Option<&'static str>,
        batches: std::sync::Mutex<Vec<(Vec<String>, Value)>>,
        chunk_calls: AtomicUsize,
    }

    impl RpcTransport for BatchTransport {
        fn call<'a>(&'a self, m: &'a str, p: Value) -> BoxFuture<'a, Result<Value, String>> {
            Box::pin(async move {
                match m {
                    "knowledge_process_batch" => {
                        let items = p["items"].as_array().unwrap();
                        let ids: Vec<String> = items
                            .iter()
                            .map(|i| {
                                assert_eq!(i["kind"], "chunk");
                                i["params"]["chunk_id"].as_str().unwrap().to_string()
                            })
                            .collect();
                        let out: Vec<Value> = ids
                            .iter()
                            .enumerate()
                            .map(|(k, id)| {
                                if Some(id.as_str()) == self.fail_chunk {
                                    json!({"index": k, "kind": "chunk", "status": "error",
                                           "error": {"code": -32000, "message": "boom"}})
                                } else {
                                    json!({"index": k, "kind": "chunk", "status": "ok",
                                           "result": {"episode_uuid": format!("ep-{id}")}})
                                }
                            })
                            .collect();
                        self.batches
                            .lock()
                            .unwrap()
                            .push((ids, p["extraction_concurrency"].clone()));
                        Ok(json!({"success": true, "items": out}))
                    }
                    "knowledge_process_chunk" => {
                        self.chunk_calls.fetch_add(1, Ordering::SeqCst);
                        Ok(json!({}))
                    }
                    "knowledge_get_entities_by_source" => Ok(json!({"nodes": []})),
                    _ => Ok(json!({})),
                }
            })
        }
    }

    fn batch_transport(fail_chunk: Option<&'static str>) -> BatchTransport {
        BatchTransport {
            fail_chunk,
            batches: std::sync::Mutex::new(Vec::new()),
            chunk_calls: AtomicUsize::new(0),
        }
    }

    #[tokio::test]
    async fn ordered_ingest_sends_manifest_order_in_batches() {
        let fx = many_fixture(5);
        let t = batch_transport(None);
        let m = ingest_ordered(&t, &fx, 4, 2).await.unwrap();
        assert_eq!(m.chunks, 5);
        assert_eq!(m.extraction_requests, 5);
        assert_eq!(
            m.episode_note.get("ep-n3#0").map(String::as_str),
            Some("n3")
        );
        assert_eq!(
            t.chunk_calls.load(Ordering::SeqCst),
            0,
            "no pool-path calls"
        );
        let batches = t.batches.lock().unwrap();
        let ids: Vec<Vec<String>> = batches.iter().map(|(ids, _)| ids.clone()).collect();
        assert_eq!(
            ids,
            vec![
                vec!["n0#0".to_string(), "n1#0".to_string()],
                vec!["n2#0".to_string(), "n3#0".to_string()],
                vec!["n4#0".to_string()],
            ]
        );
        assert!(batches.iter().all(|(_, n)| *n == json!(4)));
    }

    #[tokio::test]
    async fn ordered_ingest_fails_on_a_failed_item_naming_it() {
        let fx = many_fixture(3);
        let t = batch_transport(Some("n1#0"));
        let e = ingest_ordered(&t, &fx, 4, 128).await.unwrap_err();
        assert!(e.contains("'n1' chunk 0") && e.contains("boom"), "{e}");
    }

    #[test]
    fn ordered_batch_timeout_scales_with_batch_size() {
        assert_eq!(ordered_batch_timeout(1), RPC_TIMEOUT);
        assert!(ordered_batch_timeout(128) > RPC_TIMEOUT * 10);
    }

    // ---- #900: --ingest-concurrency -------------------------------------------------------

    use std::sync::atomic::AtomicUsize;

    /// A corpus of `k` single-chunk notes (`n0` … `n{k-1}`), no supersessions.
    fn many_fixture(k: usize) -> Fixture {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("notes")).unwrap();
        let notes: Vec<String> = (0..k).map(|i| format!(r#"{{"id":"n{i}"}}"#)).collect();
        std::fs::write(
            d.path().join("manifest.json"),
            format!(
                r#"{{"corpus_version":"v1","notes":[{}],"supersedes":[]}}"#,
                notes.join(",")
            ),
        )
        .unwrap();
        for i in 0..k {
            std::fs::write(
                d.path().join(format!("notes/n{i}.md")),
                format!("# N{i}\nbody {i}"),
            )
            .unwrap();
        }
        std::fs::write(
            d.path().join("questions.jsonl"),
            r#"{"id":"q1","category":"direct","text":"hi","relevant_notes":[{"note":"n0"}]}"#,
        )
        .unwrap();
        let f = super::super::fixture::load(d.path()).unwrap();
        std::mem::forget(d);
        f
    }

    /// Transport whose `knowledge_process_chunk` calls take `delay(chunk_index)` ms, track how many
    /// are in flight at once, and can be made to fail for chosen notes.
    struct DelayTransport {
        delay: Box<dyn Fn(usize) -> u64 + Send + Sync>,
        fail_notes: Vec<&'static str>,
        in_flight: AtomicUsize,
        peak: AtomicUsize,
        chunk_calls_started: AtomicUsize,
        chunk_calls_finished: AtomicUsize,
        /// Chunk calls finished at the moment each non-chunk call started.
        finished_at_pass_start: std::sync::Mutex<Vec<(String, usize)>>,
        /// Chunk calls still in flight at the moment each non-chunk call started.
        in_flight_at_pass_start: std::sync::Mutex<Vec<usize>>,
    }

    impl DelayTransport {
        fn new(delay: impl Fn(usize) -> u64 + Send + Sync + 'static) -> Self {
            Self {
                delay: Box::new(delay),
                fail_notes: Vec::new(),
                in_flight: AtomicUsize::new(0),
                peak: AtomicUsize::new(0),
                chunk_calls_started: AtomicUsize::new(0),
                chunk_calls_finished: AtomicUsize::new(0),
                finished_at_pass_start: std::sync::Mutex::new(Vec::new()),
                in_flight_at_pass_start: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl RpcTransport for DelayTransport {
        fn call<'a>(&'a self, m: &'a str, p: Value) -> BoxFuture<'a, Result<Value, String>> {
            Box::pin(async move {
                if m != "knowledge_process_chunk" {
                    self.finished_at_pass_start.lock().unwrap().push((
                        m.to_string(),
                        self.chunk_calls_finished.load(Ordering::SeqCst),
                    ));
                    self.in_flight_at_pass_start
                        .lock()
                        .unwrap()
                        .push(self.in_flight.load(Ordering::SeqCst));
                    return match m {
                        "knowledge_get_entities_by_source" => Ok(json!({"nodes": []})),
                        _ => Ok(json!({})),
                    };
                }
                self.chunk_calls_started.fetch_add(1, Ordering::SeqCst);
                let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak.fetch_max(now, Ordering::SeqCst);
                // Decrement even if this future is dropped mid-sleep.
                struct Dec<'a>(&'a AtomicUsize);
                impl Drop for Dec<'_> {
                    fn drop(&mut self) {
                        self.0.fetch_sub(1, Ordering::SeqCst);
                    }
                }
                let _dec = Dec(&self.in_flight);
                let chunk_id = p["chunk_id"].as_str().unwrap().to_string();
                let idx: usize = chunk_id[1..chunk_id.find('#').unwrap()].parse().unwrap();
                tokio::time::sleep(Duration::from_millis((self.delay)(idx))).await;
                self.chunk_calls_finished.fetch_add(1, Ordering::SeqCst);
                if self.fail_notes.iter().any(|n| p["doc_id"] == *n) {
                    return Err(format!("boom on {chunk_id}"));
                }
                Ok(json!({"episode_uuid": format!("ep-{chunk_id}")}))
            })
        }
    }

    #[tokio::test]
    async fn concurrency_four_keeps_four_calls_in_flight_and_is_faster() {
        let fx = many_fixture(16);
        let seq = DelayTransport::new(|_| 40);
        let t0 = Instant::now();
        ingest_with(&seq, &fx, 1).await.unwrap();
        let seq_elapsed = t0.elapsed();
        assert_eq!(seq.peak.load(Ordering::SeqCst), 1);

        let par = DelayTransport::new(|_| 40);
        let t0 = Instant::now();
        let m = ingest_with(&par, &fx, 4).await.unwrap();
        let par_elapsed = t0.elapsed();
        assert_eq!(par.peak.load(Ordering::SeqCst), 4, "exactly 4 in flight");
        assert_eq!(m.chunks, 16);
        // Ideal is 25%; allow generous slack for a loaded CI host.
        assert!(
            par_elapsed < seq_elapsed.mul_f64(0.6),
            "N=4 took {par_elapsed:?} vs N=1 {seq_elapsed:?}"
        );
    }

    #[tokio::test]
    async fn default_ingest_is_sequential() {
        let fx = many_fixture(6);
        let t = DelayTransport::new(|_| 5);
        ingest(&t, &fx).await.unwrap();
        assert_eq!(t.peak.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn concurrency_above_the_chunk_count_is_fine() {
        let fx = many_fixture(3);
        let t = DelayTransport::new(|_| 20);
        let m = ingest_with(&t, &fx, 50).await.unwrap();
        assert_eq!(m.chunks, 3);
        assert_eq!(t.peak.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn out_of_order_completion_gives_the_same_map_as_sequential() {
        let fx = many_fixture(12);
        let seq = ingest_with(&DelayTransport::new(|_| 1), &fx, 1)
            .await
            .unwrap();
        // Later chunks finish first.
        let t = DelayTransport::new(|i| (12 - i as u64) * 6);
        let par = ingest_with(&t, &fx, 4).await.unwrap();
        assert_eq!(t.peak.load(Ordering::SeqCst), 4);
        assert_eq!(par.episode_note, seq.episode_note);
        assert_eq!(par.chunks, seq.chunks);
        assert_eq!(par.rpc_calls, seq.rpc_calls);
        assert_eq!(par.extraction_requests, seq.extraction_requests);
        assert_eq!(par.episode_note["ep-n7#0"], "n7");
    }

    #[tokio::test]
    async fn later_passes_start_only_after_every_chunk_has_finished() {
        let fx = many_fixture(10);
        let t = DelayTransport::new(|i| (10 - i as u64) * 4);
        ingest_with(&t, &fx, 4).await.unwrap();
        let at = t.finished_at_pass_start.lock().unwrap();
        assert!(!at.is_empty());
        assert!(
            at.iter().all(|(_, finished)| *finished == 10),
            "a pass began before the last chunk finished: {at:?}"
        );
        assert!(t
            .in_flight_at_pass_start
            .lock()
            .unwrap()
            .iter()
            .all(|n| *n == 0));
    }

    #[tokio::test]
    async fn a_failed_chunk_at_n4_names_note_and_chunk_and_stops_new_calls() {
        let fx = many_fixture(24);
        let mut t = DelayTransport::new(|_| 10);
        t.fail_notes = vec!["n2"];
        let e = ingest_with(&t, &fx, 4).await.unwrap_err();
        assert!(
            e.contains("'n2'") && e.contains("chunk 0") && e.contains("boom"),
            "{e}"
        );
        let started = t.chunk_calls_started.load(Ordering::SeqCst);
        // Chunks 0..=2 were needed to reach the failure, plus at most the refills for the
        // results folded before it; nothing like the full 24.
        assert!(
            started <= 3 + 4,
            "calls kept starting after the failure: {started}"
        );
        // The run does not return while its calls are still running.
        assert_eq!(t.in_flight.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn concurrent_failures_report_the_earliest_chunk_in_manifest_order() {
        let fx = many_fixture(8);
        let mut t = DelayTransport::new(|i| if i == 5 { 1 } else { 30 });
        // n5 fails first in time, n3 later; both are in flight together at N=8.
        t.fail_notes = vec!["n3", "n5"];
        let e = ingest_with(&t, &fx, 8).await.unwrap_err();
        assert!(e.contains("'n3'"), "earliest in manifest order wins: {e}");
    }

    #[cfg(unix)]
    struct EchoServer {
        accepted: Arc<AtomicUsize>,
        _dir: tempfile::TempDir,
        path: PathBuf,
    }

    /// Accepts any number of connections. `fail` answers with a service error, `hang` never
    /// answers, anything else echoes after 30 ms.
    #[cfg(unix)]
    fn echo_server() -> EchoServer {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let acc = accepted.clone();
        tokio::spawn(async move {
            loop {
                let (s, _) = listener.accept().await.unwrap();
                acc.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut r = BufReader::new(s);
                    loop {
                        let mut line = String::new();
                        if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                            break;
                        }
                        let req: Value = serde_json::from_str(&line).unwrap();
                        let id = req["id"].clone();
                        let out = match req["method"].as_str().unwrap() {
                            "hang" => continue,
                            "fail" => {
                                json!({"jsonrpc":"2.0","id":id,"error":{"code":-1,"message":"nope"}})
                            }
                            m => {
                                tokio::time::sleep(Duration::from_millis(30)).await;
                                json!({"jsonrpc":"2.0","id":id,"result":{"echo":m}})
                            }
                        };
                        r.get_mut()
                            .write_all(format!("{out}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                });
            }
        });
        EchoServer {
            accepted,
            _dir: dir,
            path,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pool_never_opens_more_than_n_connections_and_reuses_them() {
        let srv = echo_server();
        let pool = UdsPool::new(&srv.path, 3);
        let calls: Vec<_> = (0..9).map(|_| pool.call("ping", json!({}))).collect();
        for r in futures::future::join_all(calls).await {
            assert_eq!(r.unwrap()["echo"], "ping");
        }
        assert_eq!(srv.accepted.load(Ordering::SeqCst), 3);
        assert_eq!(pool.idle_connections(), 3);
        // A later call reuses a parked connection instead of dialling a fourth.
        pool.call("ping", json!({})).await.unwrap();
        assert_eq!(srv.accepted.load(Ordering::SeqCst), 3);
    }

    #[cfg(unix)]
    #[test]
    fn pool_call_timeout_scales_with_concurrency_over_the_sidecar_pool() {
        // One connection, and up to the sidecar pool size, keep the plain timeout.
        assert_eq!(pool_call_timeout(1), RPC_TIMEOUT);
        assert_eq!(pool_call_timeout(SERVICE_SIDECAR_POOL), RPC_TIMEOUT);
        // 12 calls over 4 slots: a call can queue behind two rounds, so three times the budget.
        assert_eq!(pool_call_timeout(12), RPC_TIMEOUT * 3);
        assert_eq!(pool_call_timeout(5), RPC_TIMEOUT * 2);
        // Never below the plain timeout, and never decreasing in N.
        assert_eq!(pool_call_timeout(0), RPC_TIMEOUT);
        let mut prev = Duration::ZERO;
        for n in 1..=64 {
            let t = pool_call_timeout(n);
            assert!(t >= prev && t >= RPC_TIMEOUT);
            prev = t;
        }
        // The pool applies it by default; an explicit override still wins.
        let p = UdsPool::new(Path::new("/nonexistent.sock"), 12);
        assert_eq!(p.call_timeout(), RPC_TIMEOUT * 3);
        let p = p.with_timeout(Duration::from_secs(5));
        assert_eq!(p.call_timeout(), Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pool_retires_a_connection_after_a_failed_or_cancelled_call() {
        let srv = echo_server();
        let pool = UdsPool::new(&srv.path, 2).with_timeout(Duration::from_millis(150));
        pool.call("ping", json!({})).await.unwrap();
        assert_eq!(pool.idle_connections(), 1);
        // A service error: that connection is dropped, not parked.
        assert!(pool
            .call("fail", json!({}))
            .await
            .unwrap_err()
            .contains("nope"));
        assert_eq!(pool.idle_connections(), 0);
        // A timeout (the response may still arrive later): likewise.
        pool.call("ping", json!({})).await.unwrap();
        assert!(pool
            .call("hang", json!({}))
            .await
            .unwrap_err()
            .contains("no response"));
        assert_eq!(pool.idle_connections(), 0);
        // A dropped (cancelled) future is retired too.
        pool.call("ping", json!({})).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_millis(5), pool.call("ping", json!({}))).await;
        assert_eq!(pool.idle_connections(), 0);
        // And the pool still works.
        assert_eq!(pool.call("ping", json!({})).await.unwrap()["echo"], "ping");
    }
}
