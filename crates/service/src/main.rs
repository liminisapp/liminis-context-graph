mod cli;
mod connection;
mod mcp;
mod migration;
#[cfg(unix)]
mod sigterm_diag;
mod sink;
mod stages;
#[cfg(unix)]
mod tcp;
// Shared by the connection layer, which also compiles on Windows; only Unix ever runs it.
#[cfg_attr(windows, allow(dead_code))]
mod tcp_auth;
mod transport;

use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use cli::{CliMode, EmbedderFlag, ExtractorFlag};
use lcg_core::{
    anthropic_config::{
        present_gateway_settings, token_defers_to_local_extractor, AnthropicCliArgs,
        AnthropicEndpointConfig, DEFAULT_ANTHROPIC_URL,
    },
    app_state::AppState,
    cassette::{CassetteWriter, RecordingExtractor, ReplayingExtractor},
    db::Db,
    embedder::{
        is_auth_error, is_transport_error, redact_url_userinfo, resolve_embedding_api_key,
        InstructionConfig, OaiEmbedder, UnconfiguredEmbedder, EMBEDDER_UNREACHABLE_DEGRADED_REASON,
    },
    env::lcg_env_var,
    error::Error as CoreError,
    extraction_failures::{
        ExtractionFailureSink, ExtractionFailureWriter, DEFAULT_MAX_BYTES_PER_FILE,
    },
    extractor::{Extractor, OaiExtractor, UnconfiguredExtractor},
    handlers,
    llm_router::LlmRouter,
    telemetry::{now_ms, TeeSink, TelemetryEvent, TelemetrySink},
};
use rmcp::ServiceExt;
#[cfg(unix)]
use tokio::signal::unix::{signal, SignalKind};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::Notify,
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

/// Serves one client connection. Generic over the stream so the same loop runs over a Unix socket
/// or a Windows named pipe (`transport`, #581). The loop itself lives in [`connection`].
async fn handle_connection<S>(
    stream: S,
    state: Arc<AppState>,
    shutdown_notify: Arc<Notify>,
    gate: Option<connection::AuthGate>,
) where
    S: AsyncRead + AsyncWrite + connection::PeerProbe + Send + 'static,
{
    let parent = state.cancel_token.clone();
    connection::handle_connection_with(
        stream,
        parent,
        move |req, cancel, tx| handlers::dispatch_cancellable(req, Arc::clone(&state), tx, cancel),
        shutdown_notify,
        lcg_core::request_limits::request_line_max_bytes(),
        gate,
    )
    .await;
}

/// Fans `telemetry_sink` out to also feed the `<cassette>.failures.jsonl` sidecar (#306
/// FR-001) for a `LCG_RECORD_LLM` cassette at `cassette_path`. `TelemetryEvent::ExtractionFailure`
/// is emitted from inside `AnthropicExtractor`/`OaiExtractor` themselves — a layer
/// `RecordingExtractor` (which only ever observes the whole `extract()` call's success value)
/// cannot see — so the combined sink must be passed to the *leaf* extractor's constructor, not
/// installed on `RecordingExtractor`.
fn recording_sink(
    telemetry_sink: &Arc<dyn TelemetrySink>,
    cassette_path: &str,
) -> Result<Arc<dyn TelemetrySink>, CoreError> {
    let failure_writer = ExtractionFailureWriter::open(cassette_path, DEFAULT_MAX_BYTES_PER_FILE)?;
    Ok(Arc::new(TeeSink::new(vec![
        Arc::clone(telemetry_sink),
        Arc::new(ExtractionFailureSink::new(failure_writer)) as Arc<dyn TelemetrySink>,
    ])))
}

/// A resolved embedder transport, ready to probe or to build the final embedder against once a
/// dimension is known. Shared between `resolve_and_probe_embedder` and `bootstrap_app_state`'s
/// post-probe embedder construction.
enum ResolvedTransport {
    Http(String),
    #[cfg(unix)]
    Uds(String),
}

/// Outcome of one attempt to resolve the embedder transport and probe it. Three-way rather than a
/// plain `Result` so callers (the bounded retry loop in `bootstrap_app_state`, issue #499 FR-002)
/// can distinguish "will never work" (`Fatal`, e.g. a malformed `--embedder-http` URL or a
/// rejected credential — never retried, in either launch mode) from "not reachable yet"
/// (`Retryable`, e.g. a UDS socket file that doesn't exist yet or a transport-classified probe
/// failure — retried only in standalone `--mcp-stdio` mode per FR-002/FR-004).
enum ProbeOutcome {
    Ready {
        resolved: ResolvedTransport,
        embedding_dim: usize,
        embedding_model_probed: String,
        embedding_api_key: Option<String>,
        /// The embedder's role-support advertisement (#790); `None` if it advertised nothing.
        advert: Option<lcg_core::EmbedderAdvert>,
    },
    Fatal(String),
    Retryable(String),
}

/// Resolves the embedder transport (CLI flag > default UDS path > `LCG_EMBEDDING_URL` env >
/// error, FR-003/FR-004/FR-007) and runs the startup probe once. Re-checks transport resolution
/// (UDS socket existence, `LCG_EMBEDDING_URL`) on every call rather than caching it from a first
/// attempt: the socket file itself may not exist until the sidecar finishes binding, which is
/// plausibly the *more* common shape of the sidecar/lcg simultaneous-launch race (issue #499) than
/// an already-existing-but-not-yet-accepting socket — so the retry loop in `bootstrap_app_state`
/// must re-run this whole sequence, not just re-probe an already-resolved transport.
async fn resolve_and_probe_embedder(
    cli_uds: Option<&str>,
    cli_http: Option<&str>,
    embedder_model: &str,
    embedding_dim_override: Option<usize>,
) -> ProbeOutcome {
    #[cfg(unix)]
    const DEFAULT_UDS_PATH: &str = "/tmp/liminis-inference.sock";

    let resolved = if let Some(uds_path) = cli_uds {
        // FR-010: validate socket exists at startup
        #[cfg(unix)]
        {
            if !std::path::Path::new(uds_path).exists() {
                return ProbeOutcome::Retryable(format!(
                    "UDS socket not found at {uds_path}. \
                     Ensure the liminis-inference sidecar is running."
                ));
            }
            ResolvedTransport::Uds(uds_path.to_string())
        }
        #[cfg(not(unix))]
        {
            let _ = uds_path;
            return ProbeOutcome::Fatal(
                "--embedder-uds is only supported on Unix platforms".to_string(),
            );
        }
    } else if let Some(http_url) = cli_http {
        // FR-011: validate URL format — must have a scheme and a non-empty host.
        let host_part = http_url
            .strip_prefix("https://")
            .or_else(|| http_url.strip_prefix("http://"));
        if host_part.map(|h| h.is_empty()).unwrap_or(true) {
            return ProbeOutcome::Fatal(format!(
                "Invalid --embedder-http URL: {http_url:?}. \
                 Must start with http:// or https:// and include a host."
            ));
        }
        ResolvedTransport::Http(http_url.to_string())
    } else {
        // No CLI flag — apply default resolution order
        #[cfg(unix)]
        if std::path::Path::new(DEFAULT_UDS_PATH).exists() {
            ResolvedTransport::Uds(DEFAULT_UDS_PATH.to_string())
        } else if let Ok(url) = lcg_env_var("LCG_EMBEDDING_URL", "GRAPHITI_EMBEDDING_URL") {
            ResolvedTransport::Http(url)
        } else {
            return ProbeOutcome::Retryable(format!(
                "No embedder configured: default UDS socket {DEFAULT_UDS_PATH} not found and \
                 LCG_EMBEDDING_URL is not set. Pass --embedder-uds or --embedder-http, or \
                 start the liminis-inference sidecar."
            ));
        }
        #[cfg(not(unix))]
        {
            // Non-Unix: fall back to HTTP only
            if let Ok(url) = lcg_env_var("LCG_EMBEDDING_URL", "GRAPHITI_EMBEDDING_URL") {
                ResolvedTransport::Http(url)
            } else {
                ResolvedTransport::Http("http://127.0.0.1:8765/v1/embeddings".to_string())
            }
        }
    };

    // Resolved once (HTTP only — FR-005: UDS never performs key lookup or credential
    // attachment, so resolution is skipped entirely for that transport, which also avoids
    // firing GRAPHITI_EMBEDDING_API_KEY's deprecation notice for a variable that would have no
    // effect on a UDS-configured setup) and applied identically to both the probe and final
    // embedder constructions (issue #497) — a partial application would authenticate one but
    // not the other, surfacing as "probe succeeds, every real embed call 401s."
    let embedding_api_key = match &resolved {
        ResolvedTransport::Http(url) => resolve_embedding_api_key(url),
        #[cfg(unix)]
        ResolvedTransport::Uds(_) => None,
    };

    // ── Probe (before DB open) so a misconfigured embedder fails fast at startup rather than
    // on the first embed request (FR-010/FR-011) — or, in standalone --mcp-stdio mode, so the
    // caller's retry loop can distinguish "not up yet" from "never will be" (issue #499).
    let probe_embedder = match &resolved {
        ResolvedTransport::Http(url) => {
            match OaiEmbedder::new_http(url.clone(), embedder_model.to_string(), 1) {
                Ok(e) => e.with_api_key(embedding_api_key.clone()),
                Err(e) => return ProbeOutcome::Fatal(format!("invalid embedder config: {e}")),
            }
        }
        #[cfg(unix)]
        ResolvedTransport::Uds(path) => {
            match OaiEmbedder::new_uds(path.clone(), embedder_model.to_string(), 1) {
                Ok(e) => e,
                Err(e) => return ProbeOutcome::Fatal(format!("invalid embedder config: {e}")),
            }
        }
    };

    let (transport_label, endpoint) = probe_embedder.transport_info();
    // Redaction substring for the raw configured URL (FR-007) — transport_info() already
    // redacts `endpoint` above, but a wrapped reqwest::Error's Display can independently
    // echo the raw URL, so error-message sites below scrub the same substring separately.
    let url_scrub = match &resolved {
        ResolvedTransport::Http(url) => redact_url_userinfo(url).1,
        #[cfg(unix)]
        ResolvedTransport::Uds(_) => None,
    };
    let scrub_url = |msg: String| -> String {
        match &url_scrub {
            Some(userinfo) => msg.replace(userinfo.as_str(), ""),
            None => msg,
        }
    };

    match probe_embedder.probe().await {
        Ok(lcg_core::EmbedderInfo {
            dim: embedding_dim,
            model: embedding_model_probed,
            advert,
        }) => {
            eprintln!(
                "embedder: transport={transport_label}, endpoint={endpoint}, dim={embedding_dim}"
            );
            ProbeOutcome::Ready {
                resolved,
                embedding_dim,
                embedding_model_probed,
                embedding_api_key,
                advert,
            }
        }
        Err(e) if is_transport_error(&e) => {
            // FR-011/#499 FR-002: a transport/connectivity failure is always fatal on the
            // socket-service path (FR-001); on standalone --mcp-stdio it's retried with bounded
            // backoff before the caller decides to degrade instead. LCG_EMBEDDING_DIM cannot
            // override an unreachable embedder either way.
            ProbeOutcome::Retryable(scrub_url(format!(
                "embedder unreachable at startup: {e}. \
                 Ensure the embedder sidecar is running before starting liminis-context-graph."
            )))
        }
        Err(e) if is_auth_error(&e) => {
            // FR-008: an authentication failure (401/403) is always fatal at startup and is
            // never bypassable via LCG_EMBEDDING_DIM — a dimension override cannot paper over
            // a rejected credential. Not retried in either launch mode (issue #499).
            ProbeOutcome::Fatal(scrub_url(format!(
                "embedder authentication failed at startup: {e}. \
                 Check LCG_EMBEDDING_API_KEY (or GRAPHITI_EMBEDDING_API_KEY / OPENAI_API_KEY) \
                 against the configured embedder endpoint's expected credential."
            )))
        }
        Err(e) => {
            // Non-transport, non-auth probe failure (e.g., unexpected response shape). Not
            // retried (issue #499 scope is limited to transport-classified failures).
            // LCG_EMBEDDING_DIM can override this per FR-008.
            if let Some(dim) = embedding_dim_override {
                eprintln!(
                    "{}",
                    scrub_url(format!(
                        "liminis-context-graph: embedder probe failed ({e}), \
                         using LCG_EMBEDDING_DIM={dim} override"
                    ))
                );
                ProbeOutcome::Ready {
                    resolved,
                    embedding_dim: dim,
                    embedding_model_probed: embedder_model.to_string(),
                    embedding_api_key,
                    advert: None,
                }
            } else {
                ProbeOutcome::Fatal(scrub_url(format!(
                    "embedder probe failed and LCG_EMBEDDING_DIM is not set: {e}"
                )))
            }
        }
    }
}

/// Bounded retry ceiling for the embedder probe in standalone `--mcp-stdio` mode (issue #499
/// FR-002/SC-003): long enough to absorb typical sidecar process-spawn + socket-bind timing
/// (sub-second to low-single-digit seconds), short enough to stay well under typical MCP client
/// initialize timeouts (commonly 10s+). Not applied on the socket-service path at all (FR-001) —
/// see `bootstrap_app_state`'s `allow_embedder_degrade` parameter.
const EMBEDDER_RETRY_CEILING: Duration = Duration::from_secs(5);
const EMBEDDER_RETRY_INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const EMBEDDER_RETRY_MAX_BACKOFF: Duration = Duration::from_secs(1);

/// Startup log for the dedup mode and its configuration warnings (#650, #652). Called from every
/// startup path that builds an `AppState`, including the degraded embedder-unreachable one.
fn log_dedup_config(extractor_configured: bool) {
    eprintln!(
        "dedup: mode={}",
        lcg_core::dedup_mode_description(extractor_configured)
    );
    if lcg_core::dedup_llm_requested() && !extractor_configured {
        eprintln!(
            "dedup: warning: LCG_DEDUP_LLM is on but no extraction provider is configured, so \
             the LLM dedup check cannot run; using veto-only dedup"
        );
    }
    if lcg_core::deprecated_adapter_url_set() {
        eprintln!(
            "dedup: warning: LCG_DEDUP_ADAPTER_URL (and GRAPHITI_DEDUP_ADAPTER_URL) is deprecated \
             and ignored; LCG_DEDUP_LLM now uses the configured extractor (see ADR-0652)"
        );
    }
}

/// Resolves the embedder transport, probes it, opens the DB (with startup self-recovery per
/// ADR-0009), and builds `AppState`. Shared by the socket service and standalone MCP mode
/// (`--mcp-stdio` without `--connect`) so both reuse byte-for-byte the same bootstrap path —
/// attached MCP mode (`--mcp-stdio --connect <path>`) never calls this at all, since it forwards
/// every call to an already-running service instead of opening the DB itself (FR-006).
///
/// `allow_embedder_degrade` distinguishes the two launch modes for issue #499's FR-002/FR-003:
/// `false` (socket-service, `CliMode::Socket`) preserves today's fail-fast behavior byte-for-byte
/// for the classified-failure case — the very first transport-resolution-or-probe failure returns
/// `Err` immediately, zero retries (FR-001). It is *not* fully unchanged, though: the per-attempt
/// `tokio::time::timeout` below (bounding a connection that stalls after being accepted, since
/// neither transport client configures a request timeout of its own) applies uniformly to both
/// modes, so socket mode's single attempt is now also bounded by `EMBEDDER_RETRY_CEILING` — a
/// previously-unbounded hang on a stalled connection becomes a bounded failure instead. `true`
/// (standalone `--mcp-stdio`, `CliMode::Mcp { connect: None, .. }`) retries a `Retryable` outcome
/// with bounded backoff (`EMBEDDER_RETRY_CEILING`), and if the retry window is exhausted, starts
/// in degraded mode without ever opening the database — see the early return below — rather than
/// exiting.
///
/// Precondition (#437): must only be called after `migration::migrate_workspace` has run for
/// the current workspace (see `async_main`) — this function's `migrate_wal_root_if_needed` call
/// below needs the configured WAL root (`startup_wal_root`) to already contain any legacy
/// content for a `.graphiti`-era workspace, or it silently no-ops and legacy WAL content is left
/// loose and invisible. As of #442, `async_main` resolves that same WAL root and passes it to
/// `migrate_workspace`, so the two migrations always agree on one destination regardless of any
/// `LCG_WAL_DIR`/`GRAPHITI_WAL_DIR` override.
async fn bootstrap_app_state(
    telemetry_sink: Arc<dyn TelemetrySink>,
    pre_migration_degraded: Option<String>,
    db_path: String,
    embedder_flag: Option<EmbedderFlag>,
    extractor_flag: Option<ExtractorFlag>,
    anthropic_args: AnthropicCliArgs,
    allow_embedder_degrade: bool,
) -> Result<Arc<AppState>, Box<dyn std::error::Error>> {
    // Test providers (#851) are selected ONLY by these explicit flags, never from the
    // environment, a config file or a fallback.
    let test_embedder = matches!(embedder_flag, Some(EmbedderFlag::Test));
    let test_extractor = matches!(extractor_flag, Some(ExtractorFlag::Test));

    let (cli_uds, cli_http) = match embedder_flag {
        Some(EmbedderFlag::Uds(p)) => (Some(p), None),
        Some(EmbedderFlag::Http(u)) => (None, Some(u)),
        Some(EmbedderFlag::Test) | None => (None, None),
    };

    // Dim override — used as fallback if probe fails (FR-008); the dimension itself in test mode.
    let embedding_dim_override: Option<usize> =
        lcg_env_var("LCG_EMBEDDING_DIM", "GRAPHITI_EMBEDDING_DIM")
            .ok()
            .and_then(|s| s.parse().ok());

    let (embedder, embedding_dim, embedding_model_probed): (
        Arc<dyn lcg_core::Embedder>,
        usize,
        String,
    ) = if test_embedder {
        // Short-circuits resolution, the probe and the retry loop: there is no sidecar to
        // wait on and nothing is dialled. The model name is distinct from any real model so
        // a database shared with a real embedder reports `embedding_model_status: mismatch`.
        let ignored: Vec<&str> = [
            "LCG_EMBEDDING_PROFILE",
            "LCG_EMBEDDING_MODEL",
            "LCG_EMBEDDING_URL",
        ]
        .into_iter()
        .filter(|k| std::env::var_os(k).is_some())
        .collect();
        if !ignored.is_empty() {
            eprintln!(
                "embedder: --embedder test ignores {} (no sidecar, no instruction profile)",
                ignored.join(", ")
            );
        }
        let dim = lcg_core::resolve_test_embedding_dim(embedding_dim_override)?;
        let emb = lcg_core::TestEmbedder::new(dim);
        let dim = lcg_core::Embedder::dim(&emb);
        eprintln!(
            "embedder: provider=test, model={}, dim={dim} (built-in deterministic embedder)",
            lcg_core::TEST_EMBEDDER_MODEL
        );
        (
            Arc::new(emb),
            dim,
            lcg_core::TEST_EMBEDDER_MODEL.to_string(),
        )
    } else {
        let embedder_model = lcg_env_var("LCG_EMBEDDING_MODEL", "GRAPHITI_EMBEDDING_MODEL")
            .unwrap_or_else(|_| "bge-base-en-v1.5".to_string());

        // Instruction profile + prefix overrides (#790). Parsed before any probe so an unknown profile
        // name fails fast with the list of valid names (FR-006).
        let instruction_config = InstructionConfig::from_env()?;

        // ── Transport resolution + probe, with bounded retry in standalone --mcp-stdio mode
        // (issue #499 FR-002/FR-004) ────────────────────────────────────────────────────────
        // Socket mode (`allow_embedder_degrade == false`) hits `Retryable`'s `return Err(..)` arm on
        // the very first iteration, exactly as the pre-#499 single-shot code did (FR-001/SC-002) — the
        // loop only actually iterates more than once when standalone `--mcp-stdio` is retrying.
        let retry_deadline = std::time::Instant::now() + EMBEDDER_RETRY_CEILING;
        let mut backoff = EMBEDDER_RETRY_INITIAL_BACKOFF;
        let (resolved, embedding_dim, embedding_model_probed, embedding_api_key, embedder_advert) = loop {
            // Bound each attempt to the time remaining in the window, not just the inter-attempt
            // backoff: neither transport's client (reqwest::Client::new() nor the UDS hyper pool)
            // has a request timeout configured, so a connection that stalls after being accepted —
            // rather than refusing outright — could otherwise block a single attempt past the
            // advertised ceiling (review finding on #499/PR #514). Applying this uniformly also
            // bounds the same failure mode on the socket-service path, where it can only shorten an
            // unbounded hang, never shorten today's fast-refusal fail-fast case FR-001 covers.
            let attempt_budget = retry_deadline
                .saturating_duration_since(std::time::Instant::now())
                .max(Duration::from_millis(1));
            let outcome = match tokio::time::timeout(
                attempt_budget,
                resolve_and_probe_embedder(
                    cli_uds.as_deref(),
                    cli_http.as_deref(),
                    &embedder_model,
                    embedding_dim_override,
                ),
            )
            .await
            {
                Ok(outcome) => outcome,
                Err(_) => ProbeOutcome::Retryable(format!(
                    "embedder probe timed out after {:.1}s with no response",
                    attempt_budget.as_secs_f64()
                )),
            };
            match outcome {
                ProbeOutcome::Ready {
                    resolved,
                    embedding_dim,
                    embedding_model_probed,
                    embedding_api_key,
                    advert,
                } => {
                    break (
                        resolved,
                        embedding_dim,
                        embedding_model_probed,
                        embedding_api_key,
                        advert,
                    )
                }
                ProbeOutcome::Fatal(msg) => return Err(msg.into()),
                ProbeOutcome::Retryable(msg) => {
                    if !allow_embedder_degrade {
                        return Err(msg.into());
                    }
                    let now = std::time::Instant::now();
                    if now >= retry_deadline {
                        // FR-003: retry window exhausted in standalone --mcp-stdio mode — start
                        // degraded rather than exit. Never opens the DB (Costing finding 3: the
                        // embedding dimension is never known here), so this returns directly rather
                        // than falling through to the DB-open logic below.
                        eprintln!(
                        "liminis-context-graph: embedder still unreachable after {:.1}s of \
                         retries ({msg}) — starting in degraded mode (standalone --mcp-stdio); \
                         see knowledge_status for degraded_reason={EMBEDDER_UNREACHABLE_DEGRADED_REASON:?}",
                        EMBEDDER_RETRY_CEILING.as_secs_f64()
                    );
                        telemetry_sink.emit(TelemetryEvent::ServiceState {
                            ts_ms: now_ms(),
                            state: "degraded".to_string(),
                            reason: Some(EMBEDDER_UNREACHABLE_DEGRADED_REASON.to_string()),
                            detail: Some(serde_json::Value::String(msg)),
                        });
                        // migration_failed (if any) takes precedence, matching the DB-open degraded
                        // branch below's own precedence rule.
                        let degraded_reason = pre_migration_degraded
                            .or_else(|| Some(EMBEDDER_UNREACHABLE_DEGRADED_REASON.to_string()));
                        // This state carries no extractor, so it runs veto-only whatever
                        // `LCG_DEDUP_LLM` says; log that rather than leaving the mode unreported.
                        log_dedup_config(false);
                        let embedding_cache = Arc::new(lcg_core::EmbeddingCache::new());
                        let state = Arc::new(AppState::from_env(
                            telemetry_sink,
                            None,
                            degraded_reason,
                            db_path,
                            Arc::new(UnconfiguredEmbedder),
                            String::new(),
                            Arc::new(UnconfiguredExtractor),
                            embedding_cache,
                        ));
                        state.indices_built.store(false, Ordering::Release);
                        return Ok(state);
                    }
                    tokio::time::sleep(backoff.min(retry_deadline.saturating_duration_since(now)))
                        .await;
                    backoff = (backoff * 2).min(EMBEDDER_RETRY_MAX_BACKOFF);
                }
            }
        };

        // Resolve who applies the instruction, once (#790): LCG (decorator installed, `input_type`
        // never sent), the embedder (`input_type` sent, no decorator), or nobody. Exactly one
        // applier is ever active, so a text can never receive two instructions.
        let oai = match &resolved {
            ResolvedTransport::Http(url) => {
                OaiEmbedder::new_http(url.clone(), embedding_model_probed.clone(), embedding_dim)?
                    .with_api_key(embedding_api_key.clone())
            }
            #[cfg(unix)]
            ResolvedTransport::Uds(path) => {
                OaiEmbedder::new_uds(path.clone(), embedding_model_probed.clone(), embedding_dim)?
            }
        };
        let (embedder, instructions) = lcg_core::embedder::build_embedder_stack(
            oai,
            &instruction_config,
            embedder_advert.as_ref(),
        )?;
        if instruction_config.profile == lcg_core::InstructionProfile::Embedder
            && instructions.source == lcg_core::InstructionSource::None
        {
            eprintln!(
                "liminis-context-graph: LCG_EMBEDDING_PROFILE=embedder but the embedder did not \
             advertise role support (no `instruction_roles` in its response); falling back to \
             profile `none`."
            );
        }
        eprintln!(
        "embedder instructions: profile={}, applied_by={}, query_prefix={:?}, document_prefix={:?}",
        instructions.profile.as_str(),
        instructions.source.as_str(),
        instructions.query_prefix,
        instructions.document_prefix
    );
        (embedder, embedding_dim, embedding_model_probed)
    };

    // Content-addressed embedding cache (issue #440, FR-003) — constructed once, right after the
    // embedder is resolved/probed, and threaded into both the startup recovery call below and
    // AppState::from_env, so cache warmth survives the recovery → serving transition rather than
    // starting cold on the first post-recovery rebuild.
    let embedding_cache = Arc::new(lcg_core::EmbeddingCache::new());

    // ── Record/replay cassette resolution (#232, FR-002/FR-007) ────────────────────
    // Read before any provider resolution below: replay mode bypasses provider resolution
    // entirely (FR-002 — zero network access, no credentials needed, by construction — see
    // `ReplayingExtractor`), and record mode wraps whichever provider is resolved. Checked for
    // mutual exclusivity up front so a misconfigured combination fails fast and loudly rather
    // than silently picking one mode over the other.
    let record_llm_path = std::env::var("LCG_RECORD_LLM").ok();
    let replay_llm_path = std::env::var("LCG_REPLAY_LLM").ok();
    if record_llm_path.is_some() && replay_llm_path.is_some() {
        return Err(
            "LCG_RECORD_LLM and LCG_REPLAY_LLM cannot both be set — recording captures a live \
             extraction pass to a cassette, replay serves calls from one with no network access; \
             these are mutually exclusive modes."
                .into(),
        );
    }

    let extractor: Arc<dyn Extractor> = if test_extractor {
        // #851: the cassette seam wraps or replaces a *real* provider, so combining it with the
        // built-in test extractor is meaningless — and silently picking one would hide a
        // misconfiguration.
        if record_llm_path.is_some() || replay_llm_path.is_some() {
            return Err(
                "--extractor test cannot be combined with LCG_RECORD_LLM or LCG_REPLAY_LLM: the \
                 cassette seam records or replaces a real extraction provider, and the test \
                 extractor has none. Unset the cassette variable or drop --extractor test."
                    .into(),
            );
        }
        eprintln!("extractor: provider=test (built-in fact-line extractor; no LLM, no network)");
        Arc::new(lcg_core::TestExtractor)
    } else if let Some(path) = replay_llm_path {
        eprintln!("extractor: provider=cassette-replay, path={path}");
        Arc::new(ReplayingExtractor::load(&path)?)
    } else {
        // ── Extractor resolution (FR-006/FR-007) ───────────────────────────────────────
        // Priority: explicit CLI flag (always selects the local adapter, regardless of
        // ANTHROPIC_API_KEY) > ANTHROPIC_API_KEY set (Anthropic path, byte-for-byte unchanged,
        // FR-015) > LCG_EXTRACTION_URL env > fatal error (FR-011). Unlike the embedder, there is
        // no live probe here — extraction has no response shape to auto-detect, and a blocking
        // Foundation-Models warm-up call would regress startup latency for no benefit.
        // Reachability failures at call time surface through the normal `Extractor` error path
        // (FR-010), not here.
        //
        // Deliberately NOT mirrored from the embedder: no default-UDS-socket auto-detection
        // tier. The bundled macOS sidecar's /v1/chat/completions route (Apple Foundation
        // Models) was evaluated in prior work and found inadequate for entity/relationship
        // extraction — insufficient context window and capability (see #227/#228). Silently
        // selecting it just because the socket exists and no ANTHROPIC_API_KEY is set would
        // trade a false "requires a hosted key" claim for an equally misleading "fully local
        // extraction just works" one. Selecting that same sidecar remains possible — via
        // explicit `--extractor-uds` or `LCG_EXTRACTION_URL` — it is simply never the silent
        // default (see PR #223 review discussion).
        let extractor_model =
            std::env::var("LCG_EXTRACTION_MODEL").unwrap_or_else(|_| "local".to_string());

        enum ResolvedExtractor {
            Anthropic,
            Http(String),
            #[cfg(unix)]
            Uds(String),
            /// Nothing configured (#331 FR-001): no longer fatal at startup — extraction
            /// becomes fatal only if and when an extraction-dependent method is actually
            /// called (FR-002).
            Unconfigured,
        }

        let (extractor_cli_uds, extractor_cli_http) = match extractor_flag {
            Some(ExtractorFlag::Uds(p)) => (Some(p), None),
            Some(ExtractorFlag::Http(u)) => (None, Some(u)),
            Some(ExtractorFlag::Test) | None => (None, None),
        };

        let resolved_extractor = if let Some(uds_path) = extractor_cli_uds {
            #[cfg(unix)]
            {
                if !std::path::Path::new(&uds_path).exists() {
                    return Err(format!(
                        "extractor UDS socket not found at {uds_path}. \
                         Ensure the liminis-inference sidecar is running."
                    )
                    .into());
                }
                ResolvedExtractor::Uds(uds_path)
            }
            #[cfg(not(unix))]
            {
                let _ = &uds_path;
                return Err("--extractor-uds is only supported on Unix platforms".into());
            }
        } else if let Some(http_url) = extractor_cli_http {
            let host_part = http_url
                .strip_prefix("https://")
                .or_else(|| http_url.strip_prefix("http://"));
            // A leading '/' right after the scheme (e.g. "http:///path") means the host segment
            // is empty even though the raw suffix isn't — split off the host before checking.
            let has_host = host_part
                .map(|h| !h.split('/').next().unwrap_or("").is_empty())
                .unwrap_or(false);
            if !has_host {
                return Err(format!(
                    "Invalid --extractor-http URL: {http_url:?}. \
                     Must start with http:// or https:// and include a host."
                )
                .into());
            }
            ResolvedExtractor::Http(http_url)
        } else if std::env::var("ANTHROPIC_API_KEY").is_ok()
            || (lcg_core::anthropic_config::auth_token_from_env(&|k| std::env::var(k).ok())
                .is_some()
                && !token_defers_to_local_extractor(&|k| std::env::var(k).ok(), &anthropic_args))
        {
            // FR-007: an already-configured ANTHROPIC_API_KEY is never silently overridden by a
            // reachable local sidecar when no explicit local-endpoint flag was given. #346
            // FR-006: a Bearer credential (ANTHROPIC_AUTH_TOKEN) selects Anthropic too, so a
            // gateway deployment needs no dummy API key. `ANTHROPIC_BASE_URL` alone does not.
            ResolvedExtractor::Anthropic
        } else if let Ok(url) = std::env::var("LCG_EXTRACTION_URL") {
            if token_defers_to_local_extractor(&|k| std::env::var(k).ok(), &anthropic_args) {
                eprintln!(
                    "extractor: ANTHROPIC_AUTH_TOKEN is set but LCG_EXTRACTION_URL selects the \
                     local extractor: the token is NOT used and nothing is sent to Anthropic. To \
                     use a Bearer-authenticated Anthropic gateway instead, also set \
                     ANTHROPIC_BASE_URL or LCG_ANTHROPIC_ENDPOINT (or the matching flag), or \
                     unset LCG_EXTRACTION_URL."
                );
            }
            ResolvedExtractor::Http(url)
        } else {
            // #331 FR-001: a missing extraction provider no longer prevents startup — it only
            // becomes fatal if and when an extraction-dependent method is actually called (see
            // the `Unconfigured` arm below and `UnconfiguredExtractor`).
            ResolvedExtractor::Unconfigured
        };

        // record_llm_path, if set, is applied per-arm below: the Anthropic arm wraps each
        // LlmRouter leaf individually (via `from_env_with`) so a primary→fallback failover
        // still produces two distinguishable, correctly-attributed cassette entries (#232 User
        // Story 4); the local (Http/Uds) arms wrap the single bare `OaiExtractor` directly.
        let env_lookup = |k: &str| std::env::var(k).ok();
        // #346: gateway settings only matter on the Anthropic arm. Say so when they were set but
        // a different provider won, naming the settings (never their values).
        if !matches!(resolved_extractor, ResolvedExtractor::Anthropic) {
            let ignored = present_gateway_settings(&env_lookup, &anthropic_args);
            if !ignored.is_empty() {
                eprintln!(
                    "extractor: Anthropic gateway settings ignored (the Anthropic provider is not \
                     selected): {}",
                    ignored.join(", ")
                );
            }
        }

        match resolved_extractor {
            ResolvedExtractor::Anthropic => {
                // Validated lazily (ADR-0331): invalid gateway config fails startup only here,
                // when Anthropic is actually the selected provider (#346 FR-012).
                let endpoint_cfg =
                    AnthropicEndpointConfig::resolve(&env_lookup, &anthropic_args)
                        .map_err(|e| format!("Invalid Anthropic gateway configuration: {e}"))?;
                eprintln!(
                    "extractor: provider=anthropic, transport=http, {}",
                    endpoint_cfg.startup_summary()
                );
                for note in &endpoint_cfg.notes {
                    eprintln!("extractor: {note}");
                }
                if endpoint_cfg.url != DEFAULT_ANTHROPIC_URL {
                    eprintln!(
                        "extractor: Anthropic credentials ({}) are sent to the operator-chosen \
                         endpoint above, not to api.anthropic.com",
                        endpoint_cfg.auth_scheme()
                    );
                }
                match &record_llm_path {
                    Some(path) => {
                        let writer = Arc::new(CassetteWriter::open(path)?);
                        let leaf_sink = recording_sink(&telemetry_sink, path)?;
                        eprintln!("extractor: recording cassette to {path}");
                        Arc::new(LlmRouter::from_config_with(
                            leaf_sink,
                            endpoint_cfg,
                            move |inner, model_name| {
                                Arc::new(RecordingExtractor::new(
                                    inner,
                                    "anthropic",
                                    model_name,
                                    Arc::clone(&writer),
                                ))
                            },
                        ))
                    }
                    None => Arc::new(LlmRouter::from_config_with(
                        Arc::clone(&telemetry_sink),
                        endpoint_cfg,
                        |inner, _model_name| inner,
                    )),
                }
            }
            ResolvedExtractor::Http(url) => match &record_llm_path {
                Some(path) => {
                    let leaf_sink = recording_sink(&telemetry_sink, path)?;
                    let ext = OaiExtractor::new_http(url, extractor_model, leaf_sink);
                    let (transport_label, endpoint) = ext.transport_info();
                    let model_name = ext.model_name().to_string();
                    eprintln!(
                            "extractor: provider=local, transport={transport_label}, endpoint={endpoint}"
                        );
                    let writer = Arc::new(CassetteWriter::open(path)?);
                    eprintln!("extractor: recording cassette to {path}");
                    Arc::new(RecordingExtractor::new(
                        Arc::new(ext),
                        "local",
                        model_name,
                        writer,
                    ))
                }
                None => {
                    let ext =
                        OaiExtractor::new_http(url, extractor_model, Arc::clone(&telemetry_sink));
                    let (transport_label, endpoint) = ext.transport_info();
                    eprintln!(
                            "extractor: provider=local, transport={transport_label}, endpoint={endpoint}"
                        );
                    Arc::new(ext)
                }
            },
            #[cfg(unix)]
            ResolvedExtractor::Uds(uds_path) => match &record_llm_path {
                Some(path) => {
                    let leaf_sink = recording_sink(&telemetry_sink, path)?;
                    let ext = OaiExtractor::new_uds(uds_path, extractor_model, leaf_sink);
                    let (transport_label, endpoint) = ext.transport_info();
                    let model_name = ext.model_name().to_string();
                    eprintln!(
                            "extractor: provider=local, transport={transport_label}, endpoint={endpoint}"
                        );
                    let writer = Arc::new(CassetteWriter::open(path)?);
                    eprintln!("extractor: recording cassette to {path}");
                    Arc::new(RecordingExtractor::new(
                        Arc::new(ext),
                        "local",
                        model_name,
                        writer,
                    ))
                }
                None => {
                    let ext = OaiExtractor::new_uds(
                        uds_path,
                        extractor_model,
                        Arc::clone(&telemetry_sink),
                    );
                    let (transport_label, endpoint) = ext.transport_info();
                    eprintln!(
                            "extractor: provider=local, transport={transport_label}, endpoint={endpoint}"
                        );
                    Arc::new(ext)
                }
            },
            // #331: no provider configured — startup proceeds; every extraction-dependent
            // method fails clearly at call time via `UnconfiguredExtractor`. Not wrapped with
            // `RecordingExtractor` even if `LCG_RECORD_LLM` is set: there is no live call to
            // record, and recording a stub that never dials out is meaningless.
            ResolvedExtractor::Unconfigured => {
                eprintln!("extractor: provider=none, extraction calls will fail until configured");
                if record_llm_path.is_some() {
                    eprintln!(
                        "extractor: LCG_RECORD_LLM is set but ignored — no extraction provider \
                         is configured, so there is nothing to record"
                    );
                }
                Arc::new(UnconfiguredExtractor)
            }
        }
    };

    if test_embedder || test_extractor {
        let which: Vec<&str> = [
            (test_embedder, "embedder=test"),
            (test_extractor, "extractor=test"),
        ]
        .into_iter()
        .filter_map(|(on, label)| on.then_some(label))
        .collect();
        eprintln!(
            "*** TEST PROVIDERS ACTIVE: {} — NOT FOR PRODUCTION ***",
            which.join(" ")
        );
    }

    // Logged once here rather than from `AppState::from_env`, which also runs on the recovery and
    // attach paths (issue #650).
    log_dedup_config(extractor.is_configured());

    // Derive the WAL root using the same env-var logic as AppState::from_env (issue #378:
    // LCG_WAL_DIR now names a root containing one subdirectory per group_id, not a single
    // shared stream). Available before DB open so startup recovery can use it without AppState.
    let startup_wal_root = std::path::PathBuf::from(
        lcg_env_var("LCG_WAL_DIR", "GRAPHITI_WAL_DIR").unwrap_or_else(|_| ".lcg/wal".to_string()),
    );
    // #437: relies on `migration::migrate_workspace` (async_main, above) having already moved
    // any `.graphiti/wal` content into `startup_wal_root` before this runs — see this function's
    // doc comment. `migrate_wal_root_if_needed` is idempotent and no-ops cleanly on a missing or
    // already-migrated root, so re-running it here (it's also called from
    // `AppState::from_env`, below) is safe; it just must never run *before* that workspace move.
    //
    // #437 FR-008: we deliberately do NOT add a post-migration scan for stray loose WAL content
    // left over after both migrations run. Both migrations are idempotent and now correctly
    // ordered (see above), and the un-ignored `binary_migrates_legacy_workspace_on_startup`
    // regression test guards that ordering going forward — a "scan for strays and warn" step
    // would be defense-in-depth for a defect that no longer exists, not a fix for one that does.
    if let Err(e) = lcg_core::wal_group::migrate_wal_root_if_needed(&startup_wal_root) {
        eprintln!(
            "liminis-context-graph: wal root migration failed for {startup_wal_root:?} \
             (non-fatal to startup, but every per-group path below resolves under \
             <wal_root>/<group_id> regardless — any pre-378 loose top-level WAL content at \
             {startup_wal_root:?} stays on disk untouched but becomes invisible to this process \
             until migration succeeds; it is not read as a fallback): {e}"
        );
    }
    // Startup eagerly backfills/recovers only the default group (issue #378) — matching
    // FR-009's "single-group instance unchanged" scope; other groups are backfilled lazily on
    // first touch (e.g. via knowledge_status's per-group map).
    let startup_wal_dir =
        lcg_core::wal_group::group_wal_dir(&startup_wal_root, lcg_core::DEFAULT_GROUP_ID)
            .unwrap_or_else(|_| startup_wal_root.join(lcg_core::DEFAULT_GROUP_ID));

    // Attempt to open database and initialize schema. Classify errors:
    //   - Recoverable (lbug WAL corruption, permission denied, missing file, a frozen log without
    //     its shadow file) → autonomous startup self-recovery first; degraded mode only if
    //     recovery itself fails.
    //   - Fatal (everything else) → propagate via ? and let the process exit
    // Issue #1088 (FR-010): a database file that is gone while its logs remain must not be opened,
    // because Db::open would create an empty database that looks healthy. The path refusal comes
    // first, so a refused path still exits (issue #1080).
    lcg_core::db_path_guard::check_database_path(&db_path)?;
    let database_missing = lcg_core::db_files::has_leftovers_without_database(&db_path);
    let (maybe_db, degraded_reason, indices_ready): (Option<Arc<Db>>, Option<String>, bool) = {
        let open_result = (|| -> Result<Db, Box<dyn std::error::Error>> {
            if database_missing {
                return Err(format!(
                    "the database file at {db_path} is missing but lbug log or shadow files remain"
                )
                .into());
            }
            let db = Db::open(&db_path)?;
            {
                let conn = db.connect()?;
                conn.init_schema(embedding_dim)?;
                // Upgrade backfill of `ingested_at` (issue #673) for a graph that predates the
                // column: needs the WAL tree for its preferred signal, which `migrate()` lacks.
                // One point lookup once marked complete; non-fatal.
                lcg_core::schema::ensure_ingested_at_backfill(
                    &conn,
                    &lcg_core::schema::group_wal_dirs(&startup_wal_root),
                );
                // Eager build (FR-001): build HNSW/FTS indices immediately after schema init,
                // before the socket accepts any request, so ingest never has to discover a
                // missing entity_name_embedding_idx mid-chunk (#208). Idempotent/cheap when
                // indices already exist (create_vector_indexes swallows "already exists");
                // a genuine build failure propagates fatally via `?` (FR-004).
                conn.build_indices_and_constraints()?;
                // Carry a pre-378 database's WalPosition {id: 'singleton'} row forward to the
                // default group's own row (issue #378 FR-001/FR-009) *before* the backfill check
                // below decides whether a position is already known — otherwise an upgraded
                // binary would find no row under the new key, silently discard an
                // already-durably-recorded position, and needlessly (or, in the worst case,
                // unsuccessfully) re-derive it from a WAL scan. No-op after the first boot
                // (idempotent) or on a fresh install (no legacy row to migrate).
                if let Err(e) =
                    conn.migrate_legacy_singleton_wal_position(lcg_core::DEFAULT_GROUP_ID)
                {
                    eprintln!(
                        "liminis-context-graph: startup: legacy singleton WalPosition migration failed (non-fatal): {e}"
                    );
                }
                // Backfill the applied-WAL-seq position (issue #353, FR-007) once at startup,
                // before the socket accepts requests. No-op if a position is already recorded
                // (every boot after the first, or immediately after the migration above). Non-fatal: a
                // missed backfill just leaves knowledge_status reporting null (safe — the
                // documented action is a full rebuild), not a reason to fail startup.
                if let Err(e) = lcg_core::recovery::backfill_applied_seq_if_absent(
                    &conn,
                    lcg_core::DEFAULT_GROUP_ID,
                    &startup_wal_dir,
                ) {
                    eprintln!(
                        "liminis-context-graph: startup: applied_seq backfill failed (non-fatal): {e}"
                    );
                }
            }
            Ok(db)
        })();

        match open_result {
            Ok(db) => (Some(Arc::new(db)), None, true),
            Err(e) => {
                let msg = e.to_string();
                // Damaged-WAL and file-access failures are recoverable by ADR-0009's
                // self-recovery sequence; anything else is fatal.
                let is_recoverable =
                    database_missing || lcg_core::error::is_recoverable_open_error(&msg);

                if is_recoverable {
                    // Attempt autonomous self-recovery before entering degraded mode (FR-001).
                    // Pass the WAL root, not the default group's own subdirectory: the fallback
                    // full-rebuild path inside run_full_recovery_sequence wipes the entire
                    // embedded DB (every group's data), so it must be able to replay every
                    // group's WAL directory back in, not only the default group's (issue #378).
                    let recovery_db_path = db_path.clone();
                    let recovery_wal_root = startup_wal_root.clone();
                    let recovery_sink = Arc::clone(&telemetry_sink);
                    let recovery_embedder_ctx = lcg_core::EmbedderContext {
                        embedder: Arc::clone(&embedder),
                        model: embedding_model_probed.clone(),
                        cache: Arc::clone(&embedding_cache),
                    };
                    let recovery_result = tokio::task::spawn_blocking(move || {
                        lcg_core::recovery::run_full_recovery_sequence(
                            &recovery_db_path,
                            lcg_core::DEFAULT_GROUP_ID,
                            &recovery_wal_root,
                            embedding_dim,
                            recovery_sink,
                            recovery_embedder_ctx,
                        )
                    })
                    .await;

                    match recovery_result {
                        Ok(Ok((db, report))) => {
                            eprintln!(
                                "liminis-context-graph: startup self-recovery complete — \
                                 episodes_before={} mutations_replayed={} episodes_after={} \
                                 from_seq={} cursor={}",
                                report.episodes_before,
                                report.mutations_replayed,
                                report.episodes_after,
                                report.from_seq,
                                report.cursor_reason.as_str(),
                            );
                            telemetry_sink.emit(TelemetryEvent::ServiceState {
                                ts_ms: now_ms(),
                                state: "healthy".to_string(),
                                reason: Some("startup_auto_recovery".to_string()),
                                detail: None,
                            });
                            // run_full_recovery_sequence already calls
                            // build_indices_and_constraints (recovery.rs) and propagates a
                            // genuine build failure fatally, so success here means indices are
                            // built (FR-002).
                            (Some(Arc::new(db)), None, true)
                        }
                        Ok(Err(recovery_err)) => {
                            // Recovery sequence failed — fall back to degraded mode.
                            let reason = "lbug_wal_corrupt".to_string();
                            eprintln!(
                                "liminis-context-graph: startup self-recovery failed: \
                                 {recovery_err} — entering degraded mode"
                            );
                            telemetry_sink.emit(TelemetryEvent::ServiceState {
                                ts_ms: now_ms(),
                                state: "degraded".to_string(),
                                reason: Some(reason.clone()),
                                detail: Some(serde_json::Value::String(msg)),
                            });
                            (None, Some(reason), false)
                        }
                        Err(join_err) => {
                            // spawn_blocking panicked — fall back to degraded mode.
                            let reason = "lbug_wal_corrupt".to_string();
                            eprintln!(
                                "liminis-context-graph: startup self-recovery task panicked: \
                                 {join_err} — entering degraded mode"
                            );
                            telemetry_sink.emit(TelemetryEvent::ServiceState {
                                ts_ms: now_ms(),
                                state: "degraded".to_string(),
                                reason: Some(reason.clone()),
                                detail: Some(serde_json::Value::String(msg)),
                            });
                            (None, Some(reason), false)
                        }
                    }
                } else {
                    return Err(e);
                }
            }
        }
    };

    // migration_failed takes precedence over db-open degraded reason.
    let degraded_reason = pre_migration_degraded.or(degraded_reason);

    let state = Arc::new(AppState::from_env(
        Arc::clone(&telemetry_sink),
        maybe_db,
        degraded_reason,
        db_path.clone(),
        embedder,
        embedding_model_probed,
        extractor,
        embedding_cache,
    ));
    // FR-008: reflect the eager build performed above (direct-open or post-recovery) so
    // knowledge_status reports indices_built: true before the socket accepts any request,
    // matching the flag's existing meaning for the search-handler/dedup-path auto-heal builds.
    state.indices_built.store(indices_ready, Ordering::Release);
    Ok(state)
}

/// Races `bootstrap_app_state` against the shared shutdown signal (FR-005/ADR-0500): without
/// this, a SIGTERM/SIGINT arriving while blocked on an unreachable embedder/extractor probe (or
/// any other unbounded step inside `bootstrap_app_state`) would only be *recorded* by
/// `shutdown_ct` — installed at the very top of `async_main`, before this call — but not acted
/// on until that probe itself resolves, which is exactly the condition issue #500's leaked
/// processes reproduced. Returns `Ok(None)` if the shutdown signal wins the race.
///
/// Dropping the losing `bootstrap_app_state` future here is safe: any `Db`/`Arc<Db>` it had
/// opened locally at that point is released through the normal Drop path (the same
/// WAL-checkpoint-on-drop guarantee ADR-0017 already relies on for the equivalent `drop(state)`
/// calls in `run_socket_service`/`run_mcp_standalone`'s own shutdown tails), and its startup
/// self-recovery branch's `spawn_blocking` task, if already running, is not aborted by this — it
/// keeps running detached, bounded by `main()`'s own `runtime.shutdown_timeout`, exactly as it
/// already is for a normal shutdown.
#[allow(clippy::too_many_arguments)] // thin forwarder to `bootstrap_app_state`; mirrors its parameters
async fn bootstrap_or_exit_on_signal(
    shutdown_ct: &CancellationToken,
    telemetry_sink: Arc<dyn TelemetrySink>,
    pre_migration_degraded: Option<String>,
    db_path: String,
    embedder_flag: Option<EmbedderFlag>,
    extractor_flag: Option<ExtractorFlag>,
    anthropic_args: AnthropicCliArgs,
    allow_embedder_degrade: bool,
) -> Result<Option<Arc<AppState>>, Box<dyn std::error::Error>> {
    tokio::select! {
        biased;
        _ = shutdown_ct.cancelled() => Ok(None),
        result = bootstrap_app_state(
            telemetry_sink,
            pre_migration_degraded,
            db_path,
            embedder_flag,
            extractor_flag,
            anthropic_args,
            allow_embedder_degrade,
        ) => result.map(Some),
    }
}

/// Installs the process's one real SIGTERM/SIGINT handling, at the very top of `async_main` —
/// before `migrate_workspace`/`bootstrap_app_state` run. See ADR-0500: previously each of
/// `run_socket_service`/`run_mcp_standalone` registered its own handler, and `run_mcp_attached`
/// registered none at all — so a signal received any time before whichever of those functions
/// was eventually reached had nothing to observe it but `sigterm_diag`'s diagnostic,
/// sender-PID-only handler (installed in `main()`, before the tokio runtime even exists). Once a
/// handler is registered for a signal, the OS does not requeue or redeliver it later — so that
/// window silently and permanently swallowed the signal, leaking the process (issue #500). Every
/// caller now shares this one `shutdown_ct`, cancelled at most once, instead of each registering
/// its own.
fn install_shutdown_signal_handlers(shutdown_ct: CancellationToken) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let mut sigterm_stream = signal(SignalKind::terminate())?;
        let ct = shutdown_ct.clone();
        tokio::spawn(async move {
            sigterm_stream.recv().await;
            eprintln!(
                "liminis-context-graph: received SIGTERM, shutting down (sender pid={})",
                sigterm_diag::sender_pid_display()
            );
            ct.cancel();
        });
    }
    // Windows has no SIGTERM. A console window closing, a logoff/shutdown, and Ctrl+Break are
    // its termination requests (Ctrl+C is covered by `ctrl_c()` below on every platform).
    #[cfg(windows)]
    {
        use tokio::signal::windows::{ctrl_break, ctrl_close, ctrl_shutdown};
        let mut close = ctrl_close()?;
        let mut shutdown = ctrl_shutdown()?;
        let mut brk = ctrl_break()?;
        let ct = shutdown_ct.clone();
        tokio::spawn(async move {
            let event = tokio::select! {
                _ = close.recv() => "CTRL_CLOSE",
                _ = shutdown.recv() => "CTRL_SHUTDOWN",
                _ = brk.recv() => "CTRL_BREAK",
            };
            eprintln!("liminis-context-graph: received {event}, shutting down");
            ct.cancel();
        });
    }
    {
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            eprintln!("liminis-context-graph: received SIGINT, shutting down");
            shutdown_ct.cancel();
        });
    }
    Ok(())
}

/// A fresh nonce for one TCP connection's `auth_challenge` greeting (issue #1042).
#[cfg(unix)]
fn fresh_server_nonce() -> Result<tcp_auth::Nonce, String> {
    tcp::random_nonce()
}

/// Windows has no TCP listener (FR-004), so this is never reached there.
#[cfg(not(unix))]
fn fresh_server_nonce() -> Result<tcp_auth::Nonce, String> {
    Err("the loopback TCP listener is not supported on this platform".to_string())
}

/// The bound loopback TCP listener and what its connections authenticate against (issue #1042).
#[cfg_attr(windows, allow(dead_code))]
struct TcpServe {
    listener: tokio::net::TcpListener,
    expected: Arc<connection::ExpectedToken>,
    /// Caps connections awaiting authentication ([`connection::PREAUTH_MAX_CONNECTIONS`]).
    preauth: Arc<tokio::sync::Semaphore>,
    /// The listener's own bound port (the real one when asked for port 0). Bound into both
    /// handshake proofs, so a relay on another port fails them (ADR-1042).
    port: u16,
}

/// Runs the Unix-socket JSON-RPC service (the pre-existing, default behavior). `listener` is
/// already bound by the caller — binding happens before DB open so `health_check`/recovery IPC
/// work even in degraded mode (ADR-0009). `shutdown_ct` is the one shared signal source
/// installed at the top of `async_main` (see `install_shutdown_signal_handlers`) — this function
/// no longer registers its own handler.
async fn run_socket_service(
    telemetry_sink: Arc<dyn TelemetrySink>,
    sink_drain_handle: tokio::task::JoinHandle<()>,
    state: Arc<AppState>,
    mut listener: transport::Listener,
    tcp: Option<TcpServe>,
    shutdown_timeout_ms: u64,
    shutdown_ct: CancellationToken,
) -> Result<(), Box<dyn std::error::Error>> {
    // `shutdown_notify` is also notified directly by `handle_connection` on a
    // knowledge_close-initiated shutdown (R3) — forward the shared shutdown signal into it
    // rather than replacing it, so both triggers feed the same accept-loop break below.
    let shutdown_notify = Arc::new(Notify::new());
    {
        let notify = Arc::clone(&shutdown_notify);
        tokio::spawn(async move {
            shutdown_ct.cancelled().await;
            notify.notify_one();
        });
    }

    // ── Accept loop ───────────────────────────────────────────────────────────
    let mut join_set: JoinSet<()> = JoinSet::new();

    loop {
        tokio::select! {
            result = listener.accept() => {
                let stream = result?;
                let state_clone = Arc::clone(&state);
                let notify_clone = Arc::clone(&shutdown_notify);
                join_set.spawn(handle_connection(stream, state_clone, notify_clone, None));
            }
            // Loopback TCP (issue #1042): pends forever when the listener is off.
            result = async {
                match tcp.as_ref() {
                    Some(t) => t.listener.accept().await,
                    None => std::future::pending().await,
                }
            } => {
                let t = tcp.as_ref().expect("the arm only resolves with a listener");
                match result {
                    Ok((stream, peer)) => {
                        let _ = stream.set_nodelay(true);
                        match (Arc::clone(&t.preauth).try_acquire_owned(), fresh_server_nonce()) {
                            (Err(_), _) => {
                                connection::log_tcp_refusal(
                                    &peer,
                                    "auth_backlog",
                                    Some(&format_args!(
                                        "{} connections already awaiting authentication",
                                        connection::PREAUTH_MAX_CONNECTIONS
                                    )),
                                );
                                drop(stream);
                            }
                            (Ok(_), Err(e)) => {
                                connection::log_tcp_refusal(&peer, "server_nonce_unavailable", Some(&e));
                                drop(stream);
                            }
                            (Ok(permit), Ok(server_nonce)) => {
                                let gate = connection::AuthGate {
                                    expected: Arc::clone(&t.expected),
                                    permit: Some(permit),
                                    peer: peer.to_string(),
                                    server_nonce,
                                    // The daemon's own bound port, never the peer's.
                                    local_port: t.port,
                                    timeout: connection::PREAUTH_TIMEOUT,
                                };
                                join_set.spawn(handle_connection(
                                    stream,
                                    Arc::clone(&state),
                                    Arc::clone(&shutdown_notify),
                                    Some(gate),
                                ));
                            }
                        }
                    }
                    Err(e) => {
                        // Unlike a Unix accept error this is not fatal: TCP accept fails for
                        // transient reasons (a reset before accept, fd exhaustion). Back off so
                        // a persistent error cannot spin the loop.
                        eprintln!("liminis-context-graph: tcp accept failed: {e}; retrying");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
            _ = shutdown_notify.notified() => {
                break;
            }
            // Reap completed connection tasks so the JoinSet doesn't grow unbounded
            // over long uptimes with many short-lived connections.
            Some(_) = join_set.join_next() => {}
        }
    }

    // ── Graceful shutdown sequence (R2, R4, R5, R6) ───────────────────────────
    // Cancel all in-flight async work so tasks exit at the next phase boundary
    // rather than waiting out the full timeout on long HTTP calls.
    state.cancel_token.cancel();
    // R6: Emit shutting_down state.
    telemetry_sink.emit(TelemetryEvent::ServiceState {
        ts_ms: now_ms(),
        state: "shutting_down".to_string(),
        reason: None,
        detail: None,
    });

    // R2/R5: Await in-flight connection tasks under the inner timeout.
    let drained = {
        let drain_result =
            tokio::time::timeout(Duration::from_millis(shutdown_timeout_ms), async {
                let mut n = 0u64;
                while join_set.join_next().await.is_some() {
                    n += 1;
                }
                n
            })
            .await;

        match drain_result {
            Ok(n) => n,
            Err(_) => {
                eprintln!(
                    "liminis-context-graph: shutdown timeout ({shutdown_timeout_ms}ms) exceeded, aborting tasks"
                );
                join_set.abort_all();
                let mut n = 0u64;
                while join_set.join_next().await.is_some() {
                    n += 1;
                }
                n
            }
        }
    };

    // Detached ingest jobs (issue #1039, ADR-1039): their tokens descend from `cancel_token`, so
    // they are already stopping. Await them (an in-flight commit must finish, never be dropped
    // half-done) and abort only after the timeout; they hold Arc<Db> clones, which must be
    // released before AppState drops (ADR-0003/0017).
    state
        .ingest_jobs
        .drain(Duration::from_millis(shutdown_timeout_ms))
        .await;

    // Abort any background rebuild tasks (they hold Arc<Db> clones).
    {
        let mut handles: Vec<tokio::task::JoinHandle<()>> = Vec::new();
        if let Ok(mut jobs) = state.rebuild_jobs.lock() {
            for job in jobs.values_mut() {
                if let Some(handle) = job.spawn_handle.take() {
                    handles.push(handle);
                }
            }
        }
        for handle in handles {
            handle.abort();
            // Await to let the tokio runtime reclaim the task slot; JoinError expected on abort.
            let _ = handle.await;
        }
    }

    // Clone cancelled_chunks before drop(state) so the count survives the state drop.
    let cancelled_chunks = Arc::clone(&state.cancelled_chunks);
    // R2: Drop AppState — drops Arc<Db>. If refcount reaches 0, the cxx::UniquePtr<ffi::Database>
    // destructor fires the LadybugDB WAL checkpoint. Connection tasks were awaited above.
    // spawn_blocking threads that hold Arc<Db> clones will release them when the tokio runtime
    // drops at the end of main() — guaranteed before process exit (see ADR-0017).
    drop(state);

    let cancelled = cancelled_chunks.load(std::sync::atomic::Ordering::Relaxed) as u64;
    // R6: Emit stopped state before exiting.
    telemetry_sink.emit(TelemetryEvent::ServiceState {
        ts_ms: now_ms(),
        state: "stopped".to_string(),
        reason: None,
        detail: Some(serde_json::json!({"drained": drained, "cancelled": cancelled})),
    });

    // Drop last sender so the drain task sees channel close and exits its loop.
    drop(telemetry_sink);
    // Await drain task to flush the "stopped" event to stderr before exit.
    sink_drain_handle.await.ok();

    Ok(())
}

/// Runs standalone MCP-over-stdio mode (FR-001/FR-006): this process opened the DB itself via
/// `bootstrap_app_state`, exactly like the socket service. `tools/call` is routed in-process
/// through `handlers::dispatch` — no socket is bound.
async fn run_mcp_standalone(
    telemetry_sink: Arc<dyn TelemetrySink>,
    sink_drain_handle: tokio::task::JoinHandle<()>,
    state: Arc<AppState>,
    scopes: Vec<mcp::scope::Scope>,
    allow_remote_close: bool,
    shutdown_ct: CancellationToken,
) -> Result<(), Box<dyn std::error::Error>> {
    eprintln!("liminis-context-graph: MCP-over-stdio (standalone), scope={scopes:?}");

    // `shutdown_ct` is the one shared signal source installed at the top of `async_main` (see
    // `install_shutdown_signal_handlers`) — also cancelled after a successful knowledge_close
    // call, so the serve loop unwinds either way and this function runs the same
    // cancel/drain/drop sequence the socket service's tail uses (R2/R4/R5/R6), rather than
    // std::process::exit. `stdin` EOF is handled structurally — rmcp's serve loop treats it as
    // QuitReason::Closed on its own.
    let backend = mcp::backend::StandaloneBackend::new(Arc::clone(&state));
    let server = mcp::server::LcgMcpServer::new(
        backend,
        scopes,
        allow_remote_close,
        Some(shutdown_ct.clone()),
    );

    let running = server
        .serve_with_ct(rmcp::transport::stdio(), shutdown_ct)
        .await?;
    running.waiting().await?;

    // ── Graceful shutdown (mirrors run_socket_service's tail, minus the connection JoinSet —
    // rmcp's serve loop above is already fully stopped by the time waiting() returns) ────────
    state.cancel_token.cancel();
    telemetry_sink.emit(TelemetryEvent::ServiceState {
        ts_ms: now_ms(),
        state: "shutting_down".to_string(),
        reason: None,
        detail: None,
    });

    // Standalone MCP refuses `detach`, so no ingest job exists here; drain anyway so the
    // invariant ("no task holds the Db past this point") does not depend on that refusal.
    state.ingest_jobs.drain(Duration::from_secs(5)).await;

    {
        let mut handles: Vec<tokio::task::JoinHandle<()>> = Vec::new();
        if let Ok(mut jobs) = state.rebuild_jobs.lock() {
            for job in jobs.values_mut() {
                if let Some(handle) = job.spawn_handle.take() {
                    handles.push(handle);
                }
            }
        }
        for handle in handles {
            handle.abort();
            let _ = handle.await;
        }
    }

    let cancelled_chunks = Arc::clone(&state.cancelled_chunks);
    drop(state);
    let cancelled = cancelled_chunks.load(std::sync::atomic::Ordering::Relaxed) as u64;
    telemetry_sink.emit(TelemetryEvent::ServiceState {
        ts_ms: now_ms(),
        state: "stopped".to_string(),
        reason: None,
        detail: Some(serde_json::json!({"drained": 0, "cancelled": cancelled})),
    });

    drop(telemetry_sink);
    sink_drain_handle.await.ok();

    // Do NOT call `std::process::exit` here — see ADR-0017: doing so before the tokio runtime
    // has drained its blocking pool can race ahead of a spawn_blocking task (e.g. an in-flight
    // knowledge_build_indices call) that still holds an `Arc<Db>` clone, skipping the WAL
    // checkpoint and corrupting the database. `main()` bounds the runtime's blocking-pool drain
    // with `Runtime::shutdown_timeout` instead of an unconditional indefinite wait or an
    // immediate `exit` — see ADR-0035 for why standalone MCP mode needs that bound at all
    // (rmcp's stdio transport's stdin reader thread cannot be cancelled and only unblocks on
    // EOF or process exit).
    Ok(())
}

/// Runs attached MCP-over-stdio mode (FR-006): this process never touches the workspace
/// filesystem or opens the DB. Every `tools/call` is forwarded as JSON-RPC over `socket_path`
/// to an already-running service, so it never contends for lbug's single-writer lock (SC-002).
///
/// By default (`eager: false`, issue #575) the socket is never dialled here — `initialize` and
/// `tools/list` complete without it, and the first `tools/call` triggers a lazy dial via
/// `AttachedBackend::new_lazy`. Passing `--connect-eager` sets `eager: true`, restoring the
/// pre-#575 behavior of dialling now and exiting (via `?`) before the MCP handshake if the
/// socket is unreachable — kept as a byte-for-byte-identical call to the unmodified `connect()`
/// (SC-004).
async fn run_mcp_attached(
    target: mcp::attached::AttachTarget,
    scopes: Vec<mcp::scope::Scope>,
    allow_remote_close: bool,
    eager: bool,
    shutdown_ct: CancellationToken,
) -> Result<(), Box<dyn std::error::Error>> {
    eprintln!(
        "liminis-context-graph: MCP-over-stdio (attached to {}), scope={scopes:?}",
        target.describe()
    );
    let backend = if eager {
        mcp::attached::AttachedBackend::connect(target).await?
    } else {
        mcp::attached::AttachedBackend::new_lazy(target)
    };
    let server = mcp::server::LcgMcpServer::new(backend, scopes, allow_remote_close, None);

    // `shutdown_ct` is the one shared signal source installed at the top of `async_main` (see
    // `install_shutdown_signal_handlers`). Previously this mode registered no signal handling at
    // all — the same architectural gap `run_socket_service`/`run_mcp_standalone` had, in a more
    // severe form (SIGTERM/SIGINT were never honored, not just during a startup window). Attached
    // mode holds no DB/WAL state of its own to checkpoint, so `serve_with_ct` closing the serve
    // loop on cancellation is sufficient — there is no cancel/drain/drop tail to run afterward.
    let running = server
        .serve_with_ct(rmcp::transport::stdio(), shutdown_ct)
        .await?;
    running.waiting().await?;
    Ok(())
}

/// Resolves the `--writable-groups` / `LCG_WRITABLE_GROUPS` allow-list from the flag value and
/// the process environment (issue #742). A non-unicode env value is an error, not "unset".
fn resolve_writable_groups(
    flag: Option<&str>,
) -> Result<Option<lcg_core::write_policy::WritableGroups>, String> {
    let env = match std::env::var(lcg_core::write_policy::ENV_VAR) {
        Ok(v) => Some(v),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(format!(
                "invalid {}: value is not valid unicode",
                lcg_core::write_policy::ENV_VAR
            ))
        }
    };
    lcg_core::write_policy::WritableGroups::resolve(flag, env.as_deref())
}

/// Turns `--connect` into an attach target (issue #1042). `tcp://<ip>:<port>` must name a loopback
/// IP literal — so the token is never sent off the machine — and needs a token file, from
/// `--tcp-token-file` or `LCG_TCP_TOKEN_FILE`. Anything else is a socket path, as before.
fn resolve_attach_target(
    connect: &str,
    token_flag: Option<&str>,
) -> Result<mcp::attached::AttachTarget, String> {
    let Some(rest) = connect.strip_prefix(cli::TCP_CONNECT_PREFIX) else {
        return Ok(mcp::attached::AttachTarget::Local(connect.to_string()));
    };
    #[cfg(unix)]
    {
        let addr = tcp::parse_listen_addr(rest, "--connect")?;
        if addr.port() == 0 {
            return Err(format!(
                "--connect '{connect}' needs the daemon's actual port, not 0; start the daemon \
                 with a fixed --listen-tcp port, or read it from the daemon's endpoint file"
            ));
        }
        let env = strict_env(tcp::TOKEN_FILE_ENV_VAR)?;
        if token_flag.is_none() && env.is_none() {
            return Err(format!(
                "--connect {connect} needs the daemon's token file: pass {} <path> or set {}",
                tcp::TOKEN_FILE_FLAG,
                tcp::TOKEN_FILE_ENV_VAR
            ));
        }
        // The socket-path argument only feeds the default, which is unreachable here.
        let token_file = tcp::resolve_token_file(token_flag, env.as_deref(), "")?;
        Ok(mcp::attached::AttachTarget::Tcp { addr, token_file })
    }
    #[cfg(not(unix))]
    {
        let _ = (rest, token_flag);
        Err(format!(
            "--connect '{connect}': the loopback TCP form is not supported on this platform \
             (macOS and Linux only); pass the daemon's socket path or pipe name instead"
        ))
    }
}

/// Reads an environment variable for a strict setting: unset is `None`, non-unicode is an error.
#[cfg(unix)]
fn strict_env(name: &str) -> Result<Option<String>, String> {
    match std::env::var(name) {
        Ok(v) => Ok(Some(v)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err(format!("invalid {name}: value is not valid unicode"))
        }
    }
}

/// The validated loopback TCP listener settings (issue #1042). The token-file path is resolved
/// against the socket path later, once that is known.
#[cfg(unix)]
struct TcpSettings {
    addr: std::net::SocketAddr,
    token_flag: Option<String>,
    token_env: Option<String>,
}

/// Resolves `--listen-tcp` / `LCG_LISTEN_TCP` for the socket daemon. In MCP modes an inherited
/// `LCG_LISTEN_TCP` is ignored with a warning (a shell-wide value must not break spawned helpers;
/// `--listen-tcp` itself is a parse error there).
#[cfg(unix)]
fn resolve_tcp_settings(cli_mode: &CliMode) -> Result<Option<TcpSettings>, String> {
    let CliMode::Socket { tcp: flags, .. } = cli_mode else {
        if std::env::var_os(tcp::LISTEN_ENV_VAR).is_some() {
            eprintln!(
                "liminis-context-graph: warning: {} is set but ignored in MCP mode \
                 (--mcp-stdio); the TCP listener belongs to the socket daemon",
                tcp::LISTEN_ENV_VAR
            );
        }
        return Ok(None);
    };
    let env = strict_env(tcp::LISTEN_ENV_VAR)?;
    let Some(addr) = tcp::resolve_listen(flags.listen.as_deref(), env.as_deref())? else {
        if flags.token_file.is_some() {
            eprintln!(
                "liminis-context-graph: warning: {} has no effect without {} or {}; ignoring",
                tcp::TOKEN_FILE_FLAG,
                tcp::LISTEN_FLAG,
                tcp::LISTEN_ENV_VAR
            );
        }
        return Ok(None);
    };
    let token_env = strict_env(tcp::TOKEN_FILE_ENV_VAR)?;
    // Validates a set-but-empty flag or variable now, before migration; the real path is
    // resolved against the socket path in `bind_tcp`.
    tcp::resolve_token_file(flags.token_file.as_deref(), token_env.as_deref(), "")?;
    Ok(Some(TcpSettings {
        addr,
        token_flag: flags.token_file.clone(),
        token_env,
    }))
}

/// Windows has no TCP listener (FR-004): setting it fails startup rather than being ignored.
#[cfg(not(unix))]
fn resolve_tcp_settings(cli_mode: &CliMode) -> Result<Option<()>, String> {
    let flag_set = matches!(cli_mode, CliMode::Socket { tcp, .. } if tcp.listen.is_some());
    let env_set =
        matches!(cli_mode, CliMode::Socket { .. }) && std::env::var_os("LCG_LISTEN_TCP").is_some();
    if flag_set || env_set {
        return Err(
            "--listen-tcp / LCG_LISTEN_TCP is not supported on this platform: the loopback TCP \
             listener is available on macOS and Linux only (on Windows, connect to the named \
             pipe)"
                .to_string(),
        );
    }
    Ok(None)
}

/// Loads (or creates) the token file and binds the TCP listener (issue #1042). Returns the
/// listener ready to serve, the actual bound address, and the absolute token-file path.
#[cfg(unix)]
fn bind_tcp(
    settings: &TcpSettings,
    socket_path: &str,
) -> Result<(TcpServe, std::net::SocketAddr, std::path::PathBuf), String> {
    // A live instance on another port (or port 0) with this socket path: refuse before anything
    // is bound, so its socket and endpoint file are left alone.
    let endpoint_file = tcp::tcp_endpoint_file_for(socket_path);
    if let Some(pid) = tcp::live_endpoint_owner(&endpoint_file) {
        return Err(format!(
            "another liminis-context-graph (pid {pid}) is serving the TCP listener recorded in \
             {}; stop it first, or remove that file if it is stale",
            endpoint_file.display()
        ));
    }
    let token_file = tcp::resolve_token_file(
        settings.token_flag.as_deref(),
        settings.token_env.as_deref(),
        socket_path,
    )?;
    let loaded = tcp::load_or_create_token(&token_file)?;
    if loaded.created {
        eprintln!(
            "liminis-context-graph: created TCP token file {} (mode 0600)",
            token_file.display()
        );
    }
    let addr = settings.addr;
    let std_listener = std::net::TcpListener::bind(addr).map_err(|e| {
        format!(
            "cannot bind the TCP listener on {addr} ({} / {}): {e}",
            tcp::LISTEN_FLAG,
            tcp::LISTEN_ENV_VAR
        )
    })?;
    let bound = std_listener
        .local_addr()
        .map_err(|e| format!("cannot read the TCP listener's bound address: {e}"))?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| format!("cannot configure the TCP listener on {bound}: {e}"))?;
    let listener = tokio::net::TcpListener::from_std(std_listener)
        .map_err(|e| format!("cannot register the TCP listener on {bound}: {e}"))?;
    Ok((
        TcpServe {
            listener,
            expected: Arc::new(loaded.expected),
            preauth: Arc::new(tokio::sync::Semaphore::new(
                connection::PREAUTH_MAX_CONNECTIONS,
            )),
            port: bound.port(),
        },
        bound,
        token_file,
    ))
}

/// The real async entry point. Split out from `main()` (which is NOT `#[tokio::main]`, see
/// there for why) so `shutdown_timeout_ms` can be read once, before the runtime is built, and
/// reused both for the in-body join_set/task drain and for the runtime's own blocking-pool
/// drain bound after this function returns.
async fn async_main(
    shutdown_timeout_ms: u64,
    cli_mode: CliMode,
) -> Result<(), Box<dyn std::error::Error>> {
    // Sink is created first so migration events are captured before any other work.
    // TODO: LIMINIS_TELEMETRY_SOCKET — wire SocketSink here if env var is set
    let (stderr_sink, sink_drain_handle) = sink::StderrSink::start();
    let telemetry_sink: Arc<dyn lcg_core::TelemetrySink> = stderr_sink;

    // Installed first, before any workspace/migration/bootstrap work below — see ADR-0500 and
    // `install_shutdown_signal_handlers`'s doc comment for why this ordering is load-bearing
    // (issue #500): everything from here to `run_socket_service`/`run_mcp_standalone`/
    // `run_mcp_attached` shares this one `shutdown_ct` instead of each registering its own
    // handler later.
    let shutdown_ct = CancellationToken::new();
    install_shutdown_signal_handlers(shutdown_ct.clone())?;

    // Attached MCP mode never touches the workspace filesystem or migration state: it only
    // forwards calls over the given socket to a service that already owns the DB (FR-006).
    // Matches against `&cli_mode` (not by value) so Socket/standalone-Mcp can still move
    // `cli_mode` into the final `match` below when this arm doesn't apply.
    if let CliMode::Mcp {
        connect: Some(socket_path),
        scopes,
        allow_remote_close,
        connect_eager,
        tcp_token_file,
        ..
    } = &cli_mode
    {
        let target = match resolve_attach_target(socket_path, tcp_token_file.as_deref()) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("liminis-context-graph: FATAL {e}");
                return Err(e.into());
            }
        };
        let scopes = scopes.clone();
        let allow_remote_close = *allow_remote_close;
        let connect_eager = *connect_eager;
        // Issue #742: the allow-list is enforced by the daemon this process forwards to. An
        // inherited env var here would otherwise look like protection it does not provide.
        if std::env::var_os(lcg_core::write_policy::ENV_VAR).is_some() {
            eprintln!(
                "liminis-context-graph: warning: {} is set but ignored in attached MCP mode \
                 (--connect); the allow-list is enforced by the daemon, so set it there",
                lcg_core::write_policy::ENV_VAR
            );
        }
        if std::env::var_os("LCG_LISTEN_TCP").is_some() {
            eprintln!(
                "liminis-context-graph: warning: LCG_LISTEN_TCP is set but ignored in attached MCP \
                 mode (--connect); the TCP listener belongs to the socket daemon"
            );
        }
        drop(sink_drain_handle); // attached mode emits no telemetry events; nothing to drain
        return run_mcp_attached(
            target,
            scopes,
            allow_remote_close,
            connect_eager,
            shutdown_ct,
        )
        .await;
    }

    // Issue #737 / ADR-0737: validate LCG_BUFFER_POOL_BYTES / LCG_MAX_THREADS once, before any
    // database open (migration validation opens the DB too) and before the socket bind. An
    // invalid value is fatal by design: it must never reach the `is_recoverable` substring
    // classifier (which would route it into degraded mode) nor silently fall back to lbug's
    // ~80%-of-memory default, which is the failure these knobs exist to prevent. `Db::open`
    // re-reads the same variables on every open so recovery/rebuild reopens honour them too.
    match lcg_core::lbug_config::LbugTuning::from_env() {
        Ok(tuning) => eprintln!("liminis-context-graph: {}", tuning.describe()),
        Err(e) => {
            eprintln!("liminis-context-graph: FATAL {e}");
            drop(telemetry_sink);
            sink_drain_handle.await.ok();
            return Err(e.to_string().into());
        }
    }

    // Issue #812 / ADR-0812: resolve, validate, log and install the default `min_score` for
    // `knowledge_search_passages` (`LCG_SEARCH_MIN_SCORE`) once, before any database open or the
    // socket bind. Strict like the tuning knobs above (and unlike `LCG_PASSAGE_SEARCH_MODE`): a
    // typo must not silently leave the wrong relevance floor in place.
    match lcg_core::search_config::SearchConfig::from_env() {
        Ok(cfg) => {
            lcg_core::search_config::install(cfg.min_score);
            eprintln!("liminis-context-graph: {}", cfg.describe());
        }
        Err(e) => {
            eprintln!("liminis-context-graph: FATAL {e}");
            drop(telemetry_sink);
            sink_drain_handle.await.ok();
            return Err(e.to_string().into());
        }
    }

    // Issue #862 / ADR-0862: resolve, validate, log and install the `knowledge_process_document`
    // size cap (`LCG_DOCUMENT_MAX_BYTES`) once, before any database open or the socket bind.
    // Strict like `LCG_SEARCH_MIN_SCORE`: an invalid value (including `0`) is fatal and names
    // itself instead of silently falling back to the default.
    match lcg_core::document_config::DocumentConfig::from_env() {
        Ok(cfg) => {
            lcg_core::document_config::install(cfg.max_bytes);
            eprintln!("liminis-context-graph: {}", cfg.describe());
        }
        Err(e) => {
            eprintln!("liminis-context-graph: FATAL {e}");
            drop(telemetry_sink);
            sink_drain_handle.await.ok();
            return Err(e.to_string().into());
        }
    }

    // Issue #293 / ADR-0293: resolve, validate, log and install the request-line limit
    // (`LCG_REQUEST_MAX_BYTES`) and the `chunk_text` cap (`LCG_CHUNK_TEXT_MAX_BYTES`), then
    // require the line limit to be able to carry a maximal document at the effective
    // `LCG_DOCUMENT_MAX_BYTES`. Strict like the document cap: all failures are fatal.
    {
        let resolved = (|| -> Result<_, lcg_core::Error> {
            let line = lcg_core::request_limits::RequestLimit::from_env()?;
            let chunk = lcg_core::request_limits::ChunkTextLimit::from_env()?;
            lcg_core::request_limits::check_consistency(
                line.max_bytes,
                lcg_core::document_config::document_max_bytes(),
            )?;
            // Issue #1034 / ADR-1034: the reply-size ceiling, validated on the same terms.
            let reply = lcg_core::response_limits::ResponseLimit::from_env()?;
            Ok((line, chunk, reply))
        })();
        match resolved {
            Ok((line, chunk, reply)) => {
                lcg_core::response_limits::install_response_max_bytes(reply.max_bytes);
                eprintln!("liminis-context-graph: {}", reply.describe());
                lcg_core::request_limits::install_request_max_bytes(line.max_bytes);
                lcg_core::request_limits::install_chunk_text_max_bytes(chunk.max_bytes);
                eprintln!("liminis-context-graph: {}", line.describe());
                eprintln!("liminis-context-graph: {}", chunk.describe());
            }
            Err(e) => {
                eprintln!("liminis-context-graph: FATAL {e}");
                drop(telemetry_sink);
                sink_drain_handle.await.ok();
                return Err(e.to_string().into());
            }
        }
    }

    // Issue #808 / ADR-0808: validate the replay embedding retry settings
    // (LCG_REPLAY_EMBED_RETRIES / LCG_REPLAY_EMBED_BACKOFF_MS / LCG_REPLAY_EMBED_BACKOFF_MAX_MS)
    // once at startup, same strict stance as the tuning knobs above: a bad value is fatal and
    // names itself, never a silent fallback to the default. `replay_opts` re-reads them lazily
    // when a replay starts, so the value validated here is the value used.
    match lcg_core::replay_embed_retry::EmbedRetryPolicy::from_env() {
        Ok(policy) => eprintln!("liminis-context-graph: {}", policy.describe()),
        Err(e) => {
            eprintln!("liminis-context-graph: FATAL {e}");
            drop(telemetry_sink);
            sink_drain_handle.await.ok();
            return Err(e.to_string().into());
        }
    }

    // Issue #742 / ADR-0742: resolve, validate, log and install the per-group write allow-list
    // (`--writable-groups` / `LCG_WRITABLE_GROUPS`) once, before migration and the socket bind.
    // Same strict-env stance as the tuning knobs above: a bad value is fatal, never silently
    // treated as "unset" (which would leave the operator believing data is protected).
    {
        let flag = match &cli_mode {
            CliMode::Socket {
                writable_groups, ..
            }
            | CliMode::Mcp {
                writable_groups, ..
            } => writable_groups.clone(),
            _ => None,
        };
        match resolve_writable_groups(flag.as_deref()) {
            Ok(Some(policy)) => {
                eprintln!("liminis-context-graph: {}", policy.describe());
                lcg_core::write_policy::install(policy);
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("liminis-context-graph: FATAL {e}");
                drop(telemetry_sink);
                sink_drain_handle.await.ok();
                return Err(e.into());
            }
        }
    }

    // Issue #1042 / ADR-1042: resolve and validate the loopback TCP listener settings
    // (`--listen-tcp` / `LCG_LISTEN_TCP`, `--tcp-token-file` / `LCG_TCP_TOKEN_FILE`) once, before
    // migration and any bind. Strict like the settings above: a bad value is fatal, never "off".
    // With the listener off nothing is resolved further, read or created (FR-024).
    let tcp_settings = match resolve_tcp_settings(&cli_mode) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("liminis-context-graph: FATAL {e}");
            drop(telemetry_sink);
            sink_drain_handle.await.ok();
            return Err(e.into());
        }
    };

    // deprecated: remove in Phase B (see #59)
    let db_path = lcg_env_var("LCG_DB_PATH", "GRAPHITI_DB_PATH")
        .unwrap_or_else(|_| ".lcg/db/liminis.db".to_string());

    // Issue #1080 (LadybugDB/ladybug#1553): on Windows, refuse a non-ASCII database path here,
    // before migration moves a file, before a directory is created or a socket bound, and before
    // any degraded-mode path (FR-006). `Db::open` checks again. Migration validates its own
    // hard-coded path, so that one is judged too when migration would open it. The
    // post-migration rewrite of `db_path` below changes only ASCII parts.
    // Remove with `lcg_core::db_path_guard`, and enable the ignored test
    // `non_ascii_database_path_survives_checkpoint_and_reopen`.
    let migration_target = migration::pending_validation_target(Path::new("."))
        .map(|p| p.to_string_lossy().into_owned());
    if let Err(e) = std::iter::once(&db_path)
        .chain(&migration_target)
        .try_for_each(|path| lcg_core::db_path_guard::check_database_path(path))
    {
        eprintln!("liminis-context-graph: FATAL {e}");
        drop(telemetry_sink);
        sink_drain_handle.await.ok();
        return Err(e.to_string().into());
    }

    // Structured workspace migration: .graphiti/ → .lcg/ with file-layout restructuring.
    // Runs before the path rewrite below, so deprecated GRAPHITI_* env-var paths can be
    // rewritten to match, preventing create_dir_all from crashing on the legacy file-as-dir layout.
    //
    // #437: this MUST also run before `bootstrap_app_state` (called from every `CliMode` arm
    // further down in this function — do not trust specific line numbers here, they drift;
    // grep for `bootstrap_app_state(` call sites instead), because `bootstrap_app_state` is
    // what performs the per-group WAL-root migration (`wal_group::migrate_wal_root_if_needed`,
    // see the comment at its call site).
    // For a `.graphiti`-era workspace, `.lcg/wal` doesn't exist until this migration moves it
    // there — if the per-group migration ran first, it would no-op on the missing directory and
    // never get another chance, leaving the relocated WAL files loose forever. The dependency
    // is enforced only by this straight-line call order, not by the type system: don't extract a
    // "resolve paths" helper or otherwise move `bootstrap_app_state`'s call ahead of this one.
    //
    // #442: `wal_root` is resolved here, once, using the exact same env-var precedence/fallback
    // `bootstrap_app_state`'s `startup_wal_root` (and `AppState::from_env`'s `wal_root`) also
    // use, so `migrate_workspace`'s Step 4 destination and the subsequent per-group scan always
    // agree on one directory. It's resolved independently at each of those call sites (not
    // threaded further) — the env vars don't change during the process's lifetime, so identical
    // resolution logic at each site is sufficient to keep them in agreement.
    let resolved_wal_root = std::path::PathBuf::from(
        lcg_env_var("LCG_WAL_DIR", "GRAPHITI_WAL_DIR").unwrap_or_else(|_| ".lcg/wal".to_string()),
    );
    let (pre_migration_degraded, did_migrate) =
        match migration::migrate_workspace(Path::new("."), &resolved_wal_root, &*telemetry_sink) {
            Ok(migration::MigrationOutcome::Migrated) => (None, true),
            Ok(migration::MigrationOutcome::AlreadyMigrated) => (None, true),
            Ok(migration::MigrationOutcome::NothingToMigrate) => (None, false),
            Err(migration::MigrationError::Schism { guidance }) => {
                eprintln!("liminis-context-graph: FATAL workspace schism: {guidance}");
                drop(telemetry_sink);
                sink_drain_handle.await.ok();
                return Err(guidance.into());
            }
            Err(e) => {
                eprintln!("liminis-context-graph: migration failed, entering degraded mode: {e}");
                telemetry_sink.emit(TelemetryEvent::ServiceState {
                    ts_ms: now_ms(),
                    state: "degraded".to_string(),
                    reason: Some("migration_failed".to_string()),
                    detail: Some(serde_json::Value::String(e.to_string())),
                });
                (Some("migration_failed".to_string()), false)
            }
        };

    // deprecated: remove in Phase B (see #59)
    let socket_path = lcg_env_var("LCG_SOCKET_PATH", "GRAPHITI_SOCKET_PATH")
        .unwrap_or_else(|_| ".lcg/service.sock".to_string());

    // After migration, rewrite deprecated GRAPHITI_* env-var paths to the new layout.
    // Use specific mappings rather than a generic prefix-swap: the legacy db path maps to
    // a different filename (.graphiti/db → .lcg/db/liminis.db), not just a new prefix.
    let socket_path = if did_migrate && socket_path == ".graphiti/service.sock" {
        ".lcg/service.sock".to_string()
    } else if did_migrate && socket_path.starts_with(".graphiti/") {
        format!(".lcg/{}", &socket_path[".graphiti/".len()..])
    } else {
        socket_path
    };
    let db_path = if did_migrate && db_path == ".graphiti/db" {
        ".lcg/db/liminis.db".to_string()
    } else if did_migrate && db_path.starts_with(".graphiti/") {
        format!(".lcg/{}", &db_path[".graphiti/".len()..])
    } else {
        db_path
    };
    // Issue #1088: lbug expands `~` and `..` itself. Everything from here on, recovery's file
    // moves above all, has to look where lbug looks.
    let db_path = lcg_core::db_files::path_as_lbug_opens_it(&db_path);

    // Ensure DB parent directory exists (socket parent is created only in socket mode, below).
    if let Some(parent) = std::path::Path::new(&db_path).parent() {
        std::fs::create_dir_all(parent)?;
    }

    match cli_mode {
        CliMode::Socket {
            embedder,
            extractor,
            anthropic,
            ..
        } => {
            validate_search_stage_settings()?;
            // Bind socket FIRST — this allows health_check and recovery IPC to work even
            // when the DB is in a degraded state. See ADR-0009.
            if let Some(parent) = std::path::Path::new(&socket_path).parent() {
                std::fs::create_dir_all(parent)?;
            }
            // Loopback TCP (issue #1042): token, then the TCP bind, *before* the Unix bind, so a
            // second instance on a fixed port fails with EADDRINUSE before it can take over the
            // first instance's socket path or endpoint file. All of it precedes the DB open, so
            // TCP clients reach health_check and recovery while degraded (ADR-0009, FR-007).
            #[cfg(unix)]
            let tcp_bound = match tcp_settings {
                Some(settings) => match bind_tcp(&settings, &socket_path) {
                    Ok(bound) => Some(bound),
                    Err(e) => {
                        eprintln!("liminis-context-graph: FATAL {e}");
                        drop(telemetry_sink);
                        sink_drain_handle.await.ok();
                        return Err(e.into());
                    }
                },
                None => None,
            };
            let listener = transport::Listener::bind(&socket_path)?;
            eprintln!(
                "liminis-context-graph: listening on {}",
                listener.endpoint()
            );
            #[cfg(unix)]
            let (tcp, _endpoint_guard) = match tcp_bound {
                Some((serve, bound, token_file)) => {
                    let endpoint_file = tcp::tcp_endpoint_file_for(&socket_path);
                    let endpoint_file =
                        std::path::absolute(&endpoint_file).unwrap_or(endpoint_file);
                    let guard =
                        match tcp::EndpointFileGuard::write(&endpoint_file, bound, &token_file) {
                            Ok(g) => g,
                            Err(e) => {
                                eprintln!("liminis-context-graph: FATAL {e}");
                                drop(telemetry_sink);
                                sink_drain_handle.await.ok();
                                return Err(e.into());
                            }
                        };
                    eprintln!(
                        "liminis-context-graph: listening on tcp {bound} (token file {}, \
                         endpoint file {})",
                        token_file.display(),
                        guard.path().display()
                    );
                    (Some(serve), Some(guard))
                }
                None => (None, None),
            };
            #[cfg(not(unix))]
            let tcp: Option<TcpServe> = {
                let _ = tcp_settings;
                None
            };

            let stage_embedder = embedder.clone();
            // FR-001/SC-002: socket-service (hand-started) mode keeps today's fail-fast
            // behavior unchanged — an unreachable embedder is never retried or degraded here.
            let Some(state) = bootstrap_or_exit_on_signal(
                &shutdown_ct,
                Arc::clone(&telemetry_sink),
                pre_migration_degraded,
                db_path,
                embedder,
                extractor,
                anthropic,
                false,
            )
            .await?
            else {
                eprintln!(
                    "liminis-context-graph: shutdown signal received during startup, exiting"
                );
                drop(telemetry_sink);
                sink_drain_handle.await.ok();
                return Ok(());
            };

            install_search_stages(&state, stage_embedder.as_ref())?;
            run_socket_service(
                telemetry_sink,
                sink_drain_handle,
                state,
                listener,
                tcp,
                shutdown_timeout_ms,
                shutdown_ct,
            )
            .await
        }
        CliMode::Mcp {
            embedder,
            extractor,
            anthropic,
            connect: None,
            scopes,
            allow_remote_close,
            connect_eager: _,
            writable_groups: _,
            tcp_token_file: _,
        } => {
            validate_search_stage_settings()?;
            let stage_embedder = embedder.clone();
            // FR-002/FR-003: standalone --mcp-stdio mode retries an unreachable embedder with
            // bounded backoff and, if the window is exhausted, starts in degraded mode instead
            // of exiting (issue #499) — nobody is watching this process's stderr.
            let Some(state) = bootstrap_or_exit_on_signal(
                &shutdown_ct,
                Arc::clone(&telemetry_sink),
                pre_migration_degraded,
                db_path,
                embedder,
                extractor,
                anthropic,
                true,
            )
            .await?
            else {
                eprintln!(
                    "liminis-context-graph: shutdown signal received during startup, exiting"
                );
                drop(telemetry_sink);
                sink_drain_handle.await.ok();
                return Ok(());
            };

            install_search_stages(&state, stage_embedder.as_ref())?;
            run_mcp_standalone(
                telemetry_sink,
                sink_drain_handle,
                state,
                scopes,
                allow_remote_close,
                shutdown_ct,
            )
            .await
        }
        CliMode::Mcp {
            connect: Some(_), ..
        } => unreachable!("attached mode already returned earlier in main()"),
        CliMode::Help | CliMode::Version => {
            unreachable!("--help/--version handled in main() before the runtime is built")
        }
    }
}

/// Fails fast on a malformed stage flag or `LCG_RERANK*` / `LCG_EXPANSION_*` setting, before the DB
/// is opened or the embedder probed (in standalone MCP mode that includes a bounded retry window).
fn validate_search_stage_settings() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    cli::parse_stage_flags(&args)?;
    stages::validate_settings()
        .map_err(|e| format!("passage rerank/expansion configuration: {e}"))?;
    Ok(())
}

/// Installs the optional passage-search stages — rerank and query expansion (issue #796) — on the
/// freshly bootstrapped state. An unreachable endpoint never fails startup (a call that opts in
/// degrades and says so), but a malformed setting (a bad `LCG_RERANK*` value, say) does: running
/// on with the stages silently unconfigured would make every opted-in call report
/// `not_configured` with only a stderr line to explain it.
fn install_search_stages(
    state: &AppState,
    embedder: Option<&EmbedderFlag>,
) -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flags = cli::parse_stage_flags(&args)?;
    stages::install(state, &flags, embedder)
        .map_err(|e| format!("passage rerank/expansion configuration: {e}"))?;
    Ok(())
}

/// Not `#[tokio::main]`: that macro's generated wrapper drops the `Runtime` via its default
/// (unbounded) `Drop` impl, which waits indefinitely for every blocking-pool thread — including
/// `rmcp`'s stdio transport's stdin reader, an uncancellable blocking `read()` that only
/// unblocks on EOF or process exit (see ADR-0035). Owning the `Runtime` here lets us bound that
/// wait with `shutdown_timeout` instead: long enough for any legitimate in-flight
/// `spawn_blocking` work (e.g. an index-build call's `Arc<Db>` clone, per ADR-0017) to finish
/// and fire its WAL checkpoint, but not indefinite.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Read once, before the runtime exists, so both the async body's internal task drain and
    // the runtime's own post-`block_on` blocking-pool drain use the same bound.
    let shutdown_timeout_ms: u64 = std::env::var("LCG_SHUTDOWN_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(5_000);

    // Parse argv before building the runtime so --help/--version (and argument errors) exit
    // immediately without spinning up tokio or touching the workspace.
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let cli_mode = match cli::parse_args(&raw_args) {
        Ok(CliMode::Help) => {
            print!("{}", cli::usage());
            return Ok(());
        }
        Ok(CliMode::Version) => {
            println!("liminis-context-graph {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Ok(m) => m,
        Err(e) => {
            // Print the friendly message + usage ourselves and exit non-zero. Returning `Err`
            // here would make the default handler *also* Debug-print the string with escaped
            // newlines — an ugly second copy. exit(2) is the conventional usage-error code.
            eprintln!("liminis-context-graph: {e}");
            std::process::exit(2);
        }
    };

    // Registered once, before the runtime is built, so the sender-PID atomic it populates is
    // process-wide state visible to both run_socket_service and run_mcp_standalone (#247). This
    // is purely observe-only and runs alongside — never in place of — tokio's own SIGTERM
    // handling registered inside each of those functions.
    #[cfg(unix)]
    if let Err(e) = sigterm_diag::register() {
        eprintln!(
            "liminis-context-graph: failed to register SIGTERM sender-PID diagnostic handler: {e}"
        );
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async_main(shutdown_timeout_ms, cli_mode));
    runtime.shutdown_timeout(Duration::from_millis(shutdown_timeout_ms));
    result
}
