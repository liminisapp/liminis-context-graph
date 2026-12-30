use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use reqwest::Client;
use serde_json::{json, Value};

use crate::{
    anthropic_config::{AnthropicAuth, AnthropicEndpointConfig, VersionPlacement},
    backfill::derive_relation_type_from_fact,
    dedup_judge::{self, DedupVerdict, DuplicatePair},
    env::lcg_env_var,
    error::Error,
    llm_retry::{
        is_retryable_status, is_transport_failure, retries_suffix, retry_after_from_headers,
        retry_transient, Cause, RetryCtx, RetryPolicy, Retryable,
    },
    ontology::{normalize_relation_type, Ontology},
    prompts,
    telemetry::{cost_for_usage, now_ms, TelemetryEvent, TelemetrySink},
    token_budget::{
        classify_max_tokens, compute_initial_max_tokens, next_retry_max_tokens,
        resolve_max_tokens_ceiling, short_call_effort, short_call_first_cap,
        thinking_retry_max_tokens, thinks_by_default, ExtractionCallType, ShortCallEffort,
    },
    types::{
        ExtractedEdge, ExtractedEntity, ExtractionOutcome, ExtractionResult, RequiredFieldsPresent,
        SourceType,
    },
};

pub const ANTHROPIC_API_URL: &str = "https://api.anthropic.com/v1/messages";

// ── ExtractOptions ────────────────────────────────────────────────────────────

/// Options passed to `Extractor::extract` for a single episode.
#[derive(Copy, Clone)]
pub struct ExtractOptions<'a> {
    pub episode_body: &'a str,
    pub group_id: &'a str,
    pub source_type: SourceType,
    pub custom_instructions: Option<&'a str>,
    pub reference_time: &'a str,
    pub ontology: Option<&'a Ontology>,
    /// Human-correlatable identifier for this call (#306 FR-004/User Story 3) — `chunk.title`
    /// in the eval harness, the episode `name` in production. Attached to
    /// `TelemetryEvent::ExtractionTruncated`/`ExtractionFailure` so a truncation or failure
    /// event can be traced back to the chunk that produced it. Purely observational: excluded
    /// from `cassette.rs`'s request-key hash, so it never affects cassette matching.
    pub chunk_key: Option<&'a str>,
    /// Document-mode context block (issue #785, FR-011): the rendered `<DOCUMENT_CONTEXT>` that
    /// precedes the source text in every user prompt. `None` everywhere except
    /// `knowledge_process_document`, so chunk-mode prompts and cassette keys are byte-identical.
    pub document_context: Option<&'a str>,
}

// ── Extractor trait ───────────────────────────────────────────────────────────

pub trait Extractor: Send + Sync {
    fn extract<'a>(
        &'a self,
        opts: ExtractOptions<'a>,
    ) -> BoxFuture<'a, Result<ExtractionOutcome, Error>>;

    /// Classifies entity types for a batch of (name, summary) pairs.
    ///
    /// Returns a `Vec<String>` of the same length as `entities`. Each entry is the
    /// specific entity type label for that entity (e.g. `"Person"`, `"Organization"`),
    /// or an empty string if the entity could not be classified.
    ///
    /// When `allowed_types` is `Some(types)`, the LLM is constrained to return only types
    /// from that list. Pass `None` for the existing open-ended behavior.
    fn classify_entities<'a>(
        &'a self,
        entities: &'a [(&'a str, &'a str)],
        allowed_types: Option<&'a [String]>,
    ) -> BoxFuture<'a, Result<Vec<String>, Error>>;

    /// Classifies relation types for a batch of `(fact, current_type)` pairs.
    ///
    /// Returns a `Vec<String>` of the same length as `edges`. Each entry is either a name
    /// from `allowed_types`, or an empty string if the LLM honestly cannot map the fact to any
    /// declared type (abstention). Unlike [`Extractor::classify_entities`], `allowed_types` is
    /// always required and non-empty — relation classification has no open-ended mode.
    fn classify_relations<'a>(
        &'a self,
        edges: &'a [(&'a str, &'a str)],
        allowed_types: &'a [(String, Option<String>)],
    ) -> BoxFuture<'a, Result<Vec<String>, Error>>;

    /// Consolidates an entity's `existing` summary and a newly extracted `incoming` one into a
    /// single concise, current description (issue #651). Called only after a merge decision, and
    /// only when `incoming` adds information (see `summary_merge::decide_consolidation`).
    ///
    /// The default implementation returns `Error::Config`, which callers treat — like any other
    /// error or an empty reply — as "use the deterministic bounded fallback"
    /// (`summary_merge::fallback_merge`); implementors with no LLM behind them (stubs, cassette
    /// replay) therefore need no code. Implementations return the model's text; callers bound
    /// it with `summary_merge::cap_summary`.
    fn consolidate_summary<'a>(
        &'a self,
        _entity_name: &'a str,
        _existing: &'a str,
        _incoming: &'a str,
    ) -> BoxFuture<'a, Result<String, Error>> {
        Box::pin(async {
            Err(Error::Config(
                "summary consolidation is not supported by this extractor".to_string(),
            ))
        })
    }

    /// Judges whether each `(existing, incoming)` pair names the same real-world entity
    /// (issue #652, ADR-0652). Returns exactly one verdict per input pair, in order.
    ///
    /// The default implementation reports every pair as an error ("unsupported"); backends that
    /// can answer (Anthropic, OpenAI-compatible, the router and cassette decorators) override it.
    /// Callers treat an `Err` — like [`DedupVerdict::Unknown`] — as "not a duplicate".
    fn judge_duplicates<'a>(
        &'a self,
        _pairs: &'a [DuplicatePair],
    ) -> BoxFuture<'a, Result<Vec<DedupVerdict>, Error>> {
        Box::pin(async {
            Err(Error::Config(
                "this extractor does not support duplicate judgement".to_string(),
            ))
        })
    }

    /// `false` only for [`UnconfiguredExtractor`] (#331): no provider is available, so
    /// extractor-backed features such as the LLM dedup check cannot run.
    fn is_configured(&self) -> bool {
        true
    }

    /// `true` only for the built-in deterministic test extractor (`--extractor test`, #851),
    /// and for wrappers around it. Surfaced as `providers.extractor` in `knowledge_status` and
    /// `health_check`.
    fn is_test_provider(&self) -> bool {
        false
    }

    /// Identity of the model(s) behind [`Extractor::extract`], folded into the document-mode
    /// extraction fingerprint (issue #998, ADR-0998): a pending unit is adopted by a resubmission
    /// only when the same identity extracted it. `None` — the default — means "unknown", so no
    /// unit this extractor produced is ever adopted; that is the safe answer for a test double or
    /// a provider that cannot name its model.
    fn extraction_identity(&self) -> Option<String> {
        None
    }

    /// Cassette misses so far, by call type (issue #1006, ADR-1006): `Some` only for a cassette
    /// replay, which reports them on `knowledge_status`. The default is `None`.
    fn cassette_miss_counts(&self) -> Option<crate::cassette::MissCounts> {
        None
    }
}

/// Builds the `extract_edges` tool schema for the Anthropic tool-use call.
///
/// `endpoint_names = Some(names)` (default path) constrains `source_name`/`target_name` to the
/// batch's sanitized names via a JSON-schema `enum` (FR-001) — enforced by the provider regardless
/// of whether the model attends to the prompt's own "names not in the list will be rejected"
/// instruction. The names must be non-empty and already sanitized via
/// `prompts::sanitize_entity_names` (an empty `enum` is invalid schema; the caller skips the call
/// in that case). That tool differs per batch, so it can never be part of a cached prefix.
///
/// `endpoint_names = None` (opt-in `LCG_EXTRACTION_STABLE_EDGE_TOOL=on`, #961) returns a constant
/// schema with plain-string endpoints: byte-identical across calls, so the `tools` + `system`
/// prefix is cacheable. The batch's names are already in the user message (`<ENTITIES>`), and
/// endpoint salvage / Phase C (ADR-0051) remain the authority for names outside the batch.
fn build_edge_tool_schema(endpoint_names: Option<&[String]>) -> Value {
    let endpoint = match endpoint_names {
        Some(names) => json!({"type": "string", "enum": names}),
        None => json!({"type": "string"}),
    };
    json!({
        "name": "extract_edges",
        "description": "Extract factual relationship edges between the given entities.",
        "input_schema": {
            "type": "object",
            "properties": {
                "edges": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "source_name": endpoint.clone(),
                            "target_name": endpoint,
                            "fact": {"type": "string"},
                            "relation_type": {"type": ["string", "null"]},
                            "valid_at": {"type": ["string", "null"]},
                            "invalid_at": {"type": ["string", "null"]}
                        },
                        "required": ["source_name", "target_name", "fact"]
                    }
                }
            },
            "required": ["edges"]
        }
    })
}

/// Converts a `reqwest::Error` into [`Error`] with the request URL removed: `reqwest`'s `Display`
/// embeds the URL, which for a gateway may carry query-string secrets (#346 FR-010).
fn scrub_err(e: reqwest::Error) -> Error {
    Error::from(e.without_url())
}

// ── AnthropicExtractor ────────────────────────────────────────────────────────

/// Out-of-process entity/relationship extraction adapter (Principle V).
pub struct AnthropicExtractor {
    /// Resolved endpoint / auth / request-shape settings (#346). Shared by every Anthropic-backed
    /// call path (extract, classify, consolidate, judge) so none can fall back to the stock URL.
    endpoint: AnthropicEndpointConfig,
    model: String,
    client: Client,
    sink: Arc<dyn TelemetrySink>,
    /// Test/embedder override for `LCG_SHORT_CALL_EFFORT` (#991); `None` reads the environment.
    short_call_effort: Option<ShortCallEffort>,
}

/// Request sizing for one short-answer call (#991): the first-attempt `max_tokens` and the
/// `output_config.effort` to send, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ShortCallPlan {
    max_tokens: u32,
    effort: Option<&'static str>,
}

impl AnthropicExtractor {
    /// Constructs from environment variables.
    ///
    /// - `ANTHROPIC_API_KEY` (required)
    /// - `LCG_EXTRACTION_LLM` (default `claude-haiku-4-5-20251001`)
    ///
    /// Always targets the stock endpoint; gateway settings are applied by the service via
    /// [`AnthropicExtractor::with_endpoint_config`] (#346).
    pub fn from_env(sink: Arc<dyn TelemetrySink>) -> Self {
        let api_key = std::env::var("ANTHROPIC_API_KEY").unwrap_or_default();
        // LCG_EXTRACTION_LLM may be "primary:fallback" format (consumed by LlmRouter).
        // AnthropicExtractor::from_env only needs the primary token.
        // deprecated: remove in Phase B (see #59)
        let model = lcg_env_var("LCG_EXTRACTION_LLM", "GRAPHITI_EXTRACTION_LLM")
            .unwrap_or_else(|_| "claude-haiku-4-5-20251001".to_string())
            .split(':')
            .next()
            .unwrap_or("claude-haiku-4-5-20251001")
            .to_string();
        Self {
            endpoint: AnthropicEndpointConfig::default_with_key(api_key),
            model,
            client: Client::new(),
            sink,
            short_call_effort: None,
        }
    }

    pub fn with_model(model: String, api_key: String, sink: Arc<dyn TelemetrySink>) -> Self {
        Self {
            endpoint: AnthropicEndpointConfig::default_with_key(api_key),
            model,
            client: Client::new(),
            sink,
            short_call_effort: None,
        }
    }

    /// Constructs with a custom API URL — useful for pointing at an unreachable address in tests.
    pub fn with_url(
        model: String,
        api_key: String,
        url: String,
        sink: Arc<dyn TelemetrySink>,
    ) -> Self {
        Self {
            endpoint: AnthropicEndpointConfig::with_url_and_key(url, api_key),
            model,
            client: Client::new(),
            sink,
            short_call_effort: None,
        }
    }

    /// Replaces the endpoint / auth / request-shape configuration (#346). Builder-style so the
    /// public constructors keep their signatures (same pattern as ADR-0497's `with_api_key`).
    pub fn with_endpoint_config(mut self, endpoint: AnthropicEndpointConfig) -> Self {
        self.endpoint = endpoint;
        self
    }

    /// Sets a client-side request timeout (default: none, as before). A timeout is never retried
    /// (ADR-0040): it surfaces as a failure after exactly one request. Used by tests; production
    /// keeps the historical "no client timeout".
    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.client = Client::builder()
            .timeout(timeout)
            .build()
            .unwrap_or_else(|_| Client::new());
        self
    }

    /// Pins the `LCG_SHORT_CALL_EFFORT` setting instead of reading the environment (#991).
    pub fn with_short_call_effort(mut self, effort: ShortCallEffort) -> Self {
        self.short_call_effort = Some(effort);
        self
    }

    pub fn model_name(&self) -> &str {
        &self.model
    }

    /// Sizes a short-answer call's first request (#991). On a model that thinks by default the cap
    /// is raised to `max(2048, baseline_cap)` (clamped to `ceiling`) and the configured effort is
    /// requested; thinking is left unset. On every other model the plan is the historical
    /// `baseline_cap` with no effort, so the request bytes are unchanged.
    fn short_call_plan(&self, baseline_cap: u32, ceiling: u32) -> ShortCallPlan {
        if !thinks_by_default(&self.model) {
            return ShortCallPlan {
                max_tokens: baseline_cap,
                effort: None,
            };
        }
        let effort = self.short_call_effort.unwrap_or_else(short_call_effort);
        ShortCallPlan {
            max_tokens: short_call_first_cap(baseline_cap, ceiling),
            effort: effort.as_wire(),
        }
    }

    /// Adds `output_config: {"effort": ...}` when the plan carries an effort. Never touches
    /// `thinking`: disabling it is rejected on models where thinking is always on (#991).
    fn apply_short_call_effort(&self, body: &mut Value, plan: ShortCallPlan) {
        if let (Some(effort), Some(obj)) = (plan.effort, body.as_object_mut()) {
            obj.insert("output_config".to_string(), json!({"effort": effort}));
        }
    }

    /// Reports a first-attempt output-cap hit for a short-answer call (#991).
    fn emit_cap_hit(&self, call: &str, max_tokens: u32) {
        self.sink.emit(TelemetryEvent::ShortCallCapHit {
            ts_ms: now_ms(),
            call: call.to_string(),
            model: self.model.clone(),
            max_tokens,
            thinking_default: thinks_by_default(&self.model),
        });
    }

    /// Prompt caching (`cache_control` on the stable system prefix) applies to every Anthropic
    /// model unless the operator turned it off for a strict gateway (#346). A prefix below the
    /// model's minimum cacheable length is accepted by the API and simply not cached (#961).
    fn caching_enabled(&self) -> bool {
        self.endpoint.prompt_caching
    }

    /// Renders the `system` field: a single text block carrying `cache_control` when caching is
    /// on, the plain string otherwise (strict gateways, `LCG_ANTHROPIC_PROMPT_CACHING=off`).
    fn system_block(&self, text: &str) -> Value {
        if self.caching_enabled() {
            json!([{"type": "text", "text": text, "cache_control": {"type": "ephemeral"}}])
        } else {
            json!(text)
        }
    }

    /// Builds the POST request with URL, auth and version header (header placement only). No
    /// `anthropic-beta` header is sent: prompt caching is generally available (#961). The single
    /// place that decides request headers, so every Anthropic-backed call path shares one gateway
    /// shape (#346 FR-009).
    fn post(&self) -> reqwest::RequestBuilder {
        let mut req = self.client.post(&self.endpoint.url);
        req = match &self.endpoint.auth {
            AnthropicAuth::ApiKey(key) => req.header("x-api-key", key),
            AnthropicAuth::Bearer(token) => req.bearer_auth(token),
        };
        if self.endpoint.version_in == VersionPlacement::Header {
            req = req.header("anthropic-version", &self.endpoint.version);
        }
        req
    }

    /// Applies the configured body shape to a freshly built request body: drops the top-level
    /// `model` when the gateway encodes it in the URL, and carries `anthropic_version` in the
    /// body for Bedrock-style gateways (#346).
    fn shape_body(&self, body: &mut Value) {
        if let Some(obj) = body.as_object_mut() {
            if self.endpoint.omit_model {
                obj.remove("model");
            }
            if self.endpoint.version_in == VersionPlacement::Body {
                obj.insert(
                    "anthropic_version".to_string(),
                    Value::String(self.endpoint.version.clone()),
                );
            }
        }
    }

    /// Sends `body` to the Anthropic Messages API under the shared transient-failure retry policy
    /// (#1015, ADR-1015): 429, 503 and 529 and pre-response transport failures are retried with
    /// jittered exponential backoff, honouring `Retry-After`. `call` names the call type for
    /// telemetry. The retry sits inside every caller's one-shot output-token-cap loop, so the two
    /// budgets are independent (FR-017).
    async fn send_with_retry(
        &self,
        call: &'static str,
        body: &Value,
    ) -> Result<Value, ChatFailure> {
        let ctx = RetryCtx {
            sink: self.sink.clone(),
            call,
            backend: "anthropic",
        };
        retry_transient(
            RetryPolicy::from_env(),
            &ctx,
            || self.send_once(body),
            |f| classify_failure(f, true),
        )
        .await
        .map_err(|f| f.err.with_retries(f.retries))
    }

    /// One attempt. Reads the response body as text before checking status (#306 FR-001:
    /// `.error_for_status()` used to discard the body on a non-2xx status before any caller could
    /// see it), so a caller can capture the complete raw body for
    /// `TelemetryEvent::ExtractionFailure` on failure. A connection-level failure (no response
    /// ever received) is `ChatFailure::Transport` — there is no body to capture for that case,
    /// distinct from a *received* response with an empty or malformed body.
    async fn send_once(&self, body: &Value) -> Result<Value, ChatFailure> {
        let http_resp = self.post().json(body).send().await.map_err(|e| {
            let retryable = is_transport_failure(&e);
            ChatFailure::Transport {
                err: scrub_err(e),
                retryable,
                retries: 0,
            }
        })?;
        let status = http_resp.status();
        let retry_after = retry_after_from_headers(http_resp.headers());
        let text = match http_resp.text().await {
            Ok(t) => t,
            Err(e) => format!("<failed to read response body: {e}>"),
        };
        if !status.is_success() {
            return Err(ChatFailure::Http {
                status: status.as_u16(),
                body: text,
                retry_after,
                retries: 0,
            });
        }
        serde_json::from_str::<Value>(&text).map_err(|_| ChatFailure::Malformed { body: text })
    }

    async fn do_extract_entities(
        &self,
        opts: &ExtractOptions<'_>,
    ) -> Result<(Vec<ExtractedEntity>, usize), Error> {
        let system_text = prompts::entity_system_prompt(opts.source_type, opts.ontology);
        let user_text = prompts::with_document_context(
            opts.document_context,
            prompts::entity_user_prompt_for(
                opts.source_type,
                opts.episode_body,
                opts.custom_instructions,
            ),
        );

        let system_value: Value = self.system_block(&system_text);

        let entity_tool = json!({
            "name": "extract_entities",
            "description": "Extract named entities from the text.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "entities": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": {"type": "string"},
                                "entity_type": {"type": "string"},
                                "summary": {"type": "string"}
                            },
                            "required": ["name", "entity_type", "summary"]
                        }
                    }
                },
                "required": ["entities"]
            }
        });

        let ceiling = resolve_max_tokens_ceiling();
        let chunk_len_bytes = opts.episode_body.len();
        let initial_max_tokens =
            compute_initial_max_tokens(chunk_len_bytes, ExtractionCallType::Entities, ceiling);
        let chunk_key = opts.chunk_key.map(|s| s.to_string());

        let mut body = json!({
            "model": &self.model,
            "max_tokens": initial_max_tokens,
            "system": system_value,
            "tools": [entity_tool],
            "tool_choice": {"type": "tool", "name": "extract_entities"},
            "messages": [{"role": "user", "content": user_text}]
        });
        self.shape_body(&mut body);

        let mut max_tokens_retried = false;
        loop {
            let current_max_tokens = body["max_tokens"]
                .as_u64()
                .unwrap_or(initial_max_tokens as u64) as u32;
            let resp = match self.send_with_retry("extract_entities", &body).await {
                Ok(v) => v,
                Err(ChatFailure::Http {
                    status,
                    body: raw,
                    retries,
                    ..
                }) => {
                    self.sink.emit(TelemetryEvent::ExtractionFailure {
                        ts_ms: now_ms(),
                        model: self.model.clone(),
                        call_type: "entities".to_string(),
                        chunk_key: chunk_key.clone(),
                        classification: "http_error".to_string(),
                        raw_body: raw,
                        finish_reason: None,
                        completion_tokens: None,
                        max_tokens: current_max_tokens,
                        entities_extracted: None,
                    });
                    return Err(Error::Ipc(format!(
                        "entity extraction HTTP {status}{}",
                        retries_suffix(retries)
                    )));
                }
                Err(ChatFailure::Malformed { body: raw }) => {
                    self.sink.emit(TelemetryEvent::ExtractionFailure {
                        ts_ms: now_ms(),
                        model: self.model.clone(),
                        call_type: "entities".to_string(),
                        chunk_key: chunk_key.clone(),
                        classification: "malformed".to_string(),
                        raw_body: raw,
                        finish_reason: None,
                        completion_tokens: None,
                        max_tokens: current_max_tokens,
                        entities_extracted: None,
                    });
                    return Err(Error::Ipc(
                        "entity extraction: response body was not valid JSON".to_string(),
                    ));
                }
                Err(ChatFailure::Transport { err, retries, .. }) => {
                    return Err(transport_error("entity extraction", err, retries))
                }
            };
            self.emit_token_usage(&resp);
            let resp_for_failure = resp.clone();

            match parse_entity_response(resp) {
                EntityOutcome::Success {
                    entities,
                    dropped,
                    decoded_string_array,
                } => {
                    self.sink.emit(TelemetryEvent::StructuredOutputParse {
                        ts_ms: now_ms(),
                        model: self.model.clone(),
                        call_type: "entities".to_string(),
                        outcome: if dropped > 0 { "salvaged" } else { "clean" }.to_string(),
                    });
                    if decoded_string_array {
                        self.sink.emit(TelemetryEvent::StructuredOutputRepair {
                            ts_ms: now_ms(),
                            model: self.model.clone(),
                            call_type: "entities".to_string(),
                            repair: "decoded_string_array".to_string(),
                        });
                    }
                    if max_tokens_retried {
                        self.sink.emit(TelemetryEvent::ExtractionTruncated {
                            ts_ms: now_ms(),
                            model: self.model.clone(),
                            chunk_len_bytes,
                            initial_max_tokens,
                            retry_succeeded: true,
                            chunk_key: chunk_key.clone(),
                        });
                    }
                    return Ok((entities, dropped));
                }
                EntityOutcome::BudgetExhausted => {
                    if !max_tokens_retried {
                        if let Some(next) = next_retry_max_tokens(current_max_tokens, ceiling) {
                            body["max_tokens"] = json!(next);
                            max_tokens_retried = true;
                            continue;
                        }
                    }
                    self.sink.emit(TelemetryEvent::ExtractionTruncated {
                        ts_ms: now_ms(),
                        model: self.model.clone(),
                        chunk_len_bytes,
                        initial_max_tokens,
                        retry_succeeded: false,
                        chunk_key: chunk_key.clone(),
                    });
                    self.emit_extraction_failure(
                        "entities",
                        chunk_key.clone(),
                        "truncation",
                        &resp_for_failure,
                        current_max_tokens,
                        None,
                    );
                    return Err(Error::Ipc(
                        "entity extraction budget exhausted after retry".to_string(),
                    ));
                }
                EntityOutcome::ParseError(e) => {
                    let classification = classify_parse_failure(&e);
                    self.sink.emit(TelemetryEvent::StructuredOutputParse {
                        ts_ms: now_ms(),
                        model: self.model.clone(),
                        call_type: "entities".to_string(),
                        outcome: classification.to_string(),
                    });
                    self.emit_extraction_failure(
                        "entities",
                        chunk_key.clone(),
                        classification,
                        &resp_for_failure,
                        current_max_tokens,
                        None,
                    );
                    return Err(e);
                }
            }
        }
    }

    async fn do_extract_edges(
        &self,
        opts: &ExtractOptions<'_>,
        entity_names: &[String],
    ) -> Result<(Vec<ExtractedEdge>, usize), Error> {
        // FR-001 edge case: an empty (or all-empty-after-sanitizing) entity list has no valid
        // endpoints to constrain the schema `enum` to — skip the call rather than send one.
        let sanitized_names = prompts::sanitize_entity_names(entity_names);
        if sanitized_names.is_empty() {
            return Ok((vec![], 0));
        }

        let system_text = prompts::edge_system_prompt(opts.ontology);
        let user_text = prompts::with_document_context(
            opts.document_context,
            prompts::edge_user_prompt(
                entity_names,
                opts.reference_time,
                opts.episode_body,
                opts.custom_instructions,
            ),
        );

        // `cache_control` on the edge system block covers `tools` + `system`. With the per-batch
        // `enum` tool that prefix changes on every call, so a marker would pay the cache-write
        // premium each time and never read back: only mark it when the tool is stable (#961).
        let stable = self.endpoint.stable_edge_tool;
        let system_value: Value = if stable {
            self.system_block(&system_text)
        } else {
            json!(system_text)
        };

        let edge_tool = build_edge_tool_schema(if stable {
            None
        } else {
            Some(sanitized_names.as_slice())
        });

        let ceiling = resolve_max_tokens_ceiling();
        let chunk_len_bytes = opts.episode_body.len();
        let initial_max_tokens =
            compute_initial_max_tokens(chunk_len_bytes, ExtractionCallType::Edges, ceiling);
        let chunk_key = opts.chunk_key.map(|s| s.to_string());
        let entities_extracted = Some(entity_names.len());

        let mut body = json!({
            "model": &self.model,
            "max_tokens": initial_max_tokens,
            "system": system_value,
            "tools": [edge_tool],
            "tool_choice": {"type": "tool", "name": "extract_edges"},
            "messages": [{"role": "user", "content": user_text}]
        });
        self.shape_body(&mut body);

        let mut max_tokens_retried = false;
        loop {
            let current_max_tokens = body["max_tokens"]
                .as_u64()
                .unwrap_or(initial_max_tokens as u64) as u32;
            let resp = match self.send_with_retry("extract_edges", &body).await {
                Ok(v) => v,
                Err(ChatFailure::Http {
                    status,
                    body: raw,
                    retries,
                    ..
                }) => {
                    self.sink.emit(TelemetryEvent::ExtractionFailure {
                        ts_ms: now_ms(),
                        model: self.model.clone(),
                        call_type: "edges".to_string(),
                        chunk_key: chunk_key.clone(),
                        classification: "http_error".to_string(),
                        raw_body: raw,
                        finish_reason: None,
                        completion_tokens: None,
                        max_tokens: current_max_tokens,
                        entities_extracted,
                    });
                    return Err(Error::Ipc(format!(
                        "edge extraction HTTP {status}{}",
                        retries_suffix(retries)
                    )));
                }
                Err(ChatFailure::Malformed { body: raw }) => {
                    self.sink.emit(TelemetryEvent::ExtractionFailure {
                        ts_ms: now_ms(),
                        model: self.model.clone(),
                        call_type: "edges".to_string(),
                        chunk_key: chunk_key.clone(),
                        classification: "malformed".to_string(),
                        raw_body: raw,
                        finish_reason: None,
                        completion_tokens: None,
                        max_tokens: current_max_tokens,
                        entities_extracted,
                    });
                    return Err(Error::Ipc(
                        "edge extraction: response body was not valid JSON".to_string(),
                    ));
                }
                Err(ChatFailure::Transport { err, retries, .. }) => {
                    return Err(transport_error("edge extraction", err, retries))
                }
            };
            self.emit_token_usage(&resp);
            let resp_for_failure = resp.clone();

            match parse_edge_response(resp) {
                EdgeOutcome::Success {
                    mut edges,
                    dropped,
                    decoded_string_array,
                } => {
                    self.sink.emit(TelemetryEvent::StructuredOutputParse {
                        ts_ms: now_ms(),
                        model: self.model.clone(),
                        call_type: "edges".to_string(),
                        outcome: if dropped > 0 { "salvaged" } else { "clean" }.to_string(),
                    });
                    if decoded_string_array {
                        self.sink.emit(TelemetryEvent::StructuredOutputRepair {
                            ts_ms: now_ms(),
                            model: self.model.clone(),
                            call_type: "edges".to_string(),
                            repair: "decoded_string_array".to_string(),
                        });
                    }
                    if max_tokens_retried {
                        self.sink.emit(TelemetryEvent::ExtractionTruncated {
                            ts_ms: now_ms(),
                            model: self.model.clone(),
                            chunk_len_bytes,
                            initial_max_tokens,
                            retry_succeeded: true,
                            chunk_key: chunk_key.clone(),
                        });
                    }
                    // Normalize relation_type to SCREAMING_SNAKE_CASE.
                    for edge in &mut edges {
                        if let Some(rt) = edge.relation_type.as_ref() {
                            let normalized = normalize_relation_type(rt);
                            if normalized != *rt {
                                eprintln!(
                                    "liminis-context-graph: relation_type normalized: '{}' → '{}'",
                                    rt, normalized
                                );
                                edge.relation_type = Some(normalized);
                            }
                        }
                    }
                    // FR-001: ensure every extracted edge has a non-empty relation_type.
                    // Falls back to a fact-derived value when the LLM omits the field.
                    for edge in &mut edges {
                        match edge.relation_type.as_deref() {
                            None | Some("") => {
                                edge.relation_type =
                                    Some(derive_relation_type_from_fact(&edge.fact));
                            }
                            _ => {}
                        }
                    }
                    return Ok((edges, dropped));
                }
                EdgeOutcome::BudgetExhausted => {
                    if !max_tokens_retried {
                        if let Some(next) = next_retry_max_tokens(current_max_tokens, ceiling) {
                            body["max_tokens"] = json!(next);
                            max_tokens_retried = true;
                            continue;
                        }
                    }
                    self.sink.emit(TelemetryEvent::ExtractionTruncated {
                        ts_ms: now_ms(),
                        model: self.model.clone(),
                        chunk_len_bytes,
                        initial_max_tokens,
                        retry_succeeded: false,
                        chunk_key: chunk_key.clone(),
                    });
                    self.emit_extraction_failure(
                        "edges",
                        chunk_key.clone(),
                        "truncation",
                        &resp_for_failure,
                        current_max_tokens,
                        entities_extracted,
                    );
                    // #307 FR-004: edge budget exhaustion is now fatal, matching the entity
                    // path — Ok(vec![]) made a truncated chunk indistinguishable from one where
                    // the model genuinely found zero edges, corrupting eval measurement (see
                    // ADR-0307). The already-extracted entities are not lost: they are captured
                    // above via `entities_extracted` in the ExtractionFailure record/sidecar.
                    return Err(Error::Ipc(
                        "edge extraction budget exhausted after retry".to_string(),
                    ));
                }
                EdgeOutcome::ParseError(e) => {
                    let classification = classify_parse_failure(&e);
                    self.sink.emit(TelemetryEvent::StructuredOutputParse {
                        ts_ms: now_ms(),
                        model: self.model.clone(),
                        call_type: "edges".to_string(),
                        outcome: classification.to_string(),
                    });
                    self.emit_extraction_failure(
                        "edges",
                        chunk_key.clone(),
                        classification,
                        &resp_for_failure,
                        current_max_tokens,
                        entities_extracted,
                    );
                    return Err(e);
                }
            }
        }
    }

    /// Known asymmetry: if salvage drops every entity, `edges_dropped_malformed` is forced to 0
    /// below because the edge call is never made — edges reference entities by name, so a batch
    /// with zero surviving entities has nothing for the edge schema's `enum` to constrain against.
    /// If the model *also* sent a malformed edge in the same response, that drop is never observed
    /// (`parse_edge_response`/`salvage_items` never runs on it). This mirrors the pre-existing
    /// genuine-zero-entities short-circuit and is considered acceptable: a malformed edge alongside
    /// an all-malformed entity batch would reference entities that don't exist anyway.
    async fn do_extract(&self, opts: ExtractOptions<'_>) -> Result<ExtractionOutcome, Error> {
        let (entities, entities_dropped_malformed) = self.do_extract_entities(&opts).await?;
        if entities.is_empty() {
            return Ok(ExtractionOutcome {
                result: ExtractionResult {
                    entities,
                    edges: vec![],
                },
                entities_dropped_malformed,
                edges_dropped_malformed: 0,
            });
        }
        let entity_names: Vec<String> = entities.iter().map(|e| e.name.clone()).collect();
        let (edges, edges_dropped_malformed) = self.do_extract_edges(&opts, &entity_names).await?;
        Ok(ExtractionOutcome {
            result: ExtractionResult { entities, edges },
            entities_dropped_malformed,
            edges_dropped_malformed,
        })
    }

    async fn do_consolidate_summary(
        &self,
        entity_name: &str,
        existing: &str,
        incoming: &str,
    ) -> Result<String, Error> {
        let (system_text, user_text) =
            crate::summary_merge::consolidation_prompts(entity_name, existing, incoming);
        let system_value: Value = self.system_block(&system_text);
        let ceiling = resolve_max_tokens_ceiling();
        let plan = self.short_call_plan(512, ceiling);
        let mut body = json!({
            "model": &self.model,
            "max_tokens": plan.max_tokens,
            "system": system_value,
            "messages": [{"role": "user", "content": user_text}]
        });
        self.shape_body(&mut body);
        self.apply_short_call_effort(&mut body, plan);

        let mut cap_retried = false;
        loop {
            let resp = self
                .send_with_retry("consolidate_summary", &body)
                .await
                .map_err(Error::from)?;
            self.emit_token_usage_for("consolidate", &resp);
            let content = match anthropic_answer_text(&resp) {
                Ok(text) => text,
                Err(miss) => {
                    if miss.is_max_tokens() && !cap_retried {
                        self.emit_cap_hit("consolidate_summary", plan.max_tokens);
                    }
                    if bump_max_tokens_after_thinking(&mut body, &miss, &mut cap_retried, ceiling) {
                        continue;
                    }
                    return Err(miss.to_error("consolidate_summary"));
                }
            };
            return parse_consolidation_reply(content);
        }
    }

    async fn do_classify_entities(
        &self,
        entities: &[(&str, &str)],
        allowed_types: Option<&[String]>,
    ) -> Result<Vec<String>, Error> {
        if entities.is_empty() {
            return Ok(vec![]);
        }

        let system_text: String = if let Some(types) = allowed_types {
            let type_list = types.join(", ");
            format!(
                "You are a knowledge graph entity classifier. Given a list of entities \
                (name and summary), assign each a specific entity type label from the \
                following allowed types: {type_list}. Do not use any other types. \
                Return ONLY valid JSON: an array of strings, one per input entity, in the same \
                order as the input. If no allowed type fits, return an empty string for that entity."
            )
        } else {
            "You are a knowledge graph entity classifier. Given a list of entities \
            (name and summary), assign each a specific entity type label. Use concise PascalCase \
            labels such as Person, Organization, Location, Concept, Product, Event, Technology. \
            Return ONLY valid JSON: an array of strings, one per input entity, in the same order \
            as the input. Use an empty string for an entity whose type cannot be determined."
                .to_string()
        };

        let system_value: Value = self.system_block(&system_text);

        let input: Vec<Value> = entities
            .iter()
            .map(|(name, summary)| json!({"name": name, "summary": summary}))
            .collect();

        let ceiling = resolve_max_tokens_ceiling();
        let plan = self.short_call_plan(classify_max_tokens(entities.len(), 512), ceiling);
        let initial_max_tokens = plan.max_tokens;
        let mut body = json!({
            "model": &self.model,
            "max_tokens": initial_max_tokens,
            "system": system_value,
            "messages": [
                {
                    "role": "user",
                    "content": format!(
                        "Classify the entity types for:\n\n{}",
                        serde_json::to_string(&input)
                            .map_err(|e| Error::Ipc(format!("failed to serialize entities: {e}")))?
                    )
                }
            ]
        });
        self.shape_body(&mut body);
        self.apply_short_call_effort(&mut body, plan);

        let mut truncation_retried = false;
        loop {
            let resp = self
                .send_with_retry("classify_entities", &body)
                .await
                .map_err(Error::from)?;
            self.emit_token_usage_for("classify", &resp);

            // A response cut off by the output-token limit is never parsed as a complete result
            // (issue #936): retry once with a larger limit, else report truncation.
            if resp["stop_reason"].as_str() == Some("max_tokens") {
                let current = body["max_tokens"]
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(initial_max_tokens);
                if !truncation_retried {
                    self.emit_cap_hit("classify_entities", current);
                }
                match classify_retry_limit(current, ceiling, truncation_retried) {
                    Some(next) => {
                        truncation_retried = true;
                        body["max_tokens"] = json!(next);
                        continue;
                    }
                    None => {
                        // No text block at all: adaptive thinking spent the budget (issue #975).
                        // Name the stop reason and block types rather than reporting a batch
                        // truncation; a truncated *answer* (text present) stays ClassifyTruncated.
                        if let Err(miss) = anthropic_answer_text(&resp) {
                            return Err(miss.to_error("classify_entities"));
                        }
                        return Err(Error::ClassifyTruncated {
                            max_tokens: current,
                        });
                    }
                }
            }

            let content =
                anthropic_answer_text(&resp).map_err(|m| m.to_error("classify_entities"))?;

            let json_str = extract_json_block(content);
            let types: Vec<String> = serde_json::from_str(json_str)?;
            // Ensure length matches input; pad/truncate defensively.
            let mut result = types;
            result.resize(entities.len(), String::new());
            // Server-side enforcement: convert out-of-set responses to empty string (FR-010).
            // Guards against LLMs that ignore the constraint prompt.
            if let Some(types_list) = allowed_types {
                let allowed_set: std::collections::HashSet<&str> =
                    types_list.iter().map(|s| s.as_str()).collect();
                for entry in &mut result {
                    if !entry.is_empty() && !allowed_set.contains(entry.as_str()) {
                        *entry = String::new();
                    }
                }
            }
            return Ok(result);
        }
    }

    async fn do_judge_duplicates(
        &self,
        pairs: &[DuplicatePair],
    ) -> Result<Vec<DedupVerdict>, Error> {
        if pairs.is_empty() {
            return Ok(vec![]);
        }
        let system_value: Value = self.system_block(dedup_judge::JUDGE_SYSTEM_PROMPT);
        let ceiling = resolve_max_tokens_ceiling();
        let plan = self.short_call_plan(dedup_judge::JUDGE_MAX_TOKENS, ceiling);
        let mut body = json!({
            "model": &self.model,
            "max_tokens": plan.max_tokens,
            "system": system_value,
            "messages": [{"role": "user", "content": dedup_judge::user_prompt(pairs)}]
        });
        self.shape_body(&mut body);
        self.apply_short_call_effort(&mut body, plan);

        let mut cap_retried = false;
        loop {
            let resp = self
                .send_with_retry("judge_duplicates", &body)
                .await
                .map_err(Error::from)?;
            self.emit_token_usage_for("dedup", &resp);
            let content = match anthropic_answer_text(&resp) {
                Ok(text) => text,
                Err(miss) => {
                    if miss.is_max_tokens() && !cap_retried {
                        self.emit_cap_hit("judge_duplicates", plan.max_tokens);
                    }
                    if bump_max_tokens_after_thinking(&mut body, &miss, &mut cap_retried, ceiling) {
                        continue;
                    }
                    return Err(miss.to_error("judge_duplicates"));
                }
            };
            return Ok(dedup_judge::parse_verdicts(content, pairs.len()));
        }
    }

    async fn do_classify_relations(
        &self,
        edges: &[(&str, &str)],
        allowed_types: &[(String, Option<String>)],
    ) -> Result<Vec<String>, Error> {
        if edges.is_empty() {
            return Ok(vec![]);
        }

        let type_list: String = allowed_types
            .iter()
            .map(|(name, desc)| match desc.as_deref() {
                Some(d) if !d.is_empty() => format!("{name}: {d}"),
                _ => name.clone(),
            })
            .collect::<Vec<_>>()
            .join("; ");

        let system_text = format!(
            "You are a knowledge graph relation classifier. Given a list of edges (each with a \
            'fact' sentence and its current 'current_type', if any), assign each edge exactly \
            one relation type label from the following allowed types: {type_list}. Do not \
            invent any type outside this list. If none of the allowed types honestly fits the \
            fact, return an empty string for that edge — never guess the nearest type. Return \
            ONLY valid JSON: an array of strings, one per input edge, in the same order as the \
            input."
        );

        let system_value: Value = self.system_block(&system_text);

        let input: Vec<Value> = edges
            .iter()
            .map(|(fact, current_type)| json!({"fact": fact, "current_type": current_type}))
            .collect();

        let ceiling = resolve_max_tokens_ceiling();
        let plan = self.short_call_plan(classify_max_tokens(edges.len(), 1024), ceiling);
        let initial_max_tokens = plan.max_tokens;
        let mut body = json!({
            "model": &self.model,
            "max_tokens": initial_max_tokens,
            "system": system_value,
            "messages": [
                {
                    "role": "user",
                    "content": format!(
                        "Classify the relation types for:\n\n{}",
                        serde_json::to_string(&input)
                            .map_err(|e| Error::Ipc(format!("failed to serialize edges: {e}")))?
                    )
                }
            ]
        });
        self.shape_body(&mut body);
        self.apply_short_call_effort(&mut body, plan);

        let mut truncation_retried = false;
        loop {
            let resp = self
                .send_with_retry("classify_relations", &body)
                .await
                .map_err(Error::from)?;
            self.emit_token_usage_for("classify", &resp);

            // A response cut off by the output-token limit is never parsed as a complete result
            // (issue #936): retry once with a larger limit, else report truncation.
            if resp["stop_reason"].as_str() == Some("max_tokens") {
                let current = body["max_tokens"]
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(initial_max_tokens);
                if !truncation_retried {
                    self.emit_cap_hit("classify_relations", current);
                }
                match classify_retry_limit(current, ceiling, truncation_retried) {
                    Some(next) => {
                        truncation_retried = true;
                        body["max_tokens"] = json!(next);
                        continue;
                    }
                    None => {
                        // No text block at all: adaptive thinking spent the budget (issue #975).
                        // See `do_classify_entities`.
                        if let Err(miss) = anthropic_answer_text(&resp) {
                            return Err(miss.to_error("classify_relations"));
                        }
                        return Err(Error::ClassifyTruncated {
                            max_tokens: current,
                        });
                    }
                }
            }

            let content =
                anthropic_answer_text(&resp).map_err(|m| m.to_error("classify_relations"))?;

            let json_str = extract_json_block(content);
            let types: Vec<String> = serde_json::from_str(json_str)?;
            // Ensure length matches input; pad/truncate defensively.
            let mut result = types;
            result.resize(edges.len(), String::new());
            // Server-side enforcement: convert out-of-set responses to empty string (FR-007).
            // Guards against LLMs that ignore the constraint prompt.
            let allowed_set: std::collections::HashSet<&str> = allowed_types
                .iter()
                .map(|(name, _)| name.as_str())
                .collect();
            for entry in &mut result {
                if !entry.is_empty() && !allowed_set.contains(entry.as_str()) {
                    *entry = String::new();
                }
            }
            return Ok(result);
        }
    }

    fn emit_token_usage(&self, resp: &Value) {
        self.emit_token_usage_for("extraction", resp);
    }

    fn emit_token_usage_for(&self, role: &str, resp: &Value) {
        let usage = &resp["usage"];
        if !usage.is_object() {
            return;
        }
        let input_tokens = usage["input_tokens"].as_u64().unwrap_or(0);
        let output_tokens = usage["output_tokens"].as_u64().unwrap_or(0);
        let cache_read_tokens = usage["cache_read_input_tokens"].as_u64().unwrap_or(0);
        let cache_creation_tokens = usage["cache_creation_input_tokens"].as_u64().unwrap_or(0);
        let estimated_cost_usd = cost_for_usage(
            &self.model,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_creation_tokens,
        );
        self.sink.emit(TelemetryEvent::TokenUsage {
            ts_ms: now_ms(),
            role: role.to_string(),
            model: self.model.clone(),
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_creation_tokens,
            estimated_cost_usd,
        });
    }

    /// Emits `TelemetryEvent::ExtractionFailure` for a truncation or malformed-parse failure
    /// (#306 FR-001) — the HTTP-error case is emitted directly by callers, since it has no
    /// `resp` value to read `stop_reason`/`usage` from. `raw_resp` must be the pre-mutation
    /// clone of the response `parse_entity_response`/`parse_edge_response` would otherwise
    /// destructively consume.
    fn emit_extraction_failure(
        &self,
        call_type: &str,
        chunk_key: Option<String>,
        classification: &str,
        raw_resp: &Value,
        max_tokens: u32,
        entities_extracted: Option<usize>,
    ) {
        self.sink.emit(TelemetryEvent::ExtractionFailure {
            ts_ms: now_ms(),
            model: self.model.clone(),
            call_type: call_type.to_string(),
            chunk_key,
            classification: classification.to_string(),
            raw_body: serde_json::to_string(raw_resp).unwrap_or_default(),
            finish_reason: raw_resp["stop_reason"].as_str().map(String::from),
            completion_tokens: raw_resp["usage"]["output_tokens"].as_u64(),
            max_tokens,
            entities_extracted,
        });
    }
}

impl Extractor for AnthropicExtractor {
    fn extraction_identity(&self) -> Option<String> {
        Some(format!("anthropic:{}", self.model))
    }

    fn extract<'a>(
        &'a self,
        opts: ExtractOptions<'a>,
    ) -> BoxFuture<'a, Result<ExtractionOutcome, Error>> {
        Box::pin(self.do_extract(opts))
    }

    fn classify_entities<'a>(
        &'a self,
        entities: &'a [(&'a str, &'a str)],
        allowed_types: Option<&'a [String]>,
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        Box::pin(self.do_classify_entities(entities, allowed_types))
    }

    fn classify_relations<'a>(
        &'a self,
        edges: &'a [(&'a str, &'a str)],
        allowed_types: &'a [(String, Option<String>)],
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        Box::pin(self.do_classify_relations(edges, allowed_types))
    }

    fn consolidate_summary<'a>(
        &'a self,
        entity_name: &'a str,
        existing: &'a str,
        incoming: &'a str,
    ) -> BoxFuture<'a, Result<String, Error>> {
        Box::pin(self.do_consolidate_summary(entity_name, existing, incoming))
    }

    fn judge_duplicates<'a>(
        &'a self,
        pairs: &'a [DuplicatePair],
    ) -> BoxFuture<'a, Result<Vec<DedupVerdict>, Error>> {
        Box::pin(self.do_judge_duplicates(pairs))
    }
}

// ── EntityOutcome / EdgeOutcome ───────────────────────────────────────────────

enum EntityOutcome {
    Success {
        entities: Vec<ExtractedEntity>,
        dropped: usize,
        /// `true` when the `entities` array arrived string-encoded and was decoded (#1056).
        decoded_string_array: bool,
    },
    BudgetExhausted,
    ParseError(Error),
}

enum EdgeOutcome {
    Success {
        edges: Vec<ExtractedEdge>,
        dropped: usize,
        /// `true` when the `edges` array arrived string-encoded and was decoded (#1056).
        decoded_string_array: bool,
    },
    BudgetExhausted,
    ParseError(Error),
}

/// Deserializes each element of `raw` independently, dropping and counting elements that fail
/// to satisfy `T`'s required fields rather than failing the whole batch (#342 FR-001). This drops
/// an item on *any* deserialize failure — not just a missing `name`/`source_name`/`target_name`,
/// but any other non-defaulted required field too (e.g. a missing `entity_type` or `fact`) — since
/// `T::deserialize` has no way to distinguish which field caused the failure. The wrapper-level
/// check (is the array key present at all, is its value an array) already ran before this is
/// called — `salvage_items` only handles per-item defects, never a structurally broken response
/// (FR-005).
///
/// Also drops and counts items that deserialize successfully but are semantically empty — e.g.
/// an empty or whitespace-only required `String` field, which satisfies `serde` but carries no
/// usable content (#347 FR-001/FR-002). Both failure modes (deserialize failure, semantic
/// emptiness) fold into the same `dropped` count and are indistinguishable to the caller — an
/// item with two blank fields is still counted once, since `is_well_formed` returns a single
/// bool rather than a per-field tally.
fn salvage_items<T: serde::de::DeserializeOwned + RequiredFieldsPresent>(
    raw: Vec<Value>,
) -> (Vec<T>, usize) {
    let mut items = Vec::with_capacity(raw.len());
    let mut dropped = 0usize;
    for value in raw {
        match serde_json::from_value::<T>(value) {
            Ok(item) if item.is_well_formed() => items.push(item),
            Ok(_) | Err(_) => dropped += 1,
        }
    }
    (items, dropped)
}

/// Repairs a model quirk where a nested array parameter arrives as a JSON-encoded *string*
/// (`{"entities": "[{\"name\": …}]"}`) instead of a real array (#1056, community request #1017).
///
/// If `payload[key]` is a `Value::String`, it is parsed as JSON exactly once; the field is replaced
/// only when the result is a `Value::Array`, and `true` is returned. Anything else (an object,
/// invalid JSON, a non-array value, a double-encoded string) leaves the original string in place
/// and returns `false`, so the typed deserialisation that follows fails with the same
/// `schema_invalid` error as before. Never recurses. A non-object payload or an absent key is a
/// no-op (`get_mut`, not indexing, so a bare string/array payload cannot panic).
fn decode_string_array(payload: &mut Value, key: &str) -> bool {
    let Some(field) = payload.get_mut(key) else {
        return false;
    };
    let Value::String(text) = field else {
        return false;
    };
    match serde_json::from_str::<Value>(text) {
        Ok(decoded @ Value::Array(_)) => {
            *field = decoded;
            true
        }
        _ => false,
    }
}

/// Classifies why a response failed to parse, per #314 FR-003: distinguishes content that never
/// parsed as JSON at all (`"malformed"`) from content that parsed as valid JSON but failed
/// schema/field validation, e.g. a genuinely required field missing (`"schema_invalid"`).
/// `serde_json::Error::classify()`'s `Category::Data` covers exactly the latter case; every other
/// category (syntax errors, EOF, I/O) and every non-JSON `Error::Ipc` case (no JSON was ever
/// available to validate against, e.g. a missing tool_use block) fall through to `"malformed"`.
/// Applied uniformly at both providers' `ParseError` sites so `StructuredOutputParse.outcome` and
/// `ExtractionFailure.classification` agree.
fn classify_parse_failure(e: &Error) -> &'static str {
    match e {
        Error::Json(err) if err.classify() == serde_json::error::Category::Data => "schema_invalid",
        _ => "malformed",
    }
}

fn parse_entity_response(mut resp: Value) -> EntityOutcome {
    if resp["stop_reason"].as_str() == Some("max_tokens") {
        return EntityOutcome::BudgetExhausted;
    }

    let tool_block = resp["content"].as_array_mut().and_then(|arr| {
        let idx = arr.iter().position(|b| {
            b["type"].as_str() == Some("tool_use") && b["name"].as_str() == Some("extract_entities")
        })?;
        Some(arr.remove(idx))
    });

    let Some(mut block) = tool_block else {
        return EntityOutcome::ParseError(Error::Ipc(
            "entity extraction response missing tool_use block".to_string(),
        ));
    };

    let mut input = block["input"].take();
    if input.is_null() {
        return EntityOutcome::ParseError(Error::Ipc(
            "entity extraction tool_use block has null input".to_string(),
        ));
    }

    #[derive(serde::Deserialize)]
    struct EntityPayload {
        entities: Vec<Value>,
    }

    let decoded_string_array = decode_string_array(&mut input, "entities");
    match serde_json::from_value::<EntityPayload>(input) {
        Ok(payload) => {
            let (entities, dropped) = salvage_items(payload.entities);
            EntityOutcome::Success {
                entities,
                dropped,
                decoded_string_array,
            }
        }
        Err(e) => EntityOutcome::ParseError(Error::Json(e)),
    }
}

fn parse_edge_response(mut resp: Value) -> EdgeOutcome {
    if resp["stop_reason"].as_str() == Some("max_tokens") {
        return EdgeOutcome::BudgetExhausted;
    }

    let tool_block = resp["content"].as_array_mut().and_then(|arr| {
        let idx = arr.iter().position(|b| {
            b["type"].as_str() == Some("tool_use") && b["name"].as_str() == Some("extract_edges")
        })?;
        Some(arr.remove(idx))
    });

    let Some(mut block) = tool_block else {
        return EdgeOutcome::ParseError(Error::Ipc(
            "edge extraction response missing tool_use block".to_string(),
        ));
    };

    let mut input = block["input"].take();
    if input.is_null() {
        return EdgeOutcome::ParseError(Error::Ipc(
            "edge extraction tool_use block has null input".to_string(),
        ));
    }

    #[derive(serde::Deserialize)]
    struct EdgePayload {
        edges: Vec<Value>,
    }

    let decoded_string_array = decode_string_array(&mut input, "edges");
    match serde_json::from_value::<EdgePayload>(input) {
        Ok(payload) => {
            let (edges, dropped) = salvage_items(payload.edges);
            EdgeOutcome::Success {
                edges,
                dropped,
                decoded_string_array,
            }
        }
        Err(e) => EdgeOutcome::ParseError(Error::Json(e)),
    }
}

// ── OaiExtractor ──────────────────────────────────────────────────────────────

/// Outcome of a failed `OaiExtractor::send_chat`/`send_chat_uds` call.
enum ChatFailure {
    /// A non-2xx status was returned. Carries the complete raw body either way (#306 FR-002).
    /// `retry_after` is the parsed `Retry-After` header, if any; `retries` is how many shared
    /// transient retries were made before this became the final failure (#1015).
    Http {
        status: u16,
        body: String,
        retry_after: Option<Duration>,
        retries: u32,
    },
    /// A 2xx status whose body isn't valid JSON — distinct from `Http` because the HTTP layer
    /// itself succeeded; classified `"malformed"`, not `"http_error"`, at the call site.
    Malformed { body: String },
    /// No response was ever received (connection refused, dial failure, etc.) — there is
    /// nothing to capture as a raw body. `retryable` is true for a failure the shared policy
    /// retries (connect/send failure, UDS dial or re-dial failure) and false for one it must not
    /// (a request-build or serialisation error, a client-side timeout); `retries` as for `Http`.
    Transport {
        err: Error,
        retryable: bool,
        retries: u32,
    },
}

impl ChatFailure {
    /// A retryable pre-response failure.
    #[cfg_attr(not(unix), allow(dead_code))] // only the UDS transport constructs it
    fn transport(err: Error) -> Self {
        ChatFailure::Transport {
            err,
            retryable: true,
            retries: 0,
        }
    }

    /// A pre-response failure no retry can fix.
    #[cfg_attr(not(unix), allow(dead_code))] // only the UDS transport constructs it
    fn fatal_transport(err: Error) -> Self {
        ChatFailure::Transport {
            err,
            retryable: false,
            retries: 0,
        }
    }

    /// Records how many retries preceded this final failure.
    fn with_retries(mut self, n: u32) -> Self {
        match &mut self {
            ChatFailure::Http { retries, .. } | ChatFailure::Transport { retries, .. } => {
                *retries = n
            }
            ChatFailure::Malformed { .. } => {}
        }
        self
    }
}

/// The shared policy's classification of an OpenAI-compatible failure: 429 and 503, and a
/// pre-response transport failure (529 is Anthropic-only, FR-003).
fn classify_chat_failure(f: &ChatFailure) -> Option<Retryable> {
    classify_failure(f, false)
}

/// As [`classify_chat_failure`], with 529 also retryable when `anthropic` (FR-003).
fn classify_failure(f: &ChatFailure, anthropic: bool) -> Option<Retryable> {
    match f {
        ChatFailure::Http {
            status,
            retry_after,
            ..
        } if is_retryable_status(*status, anthropic) => Some(Retryable {
            cause: Cause::Status(*status),
            retry_after: *retry_after,
        }),
        ChatFailure::Transport {
            retryable: true, ..
        } => Some(Retryable {
            cause: Cause::Transport,
            retry_after: None,
        }),
        _ => None,
    }
}

/// The final error for a transport failure: the bare cause when nothing was retried, else it says
/// the call was retried and names the last cause (FR-021).
fn transport_error(label: &str, err: Error, retries: u32) -> Error {
    if retries == 0 {
        err
    } else {
        Error::Ipc(format!(
            "{label} failed after {retries} {}: transport error: {err}",
            if retries == 1 { "retry" } else { "retries" }
        ))
    }
}

impl From<ChatFailure> for Error {
    fn from(e: ChatFailure) -> Self {
        match e {
            ChatFailure::Http {
                status,
                body,
                retries,
                ..
            } => Error::Ipc(format!(
                "chat completion HTTP {status}{}: {body}",
                retries_suffix(retries)
            )),
            ChatFailure::Malformed { body } => Error::Ipc(format!(
                "chat completion: response body was not valid JSON: {body}"
            )),
            ChatFailure::Transport { err, retries, .. } => {
                transport_error("chat completion", err, retries)
            }
        }
    }
}

enum ExtractTransport {
    Http {
        client: Client,
        url: String,
    },
    #[cfg(unix)]
    Uds {
        path: String,
        pool: UdsPool,
    },
}

// ── UDS connection pool ───────────────────────────────────────────────────────
//
// Each chat-completion call over UDS reuses a held HTTP/1.1 connection from a
// small, lazily-populated, bounded pool instead of dialing a fresh UnixStream,
// doing a full handshake, and spawning a detached driver task per call (same
// defect as #229, see `embedder.rs`'s `UdsPool` — this is a deliberately
// independent copy adapted for `serde_json::Value` request/response bodies
// rather than typed embed request/response structs; see ADR-0042).

#[cfg(unix)]
type UdsSender = hyper::client::conn::http1::SendRequest<http_body_util::Full<hyper::body::Bytes>>;

/// Number of held UDS connections. HTTP/1.1 without pipelining serializes one
/// in-flight request per connection, so a small fixed pool (rather than a
/// single connection) keeps concurrent extraction calls from bottlenecking
/// behind each other. Matches the embedder's `UDS_POOL_SIZE` (see ADR-0042).
#[cfg(unix)]
const UDS_POOL_SIZE: usize = 4;

#[cfg(unix)]
struct UdsPool {
    slots: Vec<tokio::sync::Mutex<Option<UdsSender>>>,
    cursor: std::sync::atomic::AtomicUsize,
}

#[cfg(unix)]
impl UdsPool {
    /// Constructs a pool with all slots empty. No dialing happens here —
    /// connections are established lazily on first use of each slot, so
    /// constructing an `OaiExtractor` before the sidecar is listening still
    /// succeeds (FR-002).
    fn new() -> Self {
        let slots = (0..UDS_POOL_SIZE)
            .map(|_| tokio::sync::Mutex::new(None))
            .collect();
        Self {
            slots,
            cursor: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

/// Dials a fresh UnixStream, performs the HTTP/1.1 handshake, and spawns the
/// connection driver task. Used to populate an empty pool slot, or to
/// re-establish a slot whose held connection has broken.
#[cfg(unix)]
async fn dial_uds(path: &str) -> Result<UdsSender, Error> {
    use hyper_util::rt::TokioIo;
    use tokio::net::UnixStream;

    let stream = UnixStream::connect(path)
        .await
        .map_err(|e| Error::Ipc(format!("UDS connect to {path}: {e}")))?;
    let io = TokioIo::new(stream);
    let (sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|e| Error::Ipc(format!("UDS HTTP/1.1 handshake: {e}")))?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    Ok(sender)
}

/// Distinguishes a `send_request` failure (the held connection is dead — the
/// sidecar restarted, idle-closed the socket, etc. — worth one re-dial) from
/// an error that occurred after a request was successfully sent over a
/// healthy connection (bad status, unreadable body, unparseable JSON — not
/// worth re-dialing, since dialing again would return the same result).
#[cfg(unix)]
enum UdsAttemptError {
    ConnectionBroken(Error),
    /// A non-2xx status was returned. Carries the complete raw body either way (#306 FR-002),
    /// read lossily if it isn't valid UTF-8 (Edge Case).
    HttpStatus {
        status: u16,
        body: String,
        retry_after: Option<Duration>,
    },
    /// A 2xx status whose body isn't valid JSON — distinct from `HttpStatus` because the HTTP
    /// layer itself succeeded; classified `"malformed"`, not `"http_error"`, at the call site.
    /// Read lossily if it isn't valid UTF-8 (Edge Case).
    Malformed {
        body: String,
    },
    Other(Error),
}

/// Sends one chat-completion request over `sender` and reads/parses the
/// response. `body_bytes` is a cheaply-clonable `Bytes` so callers can retry a
/// send against a freshly-dialed connection without re-copying the serialized
/// request.
#[cfg(unix)]
async fn send_and_read_uds(
    sender: &mut UdsSender,
    body_bytes: hyper::body::Bytes,
) -> Result<Value, UdsAttemptError> {
    use http_body_util::{BodyExt, Full};
    use hyper::Request;

    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("host", "localhost")
        .body(Full::new(body_bytes))
        .map_err(|e| UdsAttemptError::Other(Error::Ipc(format!("build UDS request: {e}"))))?;

    let resp = sender.send_request(req).await.map_err(|e| {
        UdsAttemptError::ConnectionBroken(Error::Ipc(format!("UDS send request: {e}")))
    })?;

    let status = resp.status();
    // Headers are dropped by `into_body()`, so read `Retry-After` first (#1015).
    let retry_after = retry_after_from_headers(resp.headers());
    // Read the body before checking status (#306 FR-001): with HTTP/1.1 keep-alive, leaving
    // it unread would desync framing for the next request reusing this pooled connection —
    // and a non-2xx/malformed body must still be preserved for `ExtractionFailure` rather
    // than discarded.
    let bytes = resp
        .into_body()
        .collect()
        .await
        .map_err(|e| UdsAttemptError::Other(Error::Ipc(format!("UDS read response body: {e}"))))?
        .to_bytes();

    if !status.is_success() {
        return Err(UdsAttemptError::HttpStatus {
            status: status.as_u16(),
            body: String::from_utf8_lossy(&bytes).into_owned(),
            retry_after,
        });
    }

    serde_json::from_slice(&bytes).map_err(|_| UdsAttemptError::Malformed {
        body: String::from_utf8_lossy(&bytes).into_owned(),
    })
}

/// Guards a pool slot across one send/read span. If dropped while still
/// armed — meaning the extraction future was cancelled mid-flight rather than
/// running to completion (e.g. the `tokio::select!` cancellation race in
/// `episode.rs`) — the slot is cleared so the next use re-dials instead of
/// reusing a connection that may be left in an indeterminate state (partially
/// written request, or an unread stale response).
#[cfg(unix)]
struct PoisonGuard<'a> {
    slot: &'a mut Option<UdsSender>,
    armed: bool,
}

#[cfg(unix)]
impl<'a> PoisonGuard<'a> {
    fn new(slot: &'a mut Option<UdsSender>) -> Self {
        Self { slot, armed: true }
    }

    fn sender_mut(&mut self) -> &mut UdsSender {
        self.slot
            .as_mut()
            .expect("PoisonGuard requires a populated slot")
    }

    /// Marks the send/read span as having completed (successfully or with a
    /// definite, fully-read error) rather than having been dropped mid-flight.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(unix)]
impl Drop for PoisonGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            *self.slot = None;
        }
    }
}

/// Explicit JSON-shape instructions appended to the (reused, provider-agnostic) system prompts.
/// The bundled macOS sidecar — and OpenAI-compatible servers generally — cannot be relied on
/// for function-calling / tool-use (see ADR-0041), so structured output is coerced via
/// `response_format: {"type": "json_object"}` plus a literal shape instruction rather than the
/// Anthropic path's schema-enforced tool use.
const ENTITY_JSON_INSTRUCTION: &str = "\n\nRespond with ONLY a single JSON object of the form \
{\"entities\": [{\"name\": \"...\", \"entity_type\": \"...\", \"summary\": \"...\"}, ...]}. \
No other text, no markdown code fences.";

const EDGE_JSON_INSTRUCTION: &str = "\n\nRespond with ONLY a single JSON object of the form \
{\"edges\": [{\"source_name\": \"...\", \"target_name\": \"...\", \"fact\": \"...\", \
\"relation_type\": \"...\" or null, \"valid_at\": \"...\" or null, \"invalid_at\": \"...\" or null}, ...]}. \
No other text, no markdown code fences.";

/// Out-of-process entity/relationship extraction adapter targeting an OpenAI-compatible
/// `POST /v1/chat/completions` endpoint (FR-001) — e.g. the macOS CoreML sidecar's Foundation
/// Models route (the same process/socket already used for `/v1/embeddings`), or any real
/// OpenAI-compatible server reached via `--extractor-http`.
pub struct OaiExtractor {
    transport: ExtractTransport,
    model: String,
    sink: Arc<dyn TelemetrySink>,
    /// Optional bearer token sent as `Authorization: Bearer <key>` on the HTTP transport only,
    /// read from `LCG_EXTRACTION_API_KEY`. Lets `--extractor-http` target an authenticated
    /// OpenAI-compatible proxy (e.g. a corporate LLM gateway). Never applied to UDS.
    api_key: Option<String>,
}

fn extraction_api_key_from_env() -> Option<String> {
    std::env::var("LCG_EXTRACTION_API_KEY")
        .ok()
        .filter(|k| !k.is_empty())
}

impl OaiExtractor {
    /// Constructs an HTTP-transport extractor pointing at the given `/v1/chat/completions` URL.
    pub fn new_http(
        url: impl Into<String>,
        model: impl Into<String>,
        sink: Arc<dyn TelemetrySink>,
    ) -> Self {
        Self {
            transport: ExtractTransport::Http {
                client: Client::new(),
                url: url.into(),
            },
            model: model.into(),
            sink,
            api_key: extraction_api_key_from_env(),
        }
    }

    /// Constructs a UDS-transport extractor pointing at the given socket path.
    #[cfg(unix)]
    pub fn new_uds(
        path: impl Into<String>,
        model: impl Into<String>,
        sink: Arc<dyn TelemetrySink>,
    ) -> Self {
        Self {
            transport: ExtractTransport::Uds {
                path: path.into(),
                pool: UdsPool::new(),
            },
            model: model.into(),
            sink,
            api_key: None,
        }
    }

    /// Constructs from environment variables — HTTP transport.
    ///
    /// - `LCG_EXTRACTION_URL` (default `http://127.0.0.1:8765/v1/chat/completions`)
    /// - `LCG_EXTRACTION_MODEL` (default `local`)
    /// - `LCG_EXTRACTION_API_KEY` (optional bearer token for the HTTP transport)
    pub fn from_env(sink: Arc<dyn TelemetrySink>) -> Self {
        let url = std::env::var("LCG_EXTRACTION_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:8765/v1/chat/completions".to_string());
        let model = std::env::var("LCG_EXTRACTION_MODEL").unwrap_or_else(|_| "local".to_string());
        Self::new_http(url, model, sink)
    }

    /// Sets (or clears) the bearer token explicitly, overriding `LCG_EXTRACTION_API_KEY`.
    /// Only honoured by the HTTP transport; a UDS extractor ignores it.
    pub fn with_api_key(mut self, api_key: Option<String>) -> Self {
        self.api_key = match &self.transport {
            ExtractTransport::Http { .. } => api_key.filter(|k| !k.is_empty()),
            #[cfg(unix)]
            ExtractTransport::Uds { .. } => None,
        };
        self
    }

    /// Sets a client-side request timeout on the HTTP transport (default: none, as before). A
    /// timeout is never retried (ADR-0040). Used by tests; a UDS extractor has no client timeout
    /// and ignores this.
    // On non-unix targets `Http` is the only variant, so the pattern is irrefutable.
    #[cfg_attr(not(unix), allow(irrefutable_let_patterns))]
    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        if let ExtractTransport::Http { client, .. } = &mut self.transport {
            *client = Client::builder()
                .timeout(timeout)
                .build()
                .unwrap_or_else(|_| Client::new());
        }
        self
    }

    pub fn model_name(&self) -> &str {
        &self.model
    }

    /// Returns `("uds"|"http", endpoint_string)` for the startup log line.
    pub fn transport_info(&self) -> (&'static str, String) {
        match &self.transport {
            ExtractTransport::Http { url, .. } => ("http", url.clone()),
            #[cfg(unix)]
            ExtractTransport::Uds { path, .. } => ("uds", path.clone()),
        }
    }

    /// Telemetry label for the configured transport.
    fn backend_label(&self) -> &'static str {
        match &self.transport {
            ExtractTransport::Http { .. } => "oai_http",
            #[cfg(unix)]
            ExtractTransport::Uds { .. } => "oai_uds",
        }
    }

    /// Sends one chat-completion request under the shared transient-failure retry policy
    /// (#1015, ADR-1015): 429/503 and pre-response transport failures are retried with jittered
    /// exponential backoff, honouring `Retry-After`. The retry wraps [`Self::send_chat_once`], so
    /// a UDS pool slot is released while sleeping and the slot's one-shot re-dial stays inside a
    /// single attempt. `call` names the call type for telemetry.
    async fn send_chat(
        &self,
        call: &'static str,
        system_text: &str,
        user_text: &str,
        max_tokens: u32,
    ) -> Result<Value, ChatFailure> {
        let body = json!({
            "model": &self.model,
            "max_tokens": max_tokens,
            "response_format": {"type": "json_object"},
            "messages": [
                {"role": "system", "content": system_text},
                {"role": "user", "content": user_text}
            ]
        });
        let ctx = RetryCtx {
            sink: self.sink.clone(),
            call,
            backend: self.backend_label(),
        };
        retry_transient(
            RetryPolicy::from_env(),
            &ctx,
            || self.send_chat_once(&body),
            classify_chat_failure,
        )
        .await
        .map_err(|f| f.err.with_retries(f.retries))
    }

    /// One attempt: a single request and its response, with no retry of its own (UDS aside, see
    /// [`Self::send_chat_uds`]).
    async fn send_chat_once(&self, body: &Value) -> Result<Value, ChatFailure> {
        match &self.transport {
            ExtractTransport::Http { client, url } => {
                let mut req = client.post(url).json(body);
                if let Some(key) = &self.api_key {
                    req = req.bearer_auth(key);
                }
                let resp = req.send().await.map_err(|e| {
                    let retryable = is_transport_failure(&e);
                    // Scrubbed: `reqwest`'s Display embeds the URL (#346 FR-010).
                    ChatFailure::Transport {
                        err: scrub_err(e),
                        retryable,
                        retries: 0,
                    }
                })?;
                // Read the body before checking status (#306 FR-001): `.error_for_status()`
                // discards it on a non-2xx status before any caller could see it.
                let status = resp.status();
                let retry_after = retry_after_from_headers(resp.headers());
                let text = match resp.text().await {
                    Ok(t) => t,
                    Err(e) => format!("<failed to read response body: {e}>"),
                };
                if !status.is_success() {
                    return Err(ChatFailure::Http {
                        status: status.as_u16(),
                        body: text,
                        retry_after,
                        retries: 0,
                    });
                }
                serde_json::from_str::<Value>(&text)
                    .map_err(|_| ChatFailure::Malformed { body: text })
            }
            #[cfg(unix)]
            ExtractTransport::Uds { path, pool } => self.send_chat_uds(path, pool, body).await,
        }
    }

    /// Sends one chat-completion request over a pooled UDS connection. Picks
    /// a slot by round-robin, lazily dials it if empty, and on a
    /// broken-connection failure (the sidecar restarted, idle-closed the
    /// socket, etc.) clears the slot and retries exactly once against a
    /// freshly-dialed connection.
    #[cfg(unix)]
    async fn send_chat_uds(
        &self,
        path: &str,
        pool: &UdsPool,
        body: &Value,
    ) -> Result<Value, ChatFailure> {
        let idx = pool
            .cursor
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            % pool.slots.len();
        let mut slot = pool.slots[idx].lock().await;

        let body_bytes = hyper::body::Bytes::from(serde_json::to_vec(body).map_err(|e| {
            ChatFailure::fatal_transport(Error::Ipc(format!(
                "serialize chat completion request: {e}"
            )))
        })?);

        if slot.is_none() {
            *slot = Some(dial_uds(path).await.map_err(ChatFailure::transport)?);
        }

        let first = {
            let mut guard = PoisonGuard::new(&mut slot);
            let result = send_and_read_uds(guard.sender_mut(), body_bytes.clone()).await;
            // The span completed (successfully or with a definite, fully-read
            // error) rather than being dropped mid-flight — safe to disarm
            // regardless of outcome; a ConnectionBroken outcome is handled
            // explicitly below by clearing the slot before redialing.
            guard.disarm();
            result
        };

        match first {
            Ok(resp) => Ok(resp),
            Err(UdsAttemptError::HttpStatus {
                status,
                body,
                retry_after,
            }) => Err(ChatFailure::Http {
                status,
                body,
                retry_after,
                retries: 0,
            }),
            Err(UdsAttemptError::Malformed { body }) => Err(ChatFailure::Malformed { body }),
            Err(UdsAttemptError::Other(e)) => Err(ChatFailure::fatal_transport(e)),
            Err(UdsAttemptError::ConnectionBroken(_)) => {
                *slot = None;
                *slot = Some(dial_uds(path).await.map_err(ChatFailure::transport)?);
                let mut guard = PoisonGuard::new(&mut slot);
                let result = send_and_read_uds(guard.sender_mut(), body_bytes).await;
                guard.disarm();
                drop(guard);
                match result {
                    Ok(resp) => Ok(resp),
                    Err(UdsAttemptError::HttpStatus {
                        status,
                        body,
                        retry_after,
                    }) => Err(ChatFailure::Http {
                        status,
                        body,
                        retry_after,
                        retries: 0,
                    }),
                    Err(UdsAttemptError::Malformed { body }) => {
                        Err(ChatFailure::Malformed { body })
                    }
                    Err(UdsAttemptError::Other(e)) => Err(ChatFailure::fatal_transport(e)),
                    Err(UdsAttemptError::ConnectionBroken(e)) => {
                        // The redial-and-retry also failed against a fresh
                        // connection — don't leave the known-bad sender in
                        // the slot for the next unrelated call to trip over.
                        *slot = None;
                        Err(ChatFailure::transport(e))
                    }
                }
            }
        }
    }

    /// Maps the OpenAI-compatible `usage` object (`prompt_tokens`/`completion_tokens` — different
    /// field names than Anthropic's `input_tokens`/`output_tokens`) onto the same telemetry event.
    /// No-ops (FR-009) when `usage` is absent, matching non-compliant local servers.
    fn emit_token_usage(&self, resp: &Value) {
        self.emit_token_usage_for("extraction", resp);
    }

    fn emit_token_usage_for(&self, role: &str, resp: &Value) {
        let usage = &resp["usage"];
        if !usage.is_object() {
            return;
        }
        let input_tokens = usage["prompt_tokens"].as_u64().unwrap_or(0);
        let output_tokens = usage["completion_tokens"].as_u64().unwrap_or(0);
        // Local models are never present in the Anthropic pricing table, so this naturally
        // returns None — no special-casing needed to satisfy FR-009's "no-op gracefully".
        let estimated_cost_usd = cost_for_usage(&self.model, input_tokens, output_tokens, 0, 0);
        self.sink.emit(TelemetryEvent::TokenUsage {
            ts_ms: now_ms(),
            role: role.to_string(),
            model: self.model.clone(),
            input_tokens,
            output_tokens,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            estimated_cost_usd,
        });
    }

    /// Emits `TelemetryEvent::ExtractionFailure` for a truncation or malformed-parse failure
    /// (#306 FR-001) — the HTTP-error case is emitted directly by callers via `ChatFailure`,
    /// since it has no `resp` value to read `finish_reason`/`usage` from. `raw_resp` is a
    /// borrow, not a destructive-consumed value, since `parse_oai_entity_response`/
    /// `parse_oai_edge_response` take `&Value` and never mutate it.
    fn emit_extraction_failure(
        &self,
        call_type: &str,
        chunk_key: Option<String>,
        classification: &str,
        raw_resp: &Value,
        max_tokens: u32,
        entities_extracted: Option<usize>,
    ) {
        self.sink.emit(TelemetryEvent::ExtractionFailure {
            ts_ms: now_ms(),
            model: self.model.clone(),
            call_type: call_type.to_string(),
            chunk_key,
            classification: classification.to_string(),
            raw_body: serde_json::to_string(raw_resp).unwrap_or_default(),
            finish_reason: oai_finish_reason(raw_resp).map(String::from),
            completion_tokens: raw_resp["usage"]["completion_tokens"].as_u64(),
            max_tokens,
            entities_extracted,
        });
    }

    async fn do_extract_entities(
        &self,
        opts: &ExtractOptions<'_>,
    ) -> Result<(Vec<ExtractedEntity>, usize), Error> {
        let system_text = format!(
            "{}{}",
            prompts::entity_system_prompt(opts.source_type, opts.ontology),
            ENTITY_JSON_INSTRUCTION
        );
        let user_text = prompts::with_document_context(
            opts.document_context,
            prompts::entity_user_prompt_for(
                opts.source_type,
                opts.episode_body,
                opts.custom_instructions,
            ),
        );

        let ceiling = resolve_max_tokens_ceiling();
        let chunk_len_bytes = opts.episode_body.len();
        let initial_max_tokens =
            compute_initial_max_tokens(chunk_len_bytes, ExtractionCallType::Entities, ceiling);
        let chunk_key = opts.chunk_key.map(|s| s.to_string());
        let mut max_tokens = initial_max_tokens;
        let mut max_tokens_retried = false;

        loop {
            let resp = match self
                .send_chat("extract_entities", &system_text, &user_text, max_tokens)
                .await
            {
                Ok(v) => v,
                Err(ChatFailure::Http {
                    status,
                    body,
                    retries,
                    ..
                }) => {
                    self.sink.emit(TelemetryEvent::ExtractionFailure {
                        ts_ms: now_ms(),
                        model: self.model.clone(),
                        call_type: "entities".to_string(),
                        chunk_key: chunk_key.clone(),
                        classification: "http_error".to_string(),
                        raw_body: body,
                        finish_reason: None,
                        completion_tokens: None,
                        max_tokens,
                        entities_extracted: None,
                    });
                    return Err(Error::Ipc(format!(
                        "entity extraction HTTP {status}{}",
                        retries_suffix(retries)
                    )));
                }
                Err(ChatFailure::Malformed { body }) => {
                    self.sink.emit(TelemetryEvent::ExtractionFailure {
                        ts_ms: now_ms(),
                        model: self.model.clone(),
                        call_type: "entities".to_string(),
                        chunk_key: chunk_key.clone(),
                        classification: "malformed".to_string(),
                        raw_body: body,
                        finish_reason: None,
                        completion_tokens: None,
                        max_tokens,
                        entities_extracted: None,
                    });
                    return Err(Error::Ipc(
                        "entity extraction: response body was not valid JSON".to_string(),
                    ));
                }
                Err(ChatFailure::Transport { err, retries, .. }) => {
                    return Err(transport_error("entity extraction", err, retries))
                }
            };
            self.emit_token_usage(&resp);

            match parse_oai_entity_response(&resp) {
                OaiChatOutcome::Success {
                    value: entities,
                    defensive_parse,
                    dropped,
                    decoded_string_array,
                } => {
                    self.sink.emit(TelemetryEvent::StructuredOutputParse {
                        ts_ms: now_ms(),
                        model: self.model.clone(),
                        call_type: "entities".to_string(),
                        outcome: if dropped > 0 {
                            "salvaged"
                        } else if defensive_parse {
                            "recovered"
                        } else {
                            "clean"
                        }
                        .to_string(),
                    });
                    if decoded_string_array {
                        self.sink.emit(TelemetryEvent::StructuredOutputRepair {
                            ts_ms: now_ms(),
                            model: self.model.clone(),
                            call_type: "entities".to_string(),
                            repair: "decoded_string_array".to_string(),
                        });
                    }
                    if max_tokens_retried {
                        self.sink.emit(TelemetryEvent::ExtractionTruncated {
                            ts_ms: now_ms(),
                            model: self.model.clone(),
                            chunk_len_bytes,
                            initial_max_tokens,
                            retry_succeeded: true,
                            chunk_key: chunk_key.clone(),
                        });
                    }
                    if !entities.is_empty() {
                        let missing_summary =
                            entities.iter().filter(|e| e.summary.is_empty()).count();
                        self.sink.emit(TelemetryEvent::EntitiesMissingSummary {
                            ts_ms: now_ms(),
                            model: self.model.clone(),
                            chunk_key: chunk_key.clone(),
                            entities_extracted: entities.len(),
                            missing_summary,
                        });
                    }
                    return Ok((entities, dropped));
                }
                OaiChatOutcome::BudgetExhausted => {
                    if !max_tokens_retried {
                        if let Some(next) = next_retry_max_tokens(max_tokens, ceiling) {
                            max_tokens = next;
                            max_tokens_retried = true;
                            continue;
                        }
                    }
                    self.sink.emit(TelemetryEvent::ExtractionTruncated {
                        ts_ms: now_ms(),
                        model: self.model.clone(),
                        chunk_len_bytes,
                        initial_max_tokens,
                        retry_succeeded: false,
                        chunk_key: chunk_key.clone(),
                    });
                    self.emit_extraction_failure(
                        "entities",
                        chunk_key.clone(),
                        "truncation",
                        &resp,
                        max_tokens,
                        None,
                    );
                    return Err(Error::Ipc(
                        "entity extraction budget exhausted after retry".to_string(),
                    ));
                }
                OaiChatOutcome::ParseError(e) => {
                    let classification = classify_parse_failure(&e);
                    self.sink.emit(TelemetryEvent::StructuredOutputParse {
                        ts_ms: now_ms(),
                        model: self.model.clone(),
                        call_type: "entities".to_string(),
                        outcome: classification.to_string(),
                    });
                    self.emit_extraction_failure(
                        "entities",
                        chunk_key.clone(),
                        classification,
                        &resp,
                        max_tokens,
                        None,
                    );
                    return Err(e);
                }
            }
        }
    }

    async fn do_extract_edges(
        &self,
        opts: &ExtractOptions<'_>,
        entity_names: &[String],
    ) -> Result<(Vec<ExtractedEdge>, usize), Error> {
        let system_text = format!(
            "{}{}",
            prompts::edge_system_prompt(opts.ontology),
            EDGE_JSON_INSTRUCTION
        );
        let user_text = prompts::with_document_context(
            opts.document_context,
            prompts::edge_user_prompt(
                entity_names,
                opts.reference_time,
                opts.episode_body,
                opts.custom_instructions,
            ),
        );

        let ceiling = resolve_max_tokens_ceiling();
        let chunk_len_bytes = opts.episode_body.len();
        let initial_max_tokens =
            compute_initial_max_tokens(chunk_len_bytes, ExtractionCallType::Edges, ceiling);
        let chunk_key = opts.chunk_key.map(|s| s.to_string());
        let entities_extracted = Some(entity_names.len());
        let mut max_tokens = initial_max_tokens;
        let mut max_tokens_retried = false;

        loop {
            let resp = match self
                .send_chat("extract_edges", &system_text, &user_text, max_tokens)
                .await
            {
                Ok(v) => v,
                Err(ChatFailure::Http {
                    status,
                    body,
                    retries,
                    ..
                }) => {
                    self.sink.emit(TelemetryEvent::ExtractionFailure {
                        ts_ms: now_ms(),
                        model: self.model.clone(),
                        call_type: "edges".to_string(),
                        chunk_key: chunk_key.clone(),
                        classification: "http_error".to_string(),
                        raw_body: body,
                        finish_reason: None,
                        completion_tokens: None,
                        max_tokens,
                        entities_extracted,
                    });
                    return Err(Error::Ipc(format!(
                        "edge extraction HTTP {status}{}",
                        retries_suffix(retries)
                    )));
                }
                Err(ChatFailure::Malformed { body }) => {
                    self.sink.emit(TelemetryEvent::ExtractionFailure {
                        ts_ms: now_ms(),
                        model: self.model.clone(),
                        call_type: "edges".to_string(),
                        chunk_key: chunk_key.clone(),
                        classification: "malformed".to_string(),
                        raw_body: body,
                        finish_reason: None,
                        completion_tokens: None,
                        max_tokens,
                        entities_extracted,
                    });
                    return Err(Error::Ipc(
                        "edge extraction: response body was not valid JSON".to_string(),
                    ));
                }
                Err(ChatFailure::Transport { err, retries, .. }) => {
                    return Err(transport_error("edge extraction", err, retries))
                }
            };
            self.emit_token_usage(&resp);

            match parse_oai_edge_response(&resp) {
                OaiChatOutcome::Success {
                    value: mut edges,
                    defensive_parse,
                    dropped,
                    decoded_string_array,
                } => {
                    self.sink.emit(TelemetryEvent::StructuredOutputParse {
                        ts_ms: now_ms(),
                        model: self.model.clone(),
                        call_type: "edges".to_string(),
                        outcome: if dropped > 0 {
                            "salvaged"
                        } else if defensive_parse {
                            "recovered"
                        } else {
                            "clean"
                        }
                        .to_string(),
                    });
                    if decoded_string_array {
                        self.sink.emit(TelemetryEvent::StructuredOutputRepair {
                            ts_ms: now_ms(),
                            model: self.model.clone(),
                            call_type: "edges".to_string(),
                            repair: "decoded_string_array".to_string(),
                        });
                    }
                    if max_tokens_retried {
                        self.sink.emit(TelemetryEvent::ExtractionTruncated {
                            ts_ms: now_ms(),
                            model: self.model.clone(),
                            chunk_len_bytes,
                            initial_max_tokens,
                            retry_succeeded: true,
                            chunk_key: chunk_key.clone(),
                        });
                    }
                    // Normalize relation_type to SCREAMING_SNAKE_CASE (FR-012).
                    for edge in &mut edges {
                        if let Some(rt) = edge.relation_type.as_ref() {
                            let normalized = normalize_relation_type(rt);
                            if normalized != *rt {
                                edge.relation_type = Some(normalized);
                            }
                        }
                    }
                    // FR-012: ensure every extracted edge has a non-empty relation_type, falling
                    // back to a fact-derived value when the local model omits the field — the
                    // same fallback the Anthropic path applies.
                    for edge in &mut edges {
                        match edge.relation_type.as_deref() {
                            None | Some("") => {
                                edge.relation_type =
                                    Some(derive_relation_type_from_fact(&edge.fact));
                            }
                            _ => {}
                        }
                    }
                    return Ok((edges, dropped));
                }
                OaiChatOutcome::BudgetExhausted => {
                    if !max_tokens_retried {
                        if let Some(next) = next_retry_max_tokens(max_tokens, ceiling) {
                            max_tokens = next;
                            max_tokens_retried = true;
                            continue;
                        }
                    }
                    self.sink.emit(TelemetryEvent::ExtractionTruncated {
                        ts_ms: now_ms(),
                        model: self.model.clone(),
                        chunk_len_bytes,
                        initial_max_tokens,
                        retry_succeeded: false,
                        chunk_key: chunk_key.clone(),
                    });
                    self.emit_extraction_failure(
                        "edges",
                        chunk_key.clone(),
                        "truncation",
                        &resp,
                        max_tokens,
                        entities_extracted,
                    );
                    // #307 FR-004: edge budget exhaustion is now fatal, matching the entity
                    // path — Ok(vec![]) made a truncated chunk indistinguishable from one where
                    // the model genuinely found zero edges, corrupting eval measurement (see
                    // ADR-0307). The already-extracted entities are not lost: they are captured
                    // above via `entities_extracted` in the ExtractionFailure record/sidecar.
                    return Err(Error::Ipc(
                        "edge extraction budget exhausted after retry".to_string(),
                    ));
                }
                OaiChatOutcome::ParseError(e) => {
                    let classification = classify_parse_failure(&e);
                    self.sink.emit(TelemetryEvent::StructuredOutputParse {
                        ts_ms: now_ms(),
                        model: self.model.clone(),
                        call_type: "edges".to_string(),
                        outcome: classification.to_string(),
                    });
                    self.emit_extraction_failure(
                        "edges",
                        chunk_key.clone(),
                        classification,
                        &resp,
                        max_tokens,
                        entities_extracted,
                    );
                    return Err(e);
                }
            }
        }
    }

    /// Known asymmetry: if salvage drops every entity, `edges_dropped_malformed` is forced to 0
    /// below because the edge call is never made — edges reference entities by name, so a batch
    /// with zero surviving entities has nothing for the edge schema's `enum` to constrain against.
    /// If the model *also* sent a malformed edge in the same response, that drop is never observed
    /// (`parse_edge_response`/`salvage_items` never runs on it). This mirrors the pre-existing
    /// genuine-zero-entities short-circuit and is considered acceptable: a malformed edge alongside
    /// an all-malformed entity batch would reference entities that don't exist anyway.
    async fn do_extract(&self, opts: ExtractOptions<'_>) -> Result<ExtractionOutcome, Error> {
        let (entities, entities_dropped_malformed) = self.do_extract_entities(&opts).await?;
        if entities.is_empty() {
            return Ok(ExtractionOutcome {
                result: ExtractionResult {
                    entities,
                    edges: vec![],
                },
                entities_dropped_malformed,
                edges_dropped_malformed: 0,
            });
        }
        let entity_names: Vec<String> = entities.iter().map(|e| e.name.clone()).collect();
        let (edges, edges_dropped_malformed) = self.do_extract_edges(&opts, &entity_names).await?;
        Ok(ExtractionOutcome {
            result: ExtractionResult { entities, edges },
            entities_dropped_malformed,
            edges_dropped_malformed,
        })
    }

    async fn do_consolidate_summary(
        &self,
        entity_name: &str,
        existing: &str,
        incoming: &str,
    ) -> Result<String, Error> {
        let (system_text, user_text) =
            crate::summary_merge::consolidation_prompts(entity_name, existing, incoming);
        let resp = self
            .send_chat("consolidate_summary", &system_text, &user_text, 512)
            .await?;
        self.emit_token_usage(&resp);
        let content = oai_message_content(&resp).ok_or_else(|| {
            Error::Ipc("consolidate_summary response missing message content".to_string())
        })?;
        parse_consolidation_reply(content)
    }

    async fn do_classify_entities(
        &self,
        entities: &[(&str, &str)],
        allowed_types: Option<&[String]>,
    ) -> Result<Vec<String>, Error> {
        if entities.is_empty() {
            return Ok(vec![]);
        }

        let system_text: String = if let Some(types) = allowed_types {
            let type_list = types.join(", ");
            format!(
                "You are a knowledge graph entity classifier. Given a list of entities \
                (name and summary), assign each a specific entity type label from the \
                following allowed types: {type_list}. Do not use any other types. \
                Respond with ONLY a single JSON object of the form {{\"types\": [...]}}: an \
                array of strings, one per input entity, in the same order as the input. If no \
                allowed type fits, use an empty string for that entity. No other text, no \
                markdown code fences."
            )
        } else {
            "You are a knowledge graph entity classifier. Given a list of entities \
            (name and summary), assign each a specific entity type label. Use concise PascalCase \
            labels such as Person, Organization, Location, Concept, Product, Event, Technology. \
            Respond with ONLY a single JSON object of the form {\"types\": [...]}: an array of \
            strings, one per input entity, in the same order as the input. Use an empty string \
            for an entity whose type cannot be determined. No other text, no markdown code \
            fences."
                .to_string()
        };

        let input: Vec<Value> = entities
            .iter()
            .map(|(name, summary)| json!({"name": name, "summary": summary}))
            .collect();
        let user_text = format!(
            "Classify the entity types for:\n\n{}",
            serde_json::to_string(&input)
                .map_err(|e| Error::Ipc(format!("failed to serialize entities: {e}")))?
        );

        let ceiling = resolve_max_tokens_ceiling();
        let mut max_tokens = classify_max_tokens(entities.len(), 512);
        let mut truncation_retried = false;
        let resp = loop {
            let resp = self
                .send_chat("classify_entities", &system_text, &user_text, max_tokens)
                .await?;
            self.emit_token_usage_for("classify", &resp);
            // A response cut off by the output-token limit is never parsed as a complete result
            // (issue #936): retry once with a larger limit, else report truncation.
            if oai_finish_reason(&resp) == Some("length") {
                match classify_retry_limit(max_tokens, ceiling, truncation_retried) {
                    Some(next) => {
                        truncation_retried = true;
                        max_tokens = next;
                        continue;
                    }
                    None => return Err(Error::ClassifyTruncated { max_tokens }),
                }
            }
            break resp;
        };

        let content = oai_message_content(&resp).ok_or_else(|| {
            Error::Ipc("classify_entities response missing message content".to_string())
        })?;

        let json_str = extract_json_block(content);
        #[derive(serde::Deserialize)]
        struct TypesPayload {
            types: Vec<String>,
        }
        let payload: TypesPayload = serde_json::from_str(json_str)?;
        let mut result = payload.types;
        result.resize(entities.len(), String::new());
        // Server-side enforcement: convert out-of-set responses to empty string (FR-003).
        if let Some(types_list) = allowed_types {
            let allowed_set: std::collections::HashSet<&str> =
                types_list.iter().map(|s| s.as_str()).collect();
            for entry in &mut result {
                if !entry.is_empty() && !allowed_set.contains(entry.as_str()) {
                    *entry = String::new();
                }
            }
        }
        Ok(result)
    }

    async fn do_judge_duplicates(
        &self,
        pairs: &[DuplicatePair],
    ) -> Result<Vec<DedupVerdict>, Error> {
        if pairs.is_empty() {
            return Ok(vec![]);
        }
        let resp = self
            .send_chat(
                "judge_duplicates",
                dedup_judge::JUDGE_SYSTEM_PROMPT,
                &dedup_judge::user_prompt(pairs),
                dedup_judge::JUDGE_MAX_TOKENS,
            )
            .await?;
        self.emit_token_usage_for("dedup", &resp);
        let content = oai_message_content(&resp).ok_or_else(|| {
            Error::Ipc("judge_duplicates response missing message content".to_string())
        })?;
        Ok(dedup_judge::parse_verdicts(content, pairs.len()))
    }

    async fn do_classify_relations(
        &self,
        edges: &[(&str, &str)],
        allowed_types: &[(String, Option<String>)],
    ) -> Result<Vec<String>, Error> {
        if edges.is_empty() {
            return Ok(vec![]);
        }

        let type_list: String = allowed_types
            .iter()
            .map(|(name, desc)| match desc.as_deref() {
                Some(d) if !d.is_empty() => format!("{name}: {d}"),
                _ => name.clone(),
            })
            .collect::<Vec<_>>()
            .join("; ");

        let system_text = format!(
            "You are a knowledge graph relation classifier. Given a list of edges (each with a \
            'fact' sentence and its current 'current_type', if any), assign each edge exactly \
            one relation type label from the following allowed types: {type_list}. Do not \
            invent any type outside this list. If none of the allowed types honestly fits the \
            fact, use an empty string for that edge — never guess the nearest type. Respond \
            with ONLY a single JSON object of the form {{\"types\": [...]}}: an array of \
            strings, one per input edge, in the same order as the input. No other text, no \
            markdown code fences."
        );

        let input: Vec<Value> = edges
            .iter()
            .map(|(fact, current_type)| json!({"fact": fact, "current_type": current_type}))
            .collect();
        let user_text = format!(
            "Classify the relation types for:\n\n{}",
            serde_json::to_string(&input)
                .map_err(|e| Error::Ipc(format!("failed to serialize edges: {e}")))?
        );

        let ceiling = resolve_max_tokens_ceiling();
        let mut max_tokens = classify_max_tokens(edges.len(), 1024);
        let mut truncation_retried = false;
        let resp = loop {
            let resp = self
                .send_chat("classify_relations", &system_text, &user_text, max_tokens)
                .await?;
            self.emit_token_usage_for("classify", &resp);
            // A response cut off by the output-token limit is never parsed as a complete result
            // (issue #936): retry once with a larger limit, else report truncation.
            if oai_finish_reason(&resp) == Some("length") {
                match classify_retry_limit(max_tokens, ceiling, truncation_retried) {
                    Some(next) => {
                        truncation_retried = true;
                        max_tokens = next;
                        continue;
                    }
                    None => return Err(Error::ClassifyTruncated { max_tokens }),
                }
            }
            break resp;
        };

        let content = oai_message_content(&resp).ok_or_else(|| {
            Error::Ipc("classify_relations response missing message content".to_string())
        })?;

        let json_str = extract_json_block(content);
        #[derive(serde::Deserialize)]
        struct TypesPayload {
            types: Vec<String>,
        }
        let payload: TypesPayload = serde_json::from_str(json_str)?;
        let mut result = payload.types;
        result.resize(edges.len(), String::new());
        // Server-side enforcement: convert out-of-set responses to empty string (FR-003).
        let allowed_set: std::collections::HashSet<&str> = allowed_types
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        for entry in &mut result {
            if !entry.is_empty() && !allowed_set.contains(entry.as_str()) {
                *entry = String::new();
            }
        }
        Ok(result)
    }
}

impl Extractor for OaiExtractor {
    fn extraction_identity(&self) -> Option<String> {
        Some(format!("oai:{}", self.model))
    }

    fn extract<'a>(
        &'a self,
        opts: ExtractOptions<'a>,
    ) -> BoxFuture<'a, Result<ExtractionOutcome, Error>> {
        Box::pin(self.do_extract(opts))
    }

    fn classify_entities<'a>(
        &'a self,
        entities: &'a [(&'a str, &'a str)],
        allowed_types: Option<&'a [String]>,
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        Box::pin(self.do_classify_entities(entities, allowed_types))
    }

    fn classify_relations<'a>(
        &'a self,
        edges: &'a [(&'a str, &'a str)],
        allowed_types: &'a [(String, Option<String>)],
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        Box::pin(self.do_classify_relations(edges, allowed_types))
    }

    fn consolidate_summary<'a>(
        &'a self,
        entity_name: &'a str,
        existing: &'a str,
        incoming: &'a str,
    ) -> BoxFuture<'a, Result<String, Error>> {
        Box::pin(self.do_consolidate_summary(entity_name, existing, incoming))
    }

    fn judge_duplicates<'a>(
        &'a self,
        pairs: &'a [DuplicatePair],
    ) -> BoxFuture<'a, Result<Vec<DedupVerdict>, Error>> {
        Box::pin(self.do_judge_duplicates(pairs))
    }
}

// ── OaiChatOutcome / response parsing ─────────────────────────────────────────

enum OaiChatOutcome<T> {
    /// `defensive_parse` is `true` when `extract_json_block`'s fence/prefix stripping was
    /// needed to isolate the JSON payload (i.e. the raw content wasn't already valid JSON
    /// on its own), `false` when the raw content parsed as-is. `dropped` is the count of
    /// per-item elements salvaged (dropped) during deserialization (#342 FR-001).
    ///
    /// `decoded_string_array` is `true` when the `entities`/`edges` array arrived as a
    /// JSON-encoded string and was decoded by [`decode_string_array`] (#1056).
    Success {
        value: T,
        defensive_parse: bool,
        dropped: usize,
        decoded_string_array: bool,
    },
    BudgetExhausted,
    ParseError(Error),
}

/// Next `max_tokens` for a truncated classification call (issue #936): one doubling retry, clamped
/// to `ceiling`. `None` when the retry was already spent, or `current` is already at the ceiling
/// (a larger request is impossible) — the caller then reports `Error::ClassifyTruncated`.
fn classify_retry_limit(current: u32, ceiling: u32, already_retried: bool) -> Option<u32> {
    if already_retried {
        return None;
    }
    next_retry_max_tokens(current, ceiling)
}

/// Why an Anthropic Messages reply held no `text` block (issue #975). Carries only the
/// `stop_reason` and the ordered block `type` names — never block contents, which may hold user
/// content or model reasoning.
#[derive(Debug, Clone, PartialEq, Eq)]
struct NoTextBlock {
    stop_reason: String,
    block_types: Vec<String>,
}

impl NoTextBlock {
    fn is_max_tokens(&self) -> bool {
        self.stop_reason == "max_tokens"
    }

    /// The `Error::Ipc` for this miss. Keeps the historical "response missing content text"
    /// wording and appends `stop_reason=… blocks=[…]`.
    fn to_error(&self, call: &str) -> Error {
        Error::Ipc(format!("{call} response missing content text ({self})"))
    }
}

impl std::fmt::Display for NoTextBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "stop_reason={} blocks=[{}]",
            self.stop_reason,
            self.block_types.join(",")
        )
    }
}

/// Renders a provider-supplied identifier for diagnostics only when it is short and made of
/// `[A-Za-z0-9_]`; anything else (missing, odd, or long) becomes `?` so arbitrary text can never
/// leak through a `type` or `stop_reason` field.
fn diagnostic_token(raw: Option<&str>, absent: &str) -> String {
    match raw {
        None => absent.to_string(),
        Some(s)
            if !s.is_empty()
                && s.len() <= 32
                && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') =>
        {
            s.to_string()
        }
        Some(_) => "?".to_string(),
    }
}

/// The answer text of an Anthropic Messages reply: the first block with `type == "text"` and a
/// string `text`, regardless of position. `thinking`, `redacted_thinking` and `tool_use` blocks
/// are skipped (issue #975: Haiku 5.5 runs adaptive thinking when `thinking` is unset, so a reply
/// can start with thinking blocks).
fn anthropic_answer_text(resp: &Value) -> Result<&str, NoTextBlock> {
    if let Some(text) = resp["content"].as_array().and_then(|blocks| {
        blocks
            .iter()
            .filter(|b| b["type"].as_str() == Some("text"))
            .find_map(|b| b["text"].as_str())
    }) {
        return Ok(text);
    }
    Err(NoTextBlock {
        stop_reason: diagnostic_token(resp["stop_reason"].as_str(), "none"),
        block_types: resp["content"]
            .as_array()
            .map(|blocks| {
                blocks
                    .iter()
                    .map(|b| diagnostic_token(b["type"].as_str(), "?"))
                    .collect()
            })
            .unwrap_or_default(),
    })
}

/// One-shot cap retry for a non-tool call whose reply had no text block because thinking spent the
/// `max_tokens` budget (issue #975). When `miss` is a `max_tokens` stop, the retry is unspent and a
/// larger cap fits under `ceiling`, rewrites `body["max_tokens"]` (the only change to the request)
/// and returns `true`; the caller then re-sends. Otherwise returns `false` and the caller reports
/// the miss.
fn bump_max_tokens_after_thinking(
    body: &mut Value,
    miss: &NoTextBlock,
    retried: &mut bool,
    ceiling: u32,
) -> bool {
    if *retried || !miss.is_max_tokens() {
        return false;
    }
    let Some(current) = body["max_tokens"]
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
    else {
        return false;
    };
    let Some(next) = thinking_retry_max_tokens(current, ceiling) else {
        return false;
    };
    *retried = true;
    body["max_tokens"] = json!(next);
    true
}

fn oai_finish_reason(resp: &Value) -> Option<&str> {
    resp["choices"].as_array()?.first()?["finish_reason"].as_str()
}

fn oai_message_content(resp: &Value) -> Option<&str> {
    resp["choices"].as_array()?.first()?["message"]["content"].as_str()
}

fn parse_oai_entity_response(resp: &Value) -> OaiChatOutcome<Vec<ExtractedEntity>> {
    if oai_finish_reason(resp) == Some("length") {
        return OaiChatOutcome::BudgetExhausted;
    }
    let Some(content) = oai_message_content(resp) else {
        return OaiChatOutcome::ParseError(Error::Ipc(
            "entity extraction response missing message content".to_string(),
        ));
    };

    let json_str = extract_json_block(content);
    let defensive_parse = json_str != content.trim();
    #[derive(serde::Deserialize)]
    struct EntityPayload {
        entities: Vec<Value>,
    }
    // Parse to a `Value` first so the shared string-array repair can run (#1056). A syntax error
    // here is still `Category::Syntax` (`malformed`); a shape error from `from_value` below is
    // still `Category::Data` (`schema_invalid`).
    let mut raw: Value = match serde_json::from_str(json_str) {
        Ok(v) => v,
        Err(e) => return OaiChatOutcome::ParseError(Error::Json(e)),
    };
    let decoded_string_array = decode_string_array(&mut raw, "entities");
    match serde_json::from_value::<EntityPayload>(raw) {
        Ok(payload) => {
            let (entities, dropped) = salvage_items(payload.entities);
            OaiChatOutcome::Success {
                value: entities,
                defensive_parse,
                dropped,
                decoded_string_array,
            }
        }
        Err(e) => OaiChatOutcome::ParseError(Error::Json(e)),
    }
}

fn parse_oai_edge_response(resp: &Value) -> OaiChatOutcome<Vec<ExtractedEdge>> {
    if oai_finish_reason(resp) == Some("length") {
        return OaiChatOutcome::BudgetExhausted;
    }
    let Some(content) = oai_message_content(resp) else {
        return OaiChatOutcome::ParseError(Error::Ipc(
            "edge extraction response missing message content".to_string(),
        ));
    };

    let json_str = extract_json_block(content);
    let defensive_parse = json_str != content.trim();
    #[derive(serde::Deserialize)]
    struct EdgePayload {
        edges: Vec<Value>,
    }
    // Parse to a `Value` first so the shared string-array repair can run (#1056). A syntax error
    // here is still `Category::Syntax` (`malformed`); a shape error from `from_value` below is
    // still `Category::Data` (`schema_invalid`).
    let mut raw: Value = match serde_json::from_str(json_str) {
        Ok(v) => v,
        Err(e) => return OaiChatOutcome::ParseError(Error::Json(e)),
    };
    let decoded_string_array = decode_string_array(&mut raw, "edges");
    match serde_json::from_value::<EdgePayload>(raw) {
        Ok(payload) => {
            let (edges, dropped) = salvage_items(payload.edges);
            OaiChatOutcome::Success {
                value: edges,
                defensive_parse,
                dropped,
                decoded_string_array,
            }
        }
        Err(e) => OaiChatOutcome::ParseError(Error::Json(e)),
    }
}

// ── MockExtractor ─────────────────────────────────────────────────────────────

/// Zero-latency extractor for tests and benches. Returns a fixed 2-entity, 1-edge result.
pub struct MockExtractor;

impl Extractor for MockExtractor {
    fn extract<'a>(
        &'a self,
        _opts: ExtractOptions<'a>,
    ) -> BoxFuture<'a, Result<ExtractionOutcome, Error>> {
        use crate::types::{ExtractedEdge, ExtractedEntity};
        Box::pin(async {
            Ok(ExtractionResult {
                entities: vec![
                    ExtractedEntity {
                        name: "Alice".to_string(),
                        entity_type: "Person".to_string(),
                        summary: "A person named Alice".to_string(),
                        original_entity_type: None,
                    },
                    ExtractedEntity {
                        name: "Acme Corp".to_string(),
                        entity_type: "Organization".to_string(),
                        summary: "A company called Acme Corp".to_string(),
                        original_entity_type: None,
                    },
                ],
                edges: vec![ExtractedEdge {
                    source_name: "Alice".to_string(),
                    target_name: "Acme Corp".to_string(),
                    fact: "Alice works at Acme Corp".to_string(),
                    relation_type: Some("WORKS_AT".to_string()),
                    valid_at: None,
                    invalid_at: None,
                    original_relation_type: None,
                }],
            }
            .into())
        })
    }

    fn classify_entities<'a>(
        &'a self,
        entities: &'a [(&'a str, &'a str)],
        _allowed_types: Option<&'a [String]>,
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        // MockExtractor returns empty string for each entity — no reclassification.
        let count = entities.len();
        Box::pin(async move { Ok(vec![String::new(); count]) })
    }

    fn classify_relations<'a>(
        &'a self,
        edges: &'a [(&'a str, &'a str)],
        _allowed_types: &'a [(String, Option<String>)],
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        // MockExtractor abstains for every edge — no reclassification.
        let count = edges.len();
        Box::pin(async move { Ok(vec![String::new(); count]) })
    }
}

// ── ConfigurableExtractor ─────────────────────────────────────────────────────

/// Test extractor that returns caller-specified extraction results in FIFO order.
/// Each call to `extract` pops the front of the queue. When the queue is empty,
/// returns an empty ExtractionResult (no entities, no edges).
pub struct ConfigurableExtractor {
    queue: Arc<std::sync::Mutex<std::collections::VecDeque<ExtractionResult>>>,
}

impl ConfigurableExtractor {
    pub fn new(results: Vec<ExtractionResult>) -> Self {
        Self {
            queue: Arc::new(std::sync::Mutex::new(results.into_iter().collect())),
        }
    }
}

impl Extractor for ConfigurableExtractor {
    fn extract<'a>(
        &'a self,
        _opts: ExtractOptions<'a>,
    ) -> BoxFuture<'a, Result<ExtractionOutcome, Error>> {
        let result = self.queue.lock().unwrap().pop_front().unwrap_or_default();
        Box::pin(async move { Ok(result.into()) })
    }

    fn classify_entities<'a>(
        &'a self,
        entities: &'a [(&'a str, &'a str)],
        _allowed_types: Option<&'a [String]>,
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        let count = entities.len();
        Box::pin(async move { Ok(vec![String::new(); count]) })
    }

    fn classify_relations<'a>(
        &'a self,
        edges: &'a [(&'a str, &'a str)],
        _allowed_types: &'a [(String, Option<String>)],
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        let count = edges.len();
        Box::pin(async move { Ok(vec![String::new(); count]) })
    }
}

// ── UnconfiguredExtractor ─────────────────────────────────────────────────────

/// Message shown when no extraction provider was configured. Moved verbatim (#331 FR-002) from
/// what used to be a startup-fatal error in `main.rs` — only the timing changed, not the content.
pub const NO_EXTRACTION_PROVIDER_MSG: &str =
    "No extraction provider configured: neither ANTHROPIC_API_KEY nor \
     ANTHROPIC_AUTH_TOKEN is set, and LCG_EXTRACTION_URL is not set. Set ANTHROPIC_API_KEY \
     (or ANTHROPIC_AUTH_TOKEN for a Bearer-authenticated gateway), or explicitly opt into \
     local extraction with --extractor-uds <path>, --extractor-http <url>, or \
     LCG_EXTRACTION_URL (e.g. --extractor-uds /tmp/liminis-inference.sock to use the \
     bundled macOS sidecar — note its Foundation Models backend is not recommended \
     for extraction quality; \
     see docs/adr/0041-local-openai-compatible-extraction-adapter.md).";

/// Stands in for "no extraction provider configured" (#331). Every method fails immediately with
/// `Error::Config(NO_EXTRACTION_PROVIDER_MSG)` rather than the process refusing to start — a
/// read-only deployment that never calls an extraction-dependent method never observes this at
/// all (ADR-0331).
pub struct UnconfiguredExtractor;

impl Extractor for UnconfiguredExtractor {
    fn extract<'a>(
        &'a self,
        _opts: ExtractOptions<'a>,
    ) -> BoxFuture<'a, Result<ExtractionOutcome, Error>> {
        Box::pin(async { Err(Error::Config(NO_EXTRACTION_PROVIDER_MSG.to_string())) })
    }

    fn classify_entities<'a>(
        &'a self,
        _entities: &'a [(&'a str, &'a str)],
        _allowed_types: Option<&'a [String]>,
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        Box::pin(async { Err(Error::Config(NO_EXTRACTION_PROVIDER_MSG.to_string())) })
    }

    fn classify_relations<'a>(
        &'a self,
        _edges: &'a [(&'a str, &'a str)],
        _allowed_types: &'a [(String, Option<String>)],
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        Box::pin(async { Err(Error::Config(NO_EXTRACTION_PROVIDER_MSG.to_string())) })
    }

    fn is_configured(&self) -> bool {
        false
    }
}

/// Parses a consolidation reply — `{"summary": "..."}` per the prompt, tolerating code fences
/// and, when the model ignored the JSON instruction entirely, bare prose — into bounded summary
/// text. An empty result is an `Err` so the caller takes the deterministic fallback.
fn parse_consolidation_reply(content: &str) -> Result<String, Error> {
    let json_str = extract_json_block(content);
    let text = match serde_json::from_str::<Value>(json_str) {
        Ok(v) => v["summary"].as_str().map(str::to_string),
        Err(_) if !content.contains('{') => Some(content.to_string()),
        Err(_) => None,
    };
    text.and_then(|t| crate::summary_merge::finalize_consolidation(&t))
        .ok_or_else(|| Error::Ipc("consolidate_summary reply held no summary text".to_string()))
}

// ── helpers ───────────────────────────────────────────────────────────────────

pub(crate) fn extract_json_block(s: &str) -> &str {
    if let Some(start) = s.find("```json") {
        let after = &s[start + 7..];
        if let Some(end) = after.find("```") {
            return after[..end].trim();
        }
    }
    if let Some(start) = s.find("```") {
        let after = &s[start + 3..];
        if let Some(end) = after.find("```") {
            return after[..end].trim();
        }
    }
    if let (Some(start), Some(end)) = (s.find('{'), s.rfind('}')) {
        return &s[start..=end];
    }
    s.trim()
}

// ── unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::{CaptureSink, NoopSink};

    // #961: caching is model-independent and controlled only by the endpoint flag.
    #[test]
    fn system_block_cache_control_follows_flag_for_every_model() {
        let sink: Arc<dyn TelemetrySink> = Arc::new(NoopSink);
        for model in ["claude-haiku-5-5", "claude-sonnet-4-6", "some-other-model"] {
            let on =
                AnthropicExtractor::with_model(model.to_string(), "k".to_string(), sink.clone());
            let v = on.system_block("sys");
            assert_eq!(v[0]["text"], "sys");
            assert_eq!(v[0]["cache_control"]["type"], "ephemeral");

            let mut cfg = AnthropicEndpointConfig::default_with_key("k".to_string());
            cfg.prompt_caching = false;
            let off =
                AnthropicExtractor::with_model(model.to_string(), "k".to_string(), sink.clone())
                    .with_endpoint_config(cfg);
            assert_eq!(off.system_block("sys"), json!("sys"));
        }
    }

    #[test]
    fn parse_entity_response_budget_exhausted() {
        let resp = json!({
            "stop_reason": "max_tokens",
            "content": []
        });
        assert!(matches!(
            parse_entity_response(resp),
            EntityOutcome::BudgetExhausted
        ));
    }

    #[test]
    fn parse_entity_response_budget_exhausted_with_partial_block() {
        let resp = json!({
            "stop_reason": "max_tokens",
            "content": [{"type": "tool_use", "id": "x", "name": "extract_entities", "input": null}]
        });
        assert!(matches!(
            parse_entity_response(resp),
            EntityOutcome::BudgetExhausted
        ));
    }

    #[test]
    fn extraction_truncated_emitted_on_budget_exhaustion() {
        // Verify the state machine logic: first overflow doubles budget, second emits telemetry.
        let sink = Arc::new(CaptureSink::new());
        let model = "claude-haiku-4-5-20251001".to_string();
        let chunk_len_bytes = 42usize;
        let initial_max_tokens: u32 = 8192;
        let mut max_tokens: u64 = initial_max_tokens as u64;
        let mut max_tokens_retried = false;

        assert!(!max_tokens_retried);
        max_tokens *= 2;
        max_tokens_retried = true;
        assert_eq!(max_tokens, 16384);
        assert_eq!(sink.events().len(), 0);

        assert!(max_tokens_retried);
        sink.emit(TelemetryEvent::ExtractionTruncated {
            ts_ms: crate::telemetry::now_ms(),
            model: model.clone(),
            chunk_len_bytes,
            initial_max_tokens,
            retry_succeeded: false,
            chunk_key: None,
        });

        let events = sink.events();
        assert_eq!(events.len(), 1);
        assert!(matches!(
            events[0],
            TelemetryEvent::ExtractionTruncated {
                retry_succeeded: false,
                initial_max_tokens: 8192,
                chunk_len_bytes: 42,
                ..
            }
        ));
    }

    #[test]
    fn parse_entity_response_large_result() {
        let entities: Vec<Value> = (0..101)
            .map(|i| {
                json!({
                    "name": format!("Entity{i}"),
                    "entity_type": "Person",
                    "summary": format!("Summary for entity {i}")
                })
            })
            .collect();

        let resp = json!({
            "stop_reason": "tool_use",
            "content": [
                {
                    "type": "tool_use",
                    "id": "toolu_01",
                    "name": "extract_entities",
                    "input": {"entities": entities}
                }
            ]
        });

        match parse_entity_response(resp) {
            EntityOutcome::Success {
                entities, dropped, ..
            } => {
                assert_eq!(entities.len(), 101);
                assert_eq!(dropped, 0);
            }
            EntityOutcome::BudgetExhausted => panic!("unexpected BudgetExhausted"),
            EntityOutcome::ParseError(e) => panic!("unexpected ParseError: {e}"),
        }
    }

    // #342 US1 AS1 / SC-001: N well-formed entities plus 1 missing `name` in the same batch
    // must salvage — the N valid entities are kept and the one bad item is dropped and counted,
    // rather than failing the whole batch.
    #[test]
    fn parse_entity_response_partial_salvage_drops_one_malformed_keeps_the_rest() {
        let resp = json!({
            "stop_reason": "tool_use",
            "content": [
                {
                    "type": "tool_use",
                    "id": "toolu_04",
                    "name": "extract_entities",
                    "input": {
                        "entities": [
                            {"name": "Alice", "entity_type": "Person", "summary": "A person"},
                            {"name": "Acme Corp", "entity_type": "Organization", "summary": "A company"},
                            {"entity_type": "Mission", "summary": "no name here"}
                        ]
                    }
                }
            ]
        });

        match parse_entity_response(resp) {
            EntityOutcome::Success {
                entities, dropped, ..
            } => {
                assert_eq!(entities.len(), 2, "the 2 well-formed entities must be kept");
                assert_eq!(
                    dropped, 1,
                    "the 1 name-less entity must be dropped and counted"
                );
                assert_eq!(entities[0].name, "Alice");
                assert_eq!(entities[1].name, "Acme Corp");
            }
            EntityOutcome::BudgetExhausted => panic!("unexpected BudgetExhausted"),
            EntityOutcome::ParseError(e) => panic!("unexpected ParseError: {e}"),
        }
    }

    // #347 FR-001/FR-003: an entity whose `name` deserializes fine but is blank or
    // whitespace-only must be dropped and counted, same as a missing `name`.
    #[test]
    fn parse_entity_response_blank_name_dropped_and_counted() {
        let resp = json!({
            "stop_reason": "tool_use",
            "content": [
                {
                    "type": "tool_use",
                    "id": "toolu_06",
                    "name": "extract_entities",
                    "input": {
                        "entities": [
                            {"name": "Alice", "entity_type": "Person", "summary": "A person"},
                            {"name": "", "entity_type": "Mission", "summary": "blank name"},
                            {"name": "   \t", "entity_type": "Mission", "summary": "whitespace-only name"}
                        ]
                    }
                }
            ]
        });

        match parse_entity_response(resp) {
            EntityOutcome::Success {
                entities, dropped, ..
            } => {
                assert_eq!(entities.len(), 1, "only the well-formed entity is kept");
                assert_eq!(
                    dropped, 2,
                    "both the blank-name and whitespace-only-name entities must be dropped and counted"
                );
                assert_eq!(entities[0].name, "Alice");
            }
            EntityOutcome::BudgetExhausted => panic!("unexpected BudgetExhausted"),
            EntityOutcome::ParseError(e) => panic!("unexpected ParseError: {e}"),
        }
    }

    #[test]
    fn parse_entity_response_missing_tool_block() {
        let resp = json!({
            "stop_reason": "end_turn",
            "content": [{"type": "text", "text": "some text"}]
        });
        assert!(matches!(
            parse_entity_response(resp),
            EntityOutcome::ParseError(_)
        ));
    }

    #[test]
    fn parse_entity_response_null_input() {
        let resp = json!({
            "stop_reason": "end_turn",
            "content": [{"type": "tool_use", "id": "x", "name": "extract_entities", "input": null}]
        });
        assert!(matches!(
            parse_entity_response(resp),
            EntityOutcome::ParseError(_)
        ));
    }

    #[test]
    fn parse_edge_response_budget_exhausted() {
        let resp = json!({
            "stop_reason": "max_tokens",
            "content": []
        });
        assert!(matches!(
            parse_edge_response(resp),
            EdgeOutcome::BudgetExhausted
        ));
    }

    #[test]
    fn parse_edge_response_success_with_optional_fields() {
        let resp = json!({
            "stop_reason": "tool_use",
            "content": [
                {
                    "type": "tool_use",
                    "id": "toolu_02",
                    "name": "extract_edges",
                    "input": {
                        "edges": [
                            {
                                "source_name": "Alice",
                                "target_name": "Acme Corp",
                                "fact": "Alice works at Acme Corp",
                                "relation_type": "works_at",
                                "valid_at": "2026-01-01T00:00:00Z",
                                "invalid_at": null
                            }
                        ]
                    }
                }
            ]
        });

        match parse_edge_response(resp) {
            EdgeOutcome::Success { edges, dropped, .. } => {
                assert_eq!(edges.len(), 1);
                assert_eq!(dropped, 0);
                assert_eq!(edges[0].source_name, "Alice");
                assert_eq!(edges[0].relation_type.as_deref(), Some("works_at"));
                assert_eq!(edges[0].valid_at.as_deref(), Some("2026-01-01T00:00:00Z"));
                assert!(edges[0].invalid_at.is_none());
            }
            EdgeOutcome::BudgetExhausted => panic!("unexpected BudgetExhausted"),
            EdgeOutcome::ParseError(e) => panic!("unexpected ParseError: {e}"),
        }
    }

    #[test]
    fn parse_edge_response_missing_optional_fields() {
        // Verifies that edges without optional fields deserialize successfully.
        let resp = json!({
            "stop_reason": "tool_use",
            "content": [
                {
                    "type": "tool_use",
                    "id": "toolu_03",
                    "name": "extract_edges",
                    "input": {
                        "edges": [
                            {
                                "source_name": "Bob",
                                "target_name": "Org",
                                "fact": "Bob is part of Org"
                            }
                        ]
                    }
                }
            ]
        });

        match parse_edge_response(resp) {
            EdgeOutcome::Success { edges, .. } => {
                assert_eq!(edges.len(), 1);
                assert!(edges[0].relation_type.is_none());
                assert!(edges[0].valid_at.is_none());
                assert!(edges[0].invalid_at.is_none());
            }
            _ => panic!("expected success"),
        }
    }

    // #342 US1 AS2 / SC-002: N well-formed edges plus 1 missing `source_name` in the same batch
    // must salvage — same shape as the entity case, applied to edges.
    #[test]
    fn parse_edge_response_partial_salvage_drops_one_malformed_keeps_the_rest() {
        let resp = json!({
            "stop_reason": "tool_use",
            "content": [
                {
                    "type": "tool_use",
                    "id": "toolu_05",
                    "name": "extract_edges",
                    "input": {
                        "edges": [
                            {"source_name": "Alice", "target_name": "Acme", "fact": "Alice works at Acme", "relation_type": "works_at"},
                            {"target_name": "Acme", "fact": "missing source_name", "relation_type": "works_at"}
                        ]
                    }
                }
            ]
        });

        match parse_edge_response(resp) {
            EdgeOutcome::Success { edges, dropped, .. } => {
                assert_eq!(edges.len(), 1, "the 1 well-formed edge must be kept");
                assert_eq!(
                    dropped, 1,
                    "the edge missing source_name must be dropped and counted"
                );
                assert_eq!(edges[0].source_name, "Alice");
            }
            EdgeOutcome::BudgetExhausted => panic!("unexpected BudgetExhausted"),
            EdgeOutcome::ParseError(e) => panic!("unexpected ParseError: {e}"),
        }
    }

    // #347 FR-001/FR-003 (SC-001): an edge whose `fact` deserializes fine but is blank or
    // whitespace-only must be dropped and counted in `edges_dropped_malformed`.
    #[test]
    fn parse_edge_response_blank_fact_dropped_and_counted() {
        let resp = json!({
            "stop_reason": "tool_use",
            "content": [
                {
                    "type": "tool_use",
                    "id": "toolu_07",
                    "name": "extract_edges",
                    "input": {
                        "edges": [
                            {"source_name": "Alice", "target_name": "Acme", "fact": "Alice works at Acme"},
                            {"source_name": "Bob", "target_name": "Acme", "fact": ""},
                            {"source_name": "Carol", "target_name": "Acme", "fact": "   "}
                        ]
                    }
                }
            ]
        });

        match parse_edge_response(resp) {
            EdgeOutcome::Success { edges, dropped, .. } => {
                assert_eq!(edges.len(), 1, "only the well-formed edge is kept");
                assert_eq!(
                    dropped, 2,
                    "both the blank-fact and whitespace-only-fact edges must be dropped"
                );
                assert_eq!(edges[0].source_name, "Alice");
            }
            EdgeOutcome::BudgetExhausted => panic!("unexpected BudgetExhausted"),
            EdgeOutcome::ParseError(e) => panic!("unexpected ParseError: {e}"),
        }
    }

    // #347 FR-002/FR-003 (SC-002): a blank `source_name` or `target_name` must be dropped and
    // counted in `edges_dropped_malformed`, not `edges_dropped_unresolvable` (that counter is
    // populated only in episode.rs's Phase C, which a parse-time-rejected edge never reaches).
    #[test]
    fn parse_edge_response_blank_endpoint_names_dropped_and_counted() {
        let resp = json!({
            "stop_reason": "tool_use",
            "content": [
                {
                    "type": "tool_use",
                    "id": "toolu_08",
                    "name": "extract_edges",
                    "input": {
                        "edges": [
                            {"source_name": "Alice", "target_name": "Acme", "fact": "Alice works at Acme"},
                            {"source_name": "", "target_name": "Acme", "fact": "blank source_name"},
                            {"source_name": "Dave", "target_name": "  ", "fact": "whitespace-only target_name"}
                        ]
                    }
                }
            ]
        });

        match parse_edge_response(resp) {
            EdgeOutcome::Success { edges, dropped, .. } => {
                assert_eq!(edges.len(), 1, "only the well-formed edge is kept");
                assert_eq!(
                    dropped, 2,
                    "both the blank-source_name and whitespace-only-target_name edges must be dropped"
                );
                assert_eq!(edges[0].source_name, "Alice");
            }
            EdgeOutcome::BudgetExhausted => panic!("unexpected BudgetExhausted"),
            EdgeOutcome::ParseError(e) => panic!("unexpected ParseError: {e}"),
        }
    }

    // Edge Cases: an edge with both a blank `fact` *and* a blank `source_name` simultaneously
    // must be dropped and counted exactly once, not once per violated field.
    #[test]
    fn parse_edge_response_edge_with_two_blank_fields_counted_once() {
        let resp = json!({
            "stop_reason": "tool_use",
            "content": [
                {
                    "type": "tool_use",
                    "id": "toolu_09",
                    "name": "extract_edges",
                    "input": {
                        "edges": [
                            {"source_name": "", "target_name": "Acme", "fact": ""}
                        ]
                    }
                }
            ]
        });

        match parse_edge_response(resp) {
            EdgeOutcome::Success { edges, dropped, .. } => {
                assert_eq!(edges.len(), 0);
                assert_eq!(
                    dropped, 1,
                    "an edge with two blank fields must count as a single drop"
                );
            }
            EdgeOutcome::BudgetExhausted => panic!("unexpected BudgetExhausted"),
            EdgeOutcome::ParseError(e) => panic!("unexpected ParseError: {e}"),
        }
    }

    #[test]
    fn normalize_relation_type_applied_during_edge_parse() {
        // Verify that normalize_relation_type converts mixed-case to SCREAMING_SNAKE_CASE.
        use crate::ontology::normalize_relation_type;
        let raw = "worksAt";
        let normalized = normalize_relation_type(raw);
        assert_eq!(normalized, "WORKS_AT");

        let already_normalized = "WORKS_AT";
        assert_eq!(normalize_relation_type(already_normalized), "WORKS_AT");
    }

    // FR-001 / FR-004: derive_relation_type_from_fact (used in the extractor fallback)
    // must produce non-empty SCREAMING_SNAKE_CASE and never arrow-pattern strings.

    #[test]
    fn extractor_fallback_derives_non_empty_relation_type() {
        let rt = derive_relation_type_from_fact("Brett Adam lives in Seattle");
        assert!(
            !rt.is_empty(),
            "fallback must produce non-empty relation_type"
        );
        assert!(
            !rt.contains('→') && !rt.contains("->"),
            "fallback must not produce an arrow-pattern: {rt}"
        );
        assert!(
            rt.chars().all(|c| c.is_uppercase() || c == '_'),
            "fallback must be SCREAMING_SNAKE_CASE: {rt}"
        );
    }

    #[test]
    fn extractor_fallback_empty_fact_yields_unclassified() {
        assert_eq!(
            derive_relation_type_from_fact(""),
            "UNCLASSIFIED",
            "empty fact must yield UNCLASSIFIED sentinel"
        );
    }

    // ── OaiExtractor: SC-005 response-parsing coverage ────────────────────────

    #[test]
    fn oai_extractor_transport_info_reports_http() {
        let sink: Arc<dyn TelemetrySink> = Arc::new(NoopSink);
        let extractor =
            OaiExtractor::new_http("http://127.0.0.1:8765/v1/chat/completions", "local", sink);
        let (label, endpoint) = extractor.transport_info();
        assert_eq!(label, "http");
        assert_eq!(endpoint, "http://127.0.0.1:8765/v1/chat/completions");
        assert_eq!(extractor.model_name(), "local");
    }

    #[test]
    fn parse_oai_entity_response_success() {
        let resp = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "content": "{\"entities\": [{\"name\": \"Alice\", \"entity_type\": \"Person\", \"summary\": \"A person\"}]}"
                }
            }]
        });
        match parse_oai_entity_response(&resp) {
            OaiChatOutcome::Success {
                value: entities,
                defensive_parse,
                dropped,
                ..
            } => {
                assert_eq!(entities.len(), 1);
                assert_eq!(dropped, 0);
                assert_eq!(entities[0].name, "Alice");
                assert!(!defensive_parse, "raw content was already valid JSON");
            }
            OaiChatOutcome::BudgetExhausted => panic!("unexpected BudgetExhausted"),
            OaiChatOutcome::ParseError(e) => panic!("unexpected ParseError: {e}"),
        }
    }

    #[test]
    fn parse_oai_entity_response_fenced_json_is_recovered() {
        let resp = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "content": "```json\n{\"entities\": [{\"name\": \"Alice\", \"entity_type\": \"Person\", \"summary\": \"A person\"}]}\n```"
                }
            }]
        });
        match parse_oai_entity_response(&resp) {
            OaiChatOutcome::Success {
                value: entities,
                defensive_parse,
                dropped,
                ..
            } => {
                assert_eq!(entities.len(), 1);
                assert_eq!(dropped, 0);
                assert!(
                    defensive_parse,
                    "fenced content required extract_json_block stripping"
                );
            }
            OaiChatOutcome::BudgetExhausted => panic!("unexpected BudgetExhausted"),
            OaiChatOutcome::ParseError(e) => panic!("unexpected ParseError: {e}"),
        }
    }

    // #342 US1 AS3 / SC-003: same N-valid-plus-1-malformed shape as the Anthropic path, on the
    // OAI-compatible parse site.
    #[test]
    fn parse_oai_entity_response_partial_salvage_drops_one_malformed_keeps_the_rest() {
        let resp = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "content": "{\"entities\": [{\"name\": \"Alice\", \"entity_type\": \"Person\", \"summary\": \"A person\"}, {\"name\": \"Acme Corp\", \"entity_type\": \"Organization\", \"summary\": \"A company\"}, {\"entity_type\": \"Mission\", \"summary\": \"no name here\"}]}"
                }
            }]
        });
        match parse_oai_entity_response(&resp) {
            OaiChatOutcome::Success {
                value: entities,
                dropped,
                ..
            } => {
                assert_eq!(entities.len(), 2, "the 2 well-formed entities must be kept");
                assert_eq!(
                    dropped, 1,
                    "the 1 name-less entity must be dropped and counted"
                );
                assert_eq!(entities[0].name, "Alice");
                assert_eq!(entities[1].name, "Acme Corp");
            }
            OaiChatOutcome::BudgetExhausted => panic!("unexpected BudgetExhausted"),
            OaiChatOutcome::ParseError(e) => panic!("unexpected ParseError: {e}"),
        }
    }

    // #347 FR-001/FR-003 (SC-004): same blank-name behavior as the Anthropic entity path, on
    // the OAI-compatible parse site.
    #[test]
    fn parse_oai_entity_response_blank_name_dropped_and_counted() {
        let resp = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "content": "{\"entities\": [{\"name\": \"Alice\", \"entity_type\": \"Person\", \"summary\": \"A person\"}, {\"name\": \"\", \"entity_type\": \"Mission\", \"summary\": \"blank name\"}, {\"name\": \"  \", \"entity_type\": \"Mission\", \"summary\": \"whitespace-only name\"}]}"
                }
            }]
        });
        match parse_oai_entity_response(&resp) {
            OaiChatOutcome::Success {
                value: entities,
                dropped,
                ..
            } => {
                assert_eq!(entities.len(), 1, "only the well-formed entity is kept");
                assert_eq!(
                    dropped, 2,
                    "both the blank-name and whitespace-only-name entities must be dropped"
                );
                assert_eq!(entities[0].name, "Alice");
            }
            OaiChatOutcome::BudgetExhausted => panic!("unexpected BudgetExhausted"),
            OaiChatOutcome::ParseError(e) => panic!("unexpected ParseError: {e}"),
        }
    }

    #[test]
    fn parse_oai_entity_response_malformed_content_is_parse_error() {
        let resp = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {"content": "not json at all"}
            }]
        });
        assert!(matches!(
            parse_oai_entity_response(&resp),
            OaiChatOutcome::ParseError(_)
        ));
    }

    #[test]
    fn parse_oai_entity_response_missing_content_is_parse_error() {
        let resp = json!({
            "choices": [{"finish_reason": "stop", "message": {}}]
        });
        assert!(matches!(
            parse_oai_entity_response(&resp),
            OaiChatOutcome::ParseError(_)
        ));
    }

    #[test]
    fn parse_oai_entity_response_truncated_is_budget_exhausted() {
        let resp = json!({
            "choices": [{"finish_reason": "length", "message": {"content": "{\"entities\": ["}}]
        });
        assert!(matches!(
            parse_oai_entity_response(&resp),
            OaiChatOutcome::BudgetExhausted
        ));
    }

    #[test]
    fn parse_oai_edge_response_success() {
        let resp = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "content": "{\"edges\": [{\"source_name\": \"Alice\", \"target_name\": \"Acme\", \"fact\": \"Alice works at Acme\", \"relation_type\": \"works_at\"}]}"
                }
            }]
        });
        match parse_oai_edge_response(&resp) {
            OaiChatOutcome::Success {
                value: edges,
                defensive_parse,
                dropped,
                ..
            } => {
                assert_eq!(edges.len(), 1);
                assert_eq!(dropped, 0);
                assert_eq!(edges[0].source_name, "Alice");
                assert_eq!(edges[0].relation_type.as_deref(), Some("works_at"));
                assert!(!defensive_parse, "raw content was already valid JSON");
            }
            OaiChatOutcome::BudgetExhausted => panic!("unexpected BudgetExhausted"),
            OaiChatOutcome::ParseError(e) => panic!("unexpected ParseError: {e}"),
        }
    }

    // #342 US1 AS3 / SC-003: same N-valid-plus-1-malformed shape as the Anthropic edge path, on
    // the OAI-compatible parse site.
    #[test]
    fn parse_oai_edge_response_partial_salvage_drops_one_malformed_keeps_the_rest() {
        let resp = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "content": "{\"edges\": [{\"source_name\": \"Alice\", \"target_name\": \"Acme\", \"fact\": \"Alice works at Acme\", \"relation_type\": \"works_at\"}, {\"target_name\": \"Acme\", \"fact\": \"missing source_name\", \"relation_type\": \"works_at\"}]}"
                }
            }]
        });
        match parse_oai_edge_response(&resp) {
            OaiChatOutcome::Success {
                value: edges,
                dropped,
                ..
            } => {
                assert_eq!(edges.len(), 1, "the 1 well-formed edge must be kept");
                assert_eq!(
                    dropped, 1,
                    "the edge missing source_name must be dropped and counted"
                );
                assert_eq!(edges[0].source_name, "Alice");
            }
            OaiChatOutcome::BudgetExhausted => panic!("unexpected BudgetExhausted"),
            OaiChatOutcome::ParseError(e) => panic!("unexpected ParseError: {e}"),
        }
    }

    // #347 FR-001/FR-002/FR-003 (SC-001/SC-002/SC-004): same blank-`fact`/blank-endpoint
    // behavior as the Anthropic edge path, on the OAI-compatible parse site. Also covers the
    // Edge Cases requirement that an edge with two blank fields counts once, not twice.
    #[test]
    fn parse_oai_edge_response_blank_fields_dropped_and_counted() {
        let resp = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "content": "{\"edges\": [{\"source_name\": \"Alice\", \"target_name\": \"Acme\", \"fact\": \"Alice works at Acme\"}, {\"source_name\": \"Bob\", \"target_name\": \"Acme\", \"fact\": \"\"}, {\"source_name\": \"\", \"target_name\": \"Acme\", \"fact\": \"   \"}]}"
                }
            }]
        });
        match parse_oai_edge_response(&resp) {
            OaiChatOutcome::Success {
                value: edges,
                dropped,
                ..
            } => {
                assert_eq!(edges.len(), 1, "only the well-formed edge is kept");
                assert_eq!(
                    dropped, 2,
                    "the blank-fact edge and the edge with two blank fields must each count once"
                );
                assert_eq!(edges[0].source_name, "Alice");
            }
            OaiChatOutcome::BudgetExhausted => panic!("unexpected BudgetExhausted"),
            OaiChatOutcome::ParseError(e) => panic!("unexpected ParseError: {e}"),
        }
    }

    #[test]
    fn parse_oai_edge_response_malformed_content_is_parse_error() {
        let resp = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {"content": "{\"not_edges\": []}"}
            }]
        });
        assert!(matches!(
            parse_oai_edge_response(&resp),
            OaiChatOutcome::ParseError(_)
        ));
    }

    #[test]
    fn parse_oai_edge_response_truncated_is_budget_exhausted() {
        let resp = json!({
            "choices": [{"finish_reason": "length", "message": {"content": "{\"edges\": ["}}]
        });
        assert!(matches!(
            parse_oai_edge_response(&resp),
            OaiChatOutcome::BudgetExhausted
        ));
    }

    // ── StructuredOutputParse telemetry: end-to-end via a stub HTTP server ────

    fn oai_response_body(content: &str) -> String {
        json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {"content": content}
            }]
        })
        .to_string()
    }

    /// Spawns a one-shot stub HTTP server on an ephemeral localhost port that
    /// replies with `body` to a single request, then shuts down. Returns the
    /// `/v1/chat/completions`-style URL to point an `OaiExtractor` at.
    async fn spawn_stub_http_server(body: String) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let mut content_length = 0usize;
                loop {
                    let mut line = String::new();
                    let n = reader.read_line(&mut line).await.unwrap_or(0);
                    if n == 0 || line == "\r\n" || line == "\n" {
                        break;
                    }
                    let lower = line.to_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        content_length = v.trim().parse().unwrap_or(0);
                    }
                }
                if content_length > 0 {
                    let mut buf = vec![0u8; content_length];
                    reader.read_exact(&mut buf).await.ok();
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                write_half.write_all(response.as_bytes()).await.ok();
            }
        });
        (format!("http://{addr}/v1/chat/completions"), handle)
    }

    /// Like `spawn_stub_http_server`, but also captures the request's raw header
    /// lines so a test can assert on what the extractor sent (e.g. `Authorization`).
    async fn spawn_header_capturing_stub_http_server(
        body: String,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured_in = std::sync::Arc::clone(&captured);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let mut content_length = 0usize;
                loop {
                    let mut line = String::new();
                    let n = reader.read_line(&mut line).await.unwrap_or(0);
                    if n == 0 || line == "\r\n" || line == "\n" {
                        break;
                    }
                    let lower = line.to_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        content_length = v.trim().parse().unwrap_or(0);
                    }
                    captured_in
                        .lock()
                        .unwrap()
                        .push(line.trim_end().to_string());
                }
                if content_length > 0 {
                    let mut buf = vec![0u8; content_length];
                    reader.read_exact(&mut buf).await.ok();
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                write_half.write_all(response.as_bytes()).await.ok();
            }
        });
        (
            format!("http://{addr}/v1/chat/completions"),
            captured,
            handle,
        )
    }

    fn captured_authorization(headers: &[String]) -> Option<String> {
        headers
            .iter()
            .find(|h| h.to_lowercase().starts_with("authorization:"))
            .map(|h| h["authorization:".len()..].trim().to_string())
    }

    #[tokio::test]
    async fn http_extractor_sends_bearer_token_when_api_key_set() {
        let content =
            r#"{"entities": [{"name": "Alice", "entity_type": "Person", "summary": "A person"}]}"#;
        let (url, headers, _server) =
            spawn_header_capturing_stub_http_server(oai_response_body(content)).await;
        let sink = Arc::new(CaptureSink::new());
        let extractor = OaiExtractor::new_http(url, "test-model", Arc::clone(&sink) as _)
            .with_api_key(Some("sekrit-token".to_string()));

        extractor
            .do_extract_entities(&test_extract_options())
            .await
            .unwrap();

        let headers = headers.lock().unwrap();
        assert_eq!(
            captured_authorization(&headers).as_deref(),
            Some("Bearer sekrit-token")
        );
    }

    #[tokio::test]
    async fn http_extractor_sends_no_authorization_header_without_api_key() {
        let content =
            r#"{"entities": [{"name": "Alice", "entity_type": "Person", "summary": "A person"}]}"#;
        let (url, headers, _server) =
            spawn_header_capturing_stub_http_server(oai_response_body(content)).await;
        let sink = Arc::new(CaptureSink::new());
        // Explicit `None` so the assertion holds regardless of the ambient environment.
        let extractor =
            OaiExtractor::new_http(url, "test-model", Arc::clone(&sink) as _).with_api_key(None);

        extractor
            .do_extract_entities(&test_extract_options())
            .await
            .unwrap();

        let headers = headers.lock().unwrap();
        assert_eq!(captured_authorization(&headers), None);
    }

    // ── #1056: string-encoded entities/edges array ──────────────────────────────────────────

    fn string_array_entities() -> Value {
        json!([
            {"name": "Alice", "entity_type": "Person", "summary": "A person"},
            {"name": "Acme", "entity_type": "Organization", "summary": "A company"}
        ])
    }

    fn string_array_edges() -> Value {
        json!([
            {"source_name": "Alice", "target_name": "Acme", "fact": "Alice works at Acme", "relation_type": "works_at"}
        ])
    }

    /// Values for `entities`/`edges` that are strings but must NOT be repaired.
    fn non_repairable_strings() -> Vec<(&'static str, String)> {
        vec![
            ("object", r#"{"name": "Alice"}"#.to_string()),
            ("invalid json", "[{not json".to_string()),
            ("number", "42".to_string()),
            ("null", "null".to_string()),
            ("bool", "true".to_string()),
            ("empty string", String::new()),
            ("prose", "here you go: []".to_string()),
            (
                "double encoded",
                serde_json::to_string(&serde_json::to_string(&string_array_entities()).unwrap())
                    .unwrap(),
            ),
        ]
    }

    fn anthropic_resp(tool: &str, key: &str, value: Value) -> Value {
        json!({
            "stop_reason": "tool_use",
            "content": [{"type": "tool_use", "id": "toolu_x", "name": tool, "input": {key: value}}]
        })
    }

    fn oai_resp(key: &str, value: Value) -> Value {
        json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {"content": json!({key: value}).to_string()}
            }]
        })
    }

    #[test]
    fn decode_string_array_decodes_a_string_encoded_array_once() {
        let arr = string_array_entities();
        let mut payload = json!({"entities": arr.to_string()});
        assert!(decode_string_array(&mut payload, "entities"));
        assert_eq!(payload["entities"], arr);

        let mut padded = json!({"entities": format!("  \n{}\t ", arr)});
        assert!(decode_string_array(&mut padded, "entities"));
        assert_eq!(padded["entities"], arr);

        let mut empty = json!({"edges": "[]"});
        assert!(decode_string_array(&mut empty, "edges"));
        assert_eq!(empty["edges"], json!([]));
    }

    #[test]
    fn decode_string_array_leaves_non_repairable_values_untouched() {
        for (label, text) in non_repairable_strings() {
            let mut payload = json!({"entities": text.clone()});
            assert!(!decode_string_array(&mut payload, "entities"), "{label}");
            assert_eq!(payload["entities"], Value::String(text), "{label}");
        }
    }

    #[test]
    fn decode_string_array_is_a_noop_for_arrays_missing_keys_and_non_objects() {
        let mut real = json!({"entities": [1, 2]});
        assert!(!decode_string_array(&mut real, "entities"));
        assert_eq!(real, json!({"entities": [1, 2]}));

        let mut missing = json!({"other": "[]"});
        assert!(!decode_string_array(&mut missing, "entities"));
        assert_eq!(missing, json!({"other": "[]"}));

        let mut null = json!({"entities": null});
        assert!(!decode_string_array(&mut null, "entities"));

        // Must not panic on a non-object payload (indexing would).
        for mut v in [json!("[]"), json!([1]), json!(null), json!(7)] {
            let before = v.clone();
            assert!(!decode_string_array(&mut v, "entities"));
            assert_eq!(v, before);
        }

        // Only the named key is repaired.
        let mut other = json!({"entities": "[]", "edges": "[]"});
        assert!(decode_string_array(&mut other, "edges"));
        assert_eq!(other["entities"], json!("[]"));
    }

    #[test]
    fn parse_entity_response_string_encoded_array_matches_plain_array() {
        let arr = string_array_entities();
        let plain =
            parse_entity_response(anthropic_resp("extract_entities", "entities", arr.clone()));
        let encoded = parse_entity_response(anthropic_resp(
            "extract_entities",
            "entities",
            Value::String(arr.to_string()),
        ));
        match (plain, encoded) {
            (
                EntityOutcome::Success {
                    entities: pe,
                    dropped: pd,
                    decoded_string_array: pf,
                },
                EntityOutcome::Success {
                    entities: ee,
                    dropped: ed,
                    decoded_string_array: ef,
                },
            ) => {
                assert_eq!(format!("{pe:?}"), format!("{ee:?}"));
                assert_eq!(pe.len(), 2);
                assert_eq!((pd, ed), (0, 0));
                assert!(!pf, "plain array must not be flagged");
                assert!(ef, "string-encoded array must be flagged");
            }
            _ => panic!("both forms must succeed"),
        }
    }

    #[test]
    fn parse_edge_response_string_encoded_array_matches_plain_array() {
        let arr = string_array_edges();
        let plain = parse_edge_response(anthropic_resp("extract_edges", "edges", arr.clone()));
        let encoded = parse_edge_response(anthropic_resp(
            "extract_edges",
            "edges",
            Value::String(arr.to_string()),
        ));
        match (plain, encoded) {
            (
                EdgeOutcome::Success {
                    edges: pe,
                    decoded_string_array: pf,
                    ..
                },
                EdgeOutcome::Success {
                    edges: ee,
                    decoded_string_array: ef,
                    ..
                },
            ) => {
                assert_eq!(format!("{pe:?}"), format!("{ee:?}"));
                assert_eq!(pe.len(), 1);
                assert!(!pf);
                assert!(ef);
            }
            _ => panic!("both forms must succeed"),
        }
    }

    #[test]
    fn parse_oai_entity_response_string_encoded_array_matches_plain_array() {
        let arr = string_array_entities();
        let plain = parse_oai_entity_response(&oai_resp("entities", arr.clone()));
        let encoded =
            parse_oai_entity_response(&oai_resp("entities", Value::String(arr.to_string())));
        match (plain, encoded) {
            (
                OaiChatOutcome::Success {
                    value: pe,
                    decoded_string_array: pf,
                    ..
                },
                OaiChatOutcome::Success {
                    value: ee,
                    decoded_string_array: ef,
                    ..
                },
            ) => {
                assert_eq!(format!("{pe:?}"), format!("{ee:?}"));
                assert_eq!(pe.len(), 2);
                assert!(!pf);
                assert!(ef);
            }
            _ => panic!("both forms must succeed"),
        }
    }

    #[test]
    fn parse_oai_edge_response_string_encoded_array_matches_plain_array() {
        let arr = string_array_edges();
        let plain = parse_oai_edge_response(&oai_resp("edges", arr.clone()));
        let encoded = parse_oai_edge_response(&oai_resp("edges", Value::String(arr.to_string())));
        match (plain, encoded) {
            (
                OaiChatOutcome::Success {
                    value: pe,
                    decoded_string_array: pf,
                    ..
                },
                OaiChatOutcome::Success {
                    value: ee,
                    decoded_string_array: ef,
                    ..
                },
            ) => {
                assert_eq!(format!("{pe:?}"), format!("{ee:?}"));
                assert_eq!(pe.len(), 1);
                assert!(!pf);
                assert!(ef);
            }
            _ => panic!("both forms must succeed"),
        }
    }

    #[test]
    fn non_repairable_string_arrays_stay_schema_invalid_at_all_four_sites() {
        for (label, text) in non_repairable_strings() {
            let v = Value::String(text);
            let errs = [
                match parse_entity_response(anthropic_resp(
                    "extract_entities",
                    "entities",
                    v.clone(),
                )) {
                    EntityOutcome::ParseError(e) => e,
                    _ => panic!("{label}: anthropic entities must fail"),
                },
                match parse_edge_response(anthropic_resp("extract_edges", "edges", v.clone())) {
                    EdgeOutcome::ParseError(e) => e,
                    _ => panic!("{label}: anthropic edges must fail"),
                },
                match parse_oai_entity_response(&oai_resp("entities", v.clone())) {
                    OaiChatOutcome::ParseError(e) => e,
                    _ => panic!("{label}: oai entities must fail"),
                },
                match parse_oai_edge_response(&oai_resp("edges", v.clone())) {
                    OaiChatOutcome::ParseError(e) => e,
                    _ => panic!("{label}: oai edges must fail"),
                },
            ];
            for e in errs {
                assert_eq!(classify_parse_failure(&e), "schema_invalid", "{label}");
            }
        }
    }

    #[test]
    fn fenced_array_inside_the_string_is_not_decoded() {
        // Only the Anthropic sites are exercised: at the OAI sites a fence *inside* the payload
        // string confuses the pre-existing outer `extract_json_block` (unchanged by #1056).
        let v = Value::String("```json\n[]\n```".to_string());
        match parse_entity_response(anthropic_resp("extract_entities", "entities", v.clone())) {
            EntityOutcome::ParseError(e) => {
                assert_eq!(classify_parse_failure(&e), "schema_invalid")
            }
            _ => panic!("expected ParseError"),
        }
        match parse_edge_response(anthropic_resp("extract_edges", "edges", v)) {
            EdgeOutcome::ParseError(e) => assert_eq!(classify_parse_failure(&e), "schema_invalid"),
            _ => panic!("expected ParseError"),
        }
    }

    #[test]
    fn oai_non_json_content_is_still_malformed() {
        let resp =
            json!({"choices": [{"finish_reason": "stop", "message": {"content": "not json"}}]});
        match parse_oai_entity_response(&resp) {
            OaiChatOutcome::ParseError(e) => assert_eq!(classify_parse_failure(&e), "malformed"),
            _ => panic!("expected ParseError"),
        }
        match parse_oai_edge_response(&resp) {
            OaiChatOutcome::ParseError(e) => assert_eq!(classify_parse_failure(&e), "malformed"),
            _ => panic!("expected ParseError"),
        }
    }

    #[test]
    fn string_encoded_array_with_one_malformed_item_is_salvaged() {
        let entities = json!([
            {"name": "Alice", "entity_type": "Person", "summary": "A person"},
            {"entity_type": "Mission", "summary": "no name"},
            {"name": "Acme", "entity_type": "Organization", "summary": "A company"}
        ]);
        let edges = json!([
            {"source_name": "Alice", "target_name": "Acme", "fact": "f", "relation_type": "works_at"},
            {"target_name": "Acme", "fact": "no source"}
        ]);
        let enc = |v: &Value| Value::String(v.to_string());

        match parse_entity_response(anthropic_resp(
            "extract_entities",
            "entities",
            enc(&entities),
        )) {
            EntityOutcome::Success {
                entities,
                dropped,
                decoded_string_array,
            } => {
                assert_eq!((entities.len(), dropped), (2, 1));
                assert!(decoded_string_array);
            }
            _ => panic!("expected Success"),
        }
        match parse_edge_response(anthropic_resp("extract_edges", "edges", enc(&edges))) {
            EdgeOutcome::Success {
                edges,
                dropped,
                decoded_string_array,
            } => {
                assert_eq!((edges.len(), dropped), (1, 1));
                assert!(decoded_string_array);
            }
            _ => panic!("expected Success"),
        }
        match parse_oai_entity_response(&oai_resp("entities", enc(&entities))) {
            OaiChatOutcome::Success {
                value,
                dropped,
                decoded_string_array,
                ..
            } => {
                assert_eq!((value.len(), dropped), (2, 1));
                assert!(decoded_string_array);
            }
            _ => panic!("expected Success"),
        }
        match parse_oai_edge_response(&oai_resp("edges", enc(&edges))) {
            OaiChatOutcome::Success {
                value,
                dropped,
                decoded_string_array,
                ..
            } => {
                assert_eq!((value.len(), dropped), (1, 1));
                assert!(decoded_string_array);
            }
            _ => panic!("expected Success"),
        }
    }

    #[test]
    fn parse_oai_fenced_response_with_string_encoded_array_sets_both_flags() {
        let inner = json!({"entities": string_array_entities().to_string()}).to_string();
        let resp = json!({"choices": [{
            "finish_reason": "stop",
            "message": {"content": format!("```json\n{inner}\n```")}
        }]});
        match parse_oai_entity_response(&resp) {
            OaiChatOutcome::Success {
                value,
                defensive_parse,
                decoded_string_array,
                ..
            } => {
                assert_eq!(value.len(), 2);
                assert!(defensive_parse);
                assert!(decoded_string_array);
            }
            _ => panic!("expected Success"),
        }
    }

    fn repair_events(sink: &CaptureSink) -> Vec<(String, String)> {
        sink.events()
            .iter()
            .filter_map(|e| match e {
                TelemetryEvent::StructuredOutputRepair {
                    call_type, repair, ..
                } => Some((call_type.clone(), repair.clone())),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn do_extract_entities_emits_repair_event_for_string_encoded_array() {
        let content = json!({"entities": string_array_entities().to_string()}).to_string();
        let (url, _server) = spawn_stub_http_server(oai_response_body(&content)).await;
        let sink = Arc::new(CaptureSink::new());
        let extractor = OaiExtractor::new_http(url, "test-model", Arc::clone(&sink) as _);

        let (entities, dropped) = extractor
            .do_extract_entities(&test_extract_options())
            .await
            .unwrap();
        assert_eq!((entities.len(), dropped), (2, 0));

        assert_eq!(
            repair_events(&sink),
            vec![("entities".to_string(), "decoded_string_array".to_string())]
        );
        assert!(sink.events().iter().any(|e| matches!(
            e,
            TelemetryEvent::StructuredOutputParse { call_type, outcome, .. }
                if call_type == "entities" && outcome == "clean"
        )));
    }

    #[tokio::test]
    async fn do_extract_entities_repair_and_salvage_are_both_reported() {
        let arr = json!([
            {"name": "Alice", "entity_type": "Person", "summary": "A person"},
            {"entity_type": "Mission", "summary": "no name"}
        ]);
        let content = json!({"entities": arr.to_string()}).to_string();
        let (url, _server) = spawn_stub_http_server(oai_response_body(&content)).await;
        let sink = Arc::new(CaptureSink::new());
        let extractor = OaiExtractor::new_http(url, "test-model", Arc::clone(&sink) as _);

        let (entities, dropped) = extractor
            .do_extract_entities(&test_extract_options())
            .await
            .unwrap();
        assert_eq!((entities.len(), dropped), (1, 1));

        assert_eq!(repair_events(&sink).len(), 1);
        assert!(sink.events().iter().any(|e| matches!(
            e,
            TelemetryEvent::StructuredOutputParse { outcome, .. } if outcome == "salvaged"
        )));
    }

    #[tokio::test]
    async fn do_extract_entities_emits_no_repair_event_for_plain_array() {
        let content = json!({"entities": string_array_entities()}).to_string();
        let (url, _server) = spawn_stub_http_server(oai_response_body(&content)).await;
        let sink = Arc::new(CaptureSink::new());
        let extractor = OaiExtractor::new_http(url, "test-model", Arc::clone(&sink) as _);

        extractor
            .do_extract_entities(&test_extract_options())
            .await
            .unwrap();
        assert!(repair_events(&sink).is_empty());
    }

    #[tokio::test]
    async fn do_extract_edges_emits_repair_event_for_string_encoded_array() {
        let content = json!({"edges": string_array_edges().to_string()}).to_string();
        let (url, _server) = spawn_stub_http_server(oai_response_body(&content)).await;
        let sink = Arc::new(CaptureSink::new());
        let extractor = OaiExtractor::new_http(url, "test-model", Arc::clone(&sink) as _);

        let (edges, dropped) = extractor
            .do_extract_edges(&test_extract_options(), &["Alice".to_string()])
            .await
            .unwrap();
        assert_eq!((edges.len(), dropped), (1, 0));

        assert_eq!(
            repair_events(&sink),
            vec![("edges".to_string(), "decoded_string_array".to_string())]
        );
    }

    #[tokio::test]
    async fn do_extract_edges_emits_no_repair_event_for_plain_array() {
        let content = json!({"edges": string_array_edges()}).to_string();
        let (url, _server) = spawn_stub_http_server(oai_response_body(&content)).await;
        let sink = Arc::new(CaptureSink::new());
        let extractor = OaiExtractor::new_http(url, "test-model", Arc::clone(&sink) as _);

        extractor
            .do_extract_edges(&test_extract_options(), &["Alice".to_string()])
            .await
            .unwrap();
        assert!(repair_events(&sink).is_empty());
    }

    fn test_extract_options() -> ExtractOptions<'static> {
        ExtractOptions {
            episode_body: "Alice works at Acme Corp.",
            group_id: "test-group",
            source_type: SourceType::Text,
            custom_instructions: None,
            reference_time: "2026-01-01T00:00:00Z",
            ontology: None,
            chunk_key: Some("test-chunk"),
            document_context: None,
        }
    }

    #[tokio::test]
    async fn do_extract_entities_emits_clean_structured_output_parse() {
        let content =
            r#"{"entities": [{"name": "Alice", "entity_type": "Person", "summary": "A person"}]}"#;
        let (url, _server) = spawn_stub_http_server(oai_response_body(content)).await;
        let sink = Arc::new(CaptureSink::new());
        let extractor = OaiExtractor::new_http(url, "test-model", Arc::clone(&sink) as _);

        let (entities, dropped) = extractor
            .do_extract_entities(&test_extract_options())
            .await
            .unwrap();
        assert_eq!(entities.len(), 1);
        assert_eq!(dropped, 0);

        let events = sink.events();
        assert!(events.iter().any(|e| matches!(
            e,
            TelemetryEvent::StructuredOutputParse { call_type, outcome, .. }
                if call_type == "entities" && outcome == "clean"
        )));
    }

    #[tokio::test]
    async fn do_extract_entities_emits_recovered_structured_output_parse() {
        let content = "```json\n{\"entities\": [{\"name\": \"Alice\", \"entity_type\": \"Person\", \"summary\": \"A person\"}]}\n```";
        let (url, _server) = spawn_stub_http_server(oai_response_body(content)).await;
        let sink = Arc::new(CaptureSink::new());
        let extractor = OaiExtractor::new_http(url, "test-model", Arc::clone(&sink) as _);

        let (entities, dropped) = extractor
            .do_extract_entities(&test_extract_options())
            .await
            .unwrap();
        assert_eq!(entities.len(), 1);
        assert_eq!(dropped, 0);

        let events = sink.events();
        assert!(events.iter().any(|e| matches!(
            e,
            TelemetryEvent::StructuredOutputParse { call_type, outcome, .. }
                if call_type == "entities" && outcome == "recovered"
        )));
    }

    #[test]
    fn parse_consolidation_reply_accepts_json_fenced_json_and_bare_prose() {
        assert_eq!(
            parse_consolidation_reply(r#"{"summary": "  Merged text.  "}"#).unwrap(),
            "Merged text."
        );
        assert_eq!(
            parse_consolidation_reply("```json\n{\"summary\": \"Fenced.\"}\n```").unwrap(),
            "Fenced."
        );
        assert_eq!(
            parse_consolidation_reply("Just prose.").unwrap(),
            "Just prose."
        );
    }

    #[test]
    fn parse_consolidation_reply_rejects_empty_and_malformed() {
        assert!(parse_consolidation_reply(r#"{"summary": ""}"#).is_err());
        assert!(parse_consolidation_reply(r#"{"other": "x"}"#).is_err());
        assert!(parse_consolidation_reply(r#"{"summary": "unterminated"#).is_err());
        assert!(parse_consolidation_reply("   ").is_err());
    }

    #[test]
    fn parse_consolidation_reply_bounds_output() {
        let long = format!("{{\"summary\": \"{}\"}}", "word ".repeat(400));
        let out = parse_consolidation_reply(&long).unwrap();
        assert!(out.chars().count() <= crate::summary_merge::MERGED_SUMMARY_CAP);
    }

    #[tokio::test]
    async fn oai_consolidate_summary_returns_summary_and_emits_usage() {
        let body = json!({
            "choices": [{"finish_reason": "stop",
                "message": {"content": r#"{"summary": "Acme builds rockets."}"#}}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        })
        .to_string();
        let (url, _server) = spawn_stub_http_server(body).await;
        let sink = Arc::new(CaptureSink::new());
        let extractor = OaiExtractor::new_http(url, "test-model", Arc::clone(&sink) as _);
        let out = extractor
            .consolidate_summary("Acme", "Acme builds things.", "Acme builds rockets.")
            .await
            .unwrap();
        assert_eq!(out, "Acme builds rockets.");
        assert!(sink
            .events()
            .iter()
            .any(|e| matches!(e, TelemetryEvent::TokenUsage { .. })));
    }

    #[tokio::test]
    async fn oai_consolidate_summary_empty_reply_is_err() {
        let (url, _server) =
            spawn_stub_http_server(oai_response_body(r#"{"summary": "   "}"#)).await;
        let sink = Arc::new(CaptureSink::new());
        let extractor = OaiExtractor::new_http(url, "test-model", Arc::clone(&sink) as _);
        assert!(extractor
            .consolidate_summary("A", "x.", "y.")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn default_consolidate_summary_is_config_error() {
        let err = UnconfiguredExtractor
            .consolidate_summary("A", "x.", "y.")
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Config(_)));
    }

    #[tokio::test]
    async fn do_extract_entities_emits_malformed_structured_output_parse() {
        let (url, _server) = spawn_stub_http_server(oai_response_body("not json at all")).await;
        let sink = Arc::new(CaptureSink::new());
        let extractor = OaiExtractor::new_http(url, "test-model", Arc::clone(&sink) as _);

        let result = extractor.do_extract_entities(&test_extract_options()).await;
        assert!(result.is_err());

        let events = sink.events();
        assert!(events.iter().any(|e| matches!(
            e,
            TelemetryEvent::StructuredOutputParse { call_type, outcome, .. }
                if call_type == "entities" && outcome == "malformed"
        )));
    }

    #[test]
    fn parse_oai_entity_response_missing_summary_retains_all_entities() {
        let resp = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "content": "{\"entities\": [{\"name\": \"Apollo 11\", \"entity_type\": \"Mission\"}, {\"name\": \"Neil Armstrong\", \"entity_type\": \"Person\"}]}"
                }
            }]
        });
        match parse_oai_entity_response(&resp) {
            OaiChatOutcome::Success {
                value: entities,
                defensive_parse,
                dropped,
                ..
            } => {
                assert_eq!(entities.len(), 2, "no entities should be dropped");
                assert_eq!(dropped, 0);
                assert!(entities.iter().all(|e| e.summary.is_empty()));
                assert!(!defensive_parse);
            }
            OaiChatOutcome::BudgetExhausted => panic!("unexpected BudgetExhausted"),
            OaiChatOutcome::ParseError(e) => panic!("unexpected ParseError: {e}"),
        }
    }

    // US1 AS1/AS2 (#314): a response with valid JSON entities missing `summary` retains every
    // entity (defaulted to an empty summary) and is classified `clean`, never `malformed`/
    // `schema_invalid`.
    #[tokio::test]
    async fn do_extract_entities_missing_summary_retains_entities_and_stays_clean() {
        let content = r#"{"entities": [{"name": "Apollo 11", "entity_type": "Mission"}, {"name": "Neil Armstrong", "entity_type": "Person"}]}"#;
        let (url, _server) = spawn_stub_http_server(oai_response_body(content)).await;
        let sink = Arc::new(CaptureSink::new());
        let extractor = OaiExtractor::new_http(url, "test-model", Arc::clone(&sink) as _);

        let (entities, dropped) = extractor
            .do_extract_entities(&test_extract_options())
            .await
            .unwrap();
        assert_eq!(entities.len(), 2, "no entities should be dropped");
        assert_eq!(dropped, 0);
        assert!(entities.iter().all(|e| e.summary.is_empty()));

        let events = sink.events();
        assert!(events.iter().any(|e| matches!(
            e,
            TelemetryEvent::StructuredOutputParse { call_type, outcome, .. }
                if call_type == "entities" && outcome == "clean"
        )));
        assert!(
            !events.iter().any(|e| matches!(
                e,
                TelemetryEvent::StructuredOutputParse { outcome, .. }
                    if outcome == "malformed" || outcome == "schema_invalid"
            )),
            "a missing-summary response must never classify as malformed or schema_invalid"
        );
    }

    // #342: a single-item batch where that item is missing `name` (a genuinely required field)
    // is salvaged, not a hard failure — the batch becomes an empty success with the drop
    // counted, exactly like #314's "all malformed" edge case. This inverts the pre-#342
    // assertion (`result.is_err()` + `outcome == "schema_invalid"`); see the Plan stage's Key
    // Decisions for why `types.rs`'s single-struct deserialize test does NOT flip alongside
    // this one — `salvage_items` relies on that lower-level deserialize continuing to fail.
    #[tokio::test]
    async fn do_extract_entities_all_malformed_batch_salvages_to_empty_success() {
        let content = r#"{"entities": [{"entity_type": "Mission", "summary": "no name here"}]}"#;
        let (url, _server) = spawn_stub_http_server(oai_response_body(content)).await;
        let sink = Arc::new(CaptureSink::new());
        let extractor = OaiExtractor::new_http(url, "test-model", Arc::clone(&sink) as _);

        let (entities, dropped) = extractor
            .do_extract_entities(&test_extract_options())
            .await
            .unwrap();
        assert!(entities.is_empty());
        assert_eq!(dropped, 1);

        let events = sink.events();
        assert!(events.iter().any(|e| matches!(
            e,
            TelemetryEvent::StructuredOutputParse { call_type, outcome, .. }
                if call_type == "entities" && outcome == "salvaged"
        )));
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, TelemetryEvent::ExtractionFailure { .. })),
            "a salvaged response must not emit ExtractionFailure — it's a success, not a failure"
        );
    }

    // FR-004 (#314): a mixed batch (some entities with a summary, some without) fires
    // `EntitiesMissingSummary` with the correct counts.
    #[tokio::test]
    async fn do_extract_entities_emits_entities_missing_summary_on_mixed_batch() {
        let content = r#"{"entities": [{"name": "Apollo 11", "entity_type": "Mission", "summary": "A NASA mission."}, {"name": "Neil Armstrong", "entity_type": "Person"}]}"#;
        let (url, _server) = spawn_stub_http_server(oai_response_body(content)).await;
        let sink = Arc::new(CaptureSink::new());
        let extractor = OaiExtractor::new_http(url, "test-model", Arc::clone(&sink) as _);

        let (entities, dropped) = extractor
            .do_extract_entities(&test_extract_options())
            .await
            .unwrap();
        assert_eq!(entities.len(), 2);
        assert_eq!(dropped, 0);

        let events = sink.events();
        assert!(events.iter().any(|e| matches!(
            e,
            TelemetryEvent::EntitiesMissingSummary { entities_extracted, missing_summary, .. }
                if *entities_extracted == 2 && *missing_summary == 1
        )));
    }

    #[tokio::test]
    async fn do_extract_edges_emits_clean_structured_output_parse_with_edges_call_type() {
        let content = r#"{"edges": [{"source_name": "Alice", "target_name": "Acme", "fact": "Alice works at Acme", "relation_type": "works_at"}]}"#;
        let (url, _server) = spawn_stub_http_server(oai_response_body(content)).await;
        let sink = Arc::new(CaptureSink::new());
        let extractor = OaiExtractor::new_http(url, "test-model", Arc::clone(&sink) as _);

        let (edges, dropped) = extractor
            .do_extract_edges(&test_extract_options(), &["Alice".to_string()])
            .await
            .unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(dropped, 0);

        let events = sink.events();
        assert!(events.iter().any(|e| matches!(
            e,
            TelemetryEvent::StructuredOutputParse { call_type, outcome, .. }
                if call_type == "edges" && outcome == "clean"
        )));
    }

    // FR-001: by default the extract_edges tool schema constrains source_name/target_name to an
    // enum built from the batch's sanitized entity names.
    #[test]
    fn build_edge_tool_schema_enum_contains_exactly_sanitized_names() {
        let names = vec!["Alice".to_string(), "Acme Corp".to_string()];
        let schema = build_edge_tool_schema(Some(&names));

        let source_enum = schema["input_schema"]["properties"]["edges"]["items"]["properties"]
            ["source_name"]["enum"]
            .as_array()
            .expect("source_name.enum must be an array");
        let target_enum = schema["input_schema"]["properties"]["edges"]["items"]["properties"]
            ["target_name"]["enum"]
            .as_array()
            .expect("target_name.enum must be an array");

        let source_names: Vec<&str> = source_enum.iter().filter_map(|v| v.as_str()).collect();
        let target_names: Vec<&str> = target_enum.iter().filter_map(|v| v.as_str()).collect();
        assert_eq!(source_names, vec!["Alice", "Acme Corp"]);
        assert_eq!(target_names, vec!["Alice", "Acme Corp"]);
    }

    // #961: the opt-in stable tool has plain-string endpoints and is constant.
    #[test]
    fn build_edge_tool_schema_stable_has_plain_string_endpoints_and_is_constant() {
        let a = build_edge_tool_schema(None);
        let b = build_edge_tool_schema(None);
        assert_eq!(a.to_string(), b.to_string());
        let props = &a["input_schema"]["properties"]["edges"]["items"]["properties"];
        assert_eq!(props["source_name"], json!({"type": "string"}));
        assert_eq!(props["target_name"], json!({"type": "string"}));
    }

    #[tokio::test]
    async fn do_extract_edges_skips_http_call_when_entity_names_sanitize_to_empty() {
        let sink: Arc<dyn TelemetrySink> = Arc::new(NoopSink);
        // Point at an address nothing listens on — if do_extract_edges attempted an HTTP call
        // it would fail; returning Ok(vec![]) proves the call was skipped entirely.
        let extractor = AnthropicExtractor::with_url(
            "claude-haiku-4-5-20251001".to_string(),
            "key".to_string(),
            "http://127.0.0.1:1/v1/messages".to_string(),
            sink,
        );

        let (edges, dropped) = extractor
            .do_extract_edges(
                &test_extract_options(),
                &["   ".to_string(), "\n".to_string()],
            )
            .await
            .unwrap();
        assert!(edges.is_empty());
        assert_eq!(dropped, 0);
    }

    // ── judge_duplicates (#652) ───────────────────────────────────────────────

    fn judge_pairs(n: usize) -> Vec<DuplicatePair> {
        (0..n)
            .map(|i| {
                let side = |name: &str| dedup_judge::DedupSide {
                    name: name.to_string(),
                    entity_type: "Person".to_string(),
                    summary: String::new(),
                };
                DuplicatePair {
                    existing: side(&format!("Existing {i}")),
                    incoming: side(&format!("Incoming {i}")),
                }
            })
            .collect()
    }

    fn anthropic_response_body(text: &str) -> String {
        json!({
            "content": [{"type": "text", "text": text}],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        })
        .to_string()
    }

    #[tokio::test]
    async fn oai_judge_duplicates_confirms_and_rejects_and_tags_dedup_role() {
        let content = r#"{"verdicts":[{"id":0,"duplicate":true},{"id":1,"duplicate":false}]}"#;
        let body = json!({
            "choices": [{"finish_reason": "stop", "message": {"content": content}}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2}
        })
        .to_string();
        let (url, _server) = spawn_stub_http_server(body).await;
        let sink = Arc::new(CaptureSink::new());
        let extractor = OaiExtractor::new_http(url, "test-model", Arc::clone(&sink) as _);

        let verdicts = extractor.judge_duplicates(&judge_pairs(2)).await.unwrap();
        assert_eq!(
            verdicts,
            vec![DedupVerdict::Duplicate, DedupVerdict::Distinct]
        );
        assert!(sink.events().iter().any(|e| matches!(
            e,
            TelemetryEvent::TokenUsage { role, .. } if role == "dedup"
        )));
    }

    #[tokio::test]
    async fn oai_judge_duplicates_malformed_is_unknown_and_error_is_err() {
        let (url, _server) = spawn_stub_http_server(oai_response_body("yes, same")).await;
        let sink: Arc<dyn TelemetrySink> = Arc::new(NoopSink);
        let extractor = OaiExtractor::new_http(url, "test-model", Arc::clone(&sink));
        let verdicts = extractor.judge_duplicates(&judge_pairs(2)).await.unwrap();
        assert_eq!(verdicts, vec![DedupVerdict::Unknown; 2]);

        let dead =
            OaiExtractor::new_http("http://127.0.0.1:1/v1/chat/completions", "test-model", sink);
        assert!(dead.judge_duplicates(&judge_pairs(1)).await.is_err());
    }

    #[tokio::test]
    async fn anthropic_judge_duplicates_confirms_rejects_and_handles_failure() {
        let text = r#"{"verdicts":[{"id":1,"duplicate":true},{"id":0,"duplicate":false}]}"#;
        let (url, _server) = spawn_stub_http_server(anthropic_response_body(text)).await;
        let sink = Arc::new(CaptureSink::new());
        let extractor = AnthropicExtractor::with_url(
            "claude-haiku-4-5-20251001".to_string(),
            "key".to_string(),
            url,
            Arc::clone(&sink) as _,
        );
        let verdicts = extractor.judge_duplicates(&judge_pairs(2)).await.unwrap();
        assert_eq!(
            verdicts,
            vec![DedupVerdict::Distinct, DedupVerdict::Duplicate]
        );
        assert!(sink.events().iter().any(|e| matches!(
            e,
            TelemetryEvent::TokenUsage { role, .. } if role == "dedup"
        )));

        let (url, _server) = spawn_stub_http_server(anthropic_response_body("nope")).await;
        let extractor = AnthropicExtractor::with_url(
            "claude-haiku-4-5-20251001".to_string(),
            "key".to_string(),
            url,
            Arc::new(NoopSink),
        );
        let verdicts = extractor.judge_duplicates(&judge_pairs(1)).await.unwrap();
        assert_eq!(verdicts, vec![DedupVerdict::Unknown]);

        let dead = AnthropicExtractor::with_url(
            "claude-haiku-4-5-20251001".to_string(),
            "key".to_string(),
            "http://127.0.0.1:1/v1/messages".to_string(),
            Arc::new(NoopSink),
        );
        assert!(dead.judge_duplicates(&judge_pairs(1)).await.is_err());
    }

    #[test]
    fn unconfigured_extractor_reports_not_configured() {
        assert!(!UnconfiguredExtractor.is_configured());
        assert!(MockExtractor.is_configured());
    }

    // ── Classification truncation recovery (issue #936) ───────────────────────

    /// Stub HTTP server that answers each incoming connection with the next queued body (each
    /// response closes the connection, so one request == one connection) and records every
    /// request body as parsed JSON. Returns `(url, captured_request_bodies, handle)`.
    async fn spawn_sequenced_stub_http_server(
        bodies: Vec<String>,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured_in = std::sync::Arc::clone(&captured);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            for body in bodies {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let mut content_length = 0usize;
                loop {
                    let mut line = String::new();
                    let n = reader.read_line(&mut line).await.unwrap_or(0);
                    if n == 0 || line == "\r\n" || line == "\n" {
                        break;
                    }
                    if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                        content_length = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut buf = vec![0u8; content_length];
                reader.read_exact(&mut buf).await.ok();
                if let Ok(v) = serde_json::from_slice::<Value>(&buf) {
                    captured_in.lock().unwrap().push(v);
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                write_half.write_all(response.as_bytes()).await.ok();
            }
        });
        (
            format!("http://{addr}/v1/chat/completions"),
            captured,
            handle,
        )
    }

    fn oai_body_with_finish(content: &str, finish: &str) -> String {
        json!({
            "choices": [{"finish_reason": finish, "message": {"content": content}}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        })
        .to_string()
    }

    fn anthropic_body_with_stop(text: &str, stop: &str) -> String {
        json!({
            "content": [{"type": "text", "text": text}],
            "stop_reason": stop,
            "usage": {"input_tokens": 10, "output_tokens": 5}
        })
        .to_string()
    }

    fn classify_roles(sink: &CaptureSink) -> Vec<String> {
        sink.events()
            .into_iter()
            .filter_map(|e| match e {
                TelemetryEvent::TokenUsage { role, .. } => Some(role),
                _ => None,
            })
            .collect()
    }

    fn request_max_tokens(req: &Value) -> u64 {
        req["max_tokens"].as_u64().unwrap()
    }

    #[test]
    fn classify_retry_limit_doubles_once_within_ceiling() {
        assert_eq!(classify_retry_limit(864, 32_768, false), Some(1728));
        // Clamped to the ceiling.
        assert_eq!(classify_retry_limit(3_000, 4_096, false), Some(4_096));
        // Already at the ceiling: no larger request is possible.
        assert_eq!(classify_retry_limit(4_096, 4_096, false), None);
        // The single retry is spent.
        assert_eq!(classify_retry_limit(864, 32_768, true), None);
    }

    fn fifty_entities() -> Vec<(String, String)> {
        (0..50)
            .map(|i| (format!("Entity{i}"), format!("summary {i}")))
            .collect()
    }

    #[tokio::test]
    async fn oai_classify_entities_retries_truncated_response_with_larger_limit() {
        let ok = r#"{"types": ["Person", "Place"]}"#;
        let (url, reqs, _server) = spawn_sequenced_stub_http_server(vec![
            oai_body_with_finish(r#"{"types": ["Per"#, "length"),
            oai_body_with_finish(ok, "stop"),
        ])
        .await;
        let sink = Arc::new(CaptureSink::new());
        let extractor = OaiExtractor::new_http(url, "test-model", Arc::clone(&sink) as _);

        let got = extractor
            .do_classify_entities(&[("A", "a"), ("B", "b")], None)
            .await
            .unwrap();
        assert_eq!(got, vec!["Person", "Place"]);

        let reqs = reqs.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        let first = request_max_tokens(&reqs[0]);
        let second = request_max_tokens(&reqs[1]);
        assert!(second > first);
        assert!(second <= u64::from(resolve_max_tokens_ceiling()));
        assert_eq!(classify_roles(&sink), vec!["classify", "classify"]);
    }

    #[tokio::test]
    async fn oai_classify_entities_truncated_twice_is_classify_truncated() {
        let (url, reqs, _server) = spawn_sequenced_stub_http_server(vec![
            oai_body_with_finish(r#"{"types": ["Per"#, "length"),
            oai_body_with_finish(r#"{"types": ["Person", "Pl"#, "length"),
        ])
        .await;
        let extractor = OaiExtractor::new_http(url, "test-model", Arc::new(NoopSink) as _);

        let err = extractor
            .do_classify_entities(&[("A", "a"), ("B", "b")], None)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::ClassifyTruncated { .. }), "{err:?}");
        // Exactly one retry, never a third request.
        assert_eq!(reqs.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn oai_classify_entities_full_batch_requests_more_than_512_tokens() {
        let owned = fifty_entities();
        let entities: Vec<(&str, &str)> = owned
            .iter()
            .map(|(n, s)| (n.as_str(), s.as_str()))
            .collect();
        let types = vec!["Person"; 50];
        let (url, reqs, _server) = spawn_sequenced_stub_http_server(vec![oai_body_with_finish(
            &json!({"types": types}).to_string(),
            "stop",
        )])
        .await;
        let extractor = OaiExtractor::new_http(url, "test-model", Arc::new(NoopSink) as _);

        let got = extractor
            .do_classify_entities(&entities, None)
            .await
            .unwrap();
        assert_eq!(got.len(), 50);
        let first = request_max_tokens(&reqs.lock().unwrap()[0]);
        assert!(
            first > 512,
            "full batch must exceed the old fixed 512, got {first}"
        );
        assert!(first <= u64::from(resolve_max_tokens_ceiling()));
    }

    #[tokio::test]
    async fn oai_classify_relations_retries_then_fails_when_still_truncated() {
        let allowed = vec![("WORKS_AT".to_string(), None)];
        // Retry succeeds.
        let (url, reqs, _server) = spawn_sequenced_stub_http_server(vec![
            oai_body_with_finish(r#"{"types": ["WOR"#, "length"),
            oai_body_with_finish(r#"{"types": ["WORKS_AT"]}"#, "stop"),
        ])
        .await;
        let sink = Arc::new(CaptureSink::new());
        let extractor = OaiExtractor::new_http(url, "test-model", Arc::clone(&sink) as _);
        let got = extractor
            .do_classify_relations(&[("Alice works at Acme", "")], &allowed)
            .await
            .unwrap();
        assert_eq!(got, vec!["WORKS_AT"]);
        {
            let reqs = reqs.lock().unwrap();
            assert_eq!(reqs.len(), 2);
            assert!(request_max_tokens(&reqs[1]) > request_max_tokens(&reqs[0]));
        }
        assert_eq!(classify_roles(&sink), vec!["classify", "classify"]);

        // Truncated on both attempts.
        let (url, _reqs, _server) = spawn_sequenced_stub_http_server(vec![
            oai_body_with_finish("{", "length"),
            oai_body_with_finish("{", "length"),
        ])
        .await;
        let extractor = OaiExtractor::new_http(url, "test-model", Arc::new(NoopSink) as _);
        let err = extractor
            .do_classify_relations(&[("Alice works at Acme", "")], &allowed)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::ClassifyTruncated { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn anthropic_classify_entities_retries_on_stop_reason_max_tokens() {
        let (url, reqs, _server) = spawn_sequenced_stub_http_server(vec![
            anthropic_body_with_stop(r#"["Per"#, "max_tokens"),
            anthropic_body_with_stop(r#"["Person", "Place"]"#, "end_turn"),
        ])
        .await;
        let sink = Arc::new(CaptureSink::new());
        let extractor = AnthropicExtractor::with_url(
            "test-model".to_string(),
            "key".to_string(),
            url,
            Arc::clone(&sink) as _,
        );

        let got = extractor
            .do_classify_entities(&[("A", "a"), ("B", "b")], None)
            .await
            .unwrap();
        assert_eq!(got, vec!["Person", "Place"]);

        let reqs = reqs.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        let (first, second) = (request_max_tokens(&reqs[0]), request_max_tokens(&reqs[1]));
        assert!(second > first && second <= u64::from(resolve_max_tokens_ceiling()));
        assert_eq!(classify_roles(&sink), vec!["classify", "classify"]);
    }

    #[tokio::test]
    async fn anthropic_classify_relations_truncated_twice_is_classify_truncated() {
        let (url, reqs, _server) = spawn_sequenced_stub_http_server(vec![
            anthropic_body_with_stop(r#"["WOR"#, "max_tokens"),
            anthropic_body_with_stop(r#"["WORKS_AT", "WO"#, "max_tokens"),
        ])
        .await;
        let extractor = AnthropicExtractor::with_url(
            "test-model".to_string(),
            "key".to_string(),
            url,
            Arc::new(NoopSink) as _,
        );
        let allowed = vec![("WORKS_AT".to_string(), None)];
        let err = extractor
            .do_classify_relations(&[("a", ""), ("b", "")], &allowed)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::ClassifyTruncated { .. }), "{err:?}");
        assert_eq!(reqs.lock().unwrap().len(), 2);
    }
    // ── Haiku 5.5: read the answer by block type (issue #975) ─────────────────

    const THINKING_SENTINEL: &str = "SENTINEL-THINKING-CONTENT-DO-NOT-LEAK";

    fn thinking_block() -> Value {
        json!({"type": "thinking", "thinking": THINKING_SENTINEL, "signature": "sig"})
    }

    fn text_block(text: &str) -> Value {
        json!({"type": "text", "text": text})
    }

    fn anthropic_body_blocks(blocks: Vec<Value>, stop: &str) -> String {
        json!({
            "content": blocks,
            "stop_reason": stop,
            "usage": {"input_tokens": 10, "output_tokens": 5}
        })
        .to_string()
    }

    #[derive(Clone, Copy, Debug)]
    enum Site {
        Consolidate,
        Judge,
        ClassifyEntities,
        ClassifyRelations,
    }

    const ALL_SITES: [Site; 4] = [
        Site::Consolidate,
        Site::Judge,
        Site::ClassifyEntities,
        Site::ClassifyRelations,
    ];

    impl Site {
        /// The answer text each site parses into `expected_ok`.
        fn answer(self) -> &'static str {
            match self {
                Site::Consolidate => r#"{"summary": "Merged."}"#,
                Site::Judge => r#"{"verdicts":[{"id":0,"duplicate":true}]}"#,
                Site::ClassifyEntities => r#"["Person"]"#,
                Site::ClassifyRelations => r#"["WORKS_AT"]"#,
            }
        }

        fn expected_ok(self) -> &'static str {
            match self {
                Site::Consolidate => "Merged.",
                Site::Judge => "Duplicate",
                Site::ClassifyEntities => "Person",
                Site::ClassifyRelations => "WORKS_AT",
            }
        }

        fn initial_max_tokens(self) -> u64 {
            match self {
                Site::Consolidate => 512,
                Site::Judge => u64::from(dedup_judge::JUDGE_MAX_TOKENS),
                Site::ClassifyEntities => u64::from(classify_max_tokens(1, 512)),
                Site::ClassifyRelations => u64::from(classify_max_tokens(1, 1024)),
            }
        }

        /// The cap the (single) retry should ask for, from `first`.
        fn expected_retry_max_tokens(self, first: u64) -> u64 {
            let ceiling = u64::from(resolve_max_tokens_ceiling());
            match self {
                Site::Consolidate | Site::Judge => (first * 4).min(ceiling),
                Site::ClassifyEntities | Site::ClassifyRelations => (first * 2).min(ceiling),
            }
        }

        fn label(self) -> &'static str {
            match self {
                Site::Consolidate => "consolidate_summary",
                Site::Judge => "judge_duplicates",
                Site::ClassifyEntities => "classify_entities",
                Site::ClassifyRelations => "classify_relations",
            }
        }
    }

    /// Runs one non-tool call against queued canned replies; returns the outcome rendered to a
    /// comparable string and every captured request body.
    async fn run_site(site: Site, bodies: Vec<String>) -> (Result<String, Error>, Vec<Value>) {
        let (url, reqs, _server) = spawn_sequenced_stub_http_server(bodies).await;
        let extractor = AnthropicExtractor::with_url(
            "test-model".to_string(),
            "key".to_string(),
            url,
            Arc::new(NoopSink) as _,
        );
        let out = match site {
            Site::Consolidate => {
                extractor
                    .do_consolidate_summary("Alice", "old summary", "new fact")
                    .await
            }
            Site::Judge => extractor
                .do_judge_duplicates(&judge_pairs(1))
                .await
                .map(|v| format!("{:?}", v[0])),
            Site::ClassifyEntities => extractor
                .do_classify_entities(&[("A", "a")], None)
                .await
                .map(|v| v.join(",")),
            Site::ClassifyRelations => extractor
                .do_classify_relations(
                    &[("Alice works at Acme", "")],
                    &[("WORKS_AT".to_string(), None)],
                )
                .await
                .map(|v| v.join(",")),
        };
        let captured = reqs.lock().unwrap().clone();
        (out, captured)
    }

    #[test]
    fn answer_text_selects_first_text_block_by_type() {
        let resp = json!({"content": [
            thinking_block(),
            {"type": "redacted_thinking", "data": "xx"},
            text_block("first"),
            text_block("second"),
        ]});
        assert_eq!(anthropic_answer_text(&resp).unwrap(), "first");
        let resp = json!({"content": [text_block("only")]});
        assert_eq!(anthropic_answer_text(&resp).unwrap(), "only");
    }

    #[test]
    fn answer_text_miss_names_stop_reason_and_block_types_without_contents() {
        let resp = json!({
            "stop_reason": "max_tokens",
            "content": [thinking_block(), {"type": "redacted_thinking", "data": "SECRET"}]
        });
        let miss = anthropic_answer_text(&resp).unwrap_err();
        assert_eq!(
            miss.to_string(),
            "stop_reason=max_tokens blocks=[thinking,redacted_thinking]"
        );
        let msg = miss.to_error("x").to_string();
        assert!(
            !msg.contains(THINKING_SENTINEL) && !msg.contains("SECRET"),
            "{msg}"
        );
        assert!(msg.contains("missing content text"), "{msg}");
    }

    #[test]
    fn answer_text_miss_handles_absent_empty_and_odd_shapes() {
        for resp in [json!({}), json!({"content": []}), json!({"content": "str"})] {
            assert_eq!(
                anthropic_answer_text(&resp).unwrap_err().to_string(),
                "stop_reason=none blocks=[]"
            );
        }
        // A text-typed block without a string `text` is not an answer; odd types are masked.
        let resp = json!({
            "stop_reason": "has spaces & secrets",
            "content": [{"type": "text"}, {"type": "weird type!"}, {"x": 1}]
        });
        assert_eq!(
            anthropic_answer_text(&resp).unwrap_err().to_string(),
            "stop_reason=? blocks=[text,?,?]"
        );
    }

    #[tokio::test]
    async fn non_tool_calls_read_text_after_thinking_blocks() {
        for site in ALL_SITES {
            let (out, reqs) = run_site(
                site,
                vec![anthropic_body_blocks(
                    vec![thinking_block(), text_block(site.answer())],
                    "end_turn",
                )],
            )
            .await;
            assert_eq!(out.unwrap(), site.expected_ok(), "{site:?}");
            assert_eq!(reqs.len(), 1, "{site:?}");
        }
    }

    #[tokio::test]
    async fn non_tool_calls_text_only_reply_is_unchanged_and_first_request_shape_is_kept() {
        for site in ALL_SITES {
            let (out, reqs) = run_site(
                site,
                vec![anthropic_body_blocks(
                    vec![text_block(site.answer())],
                    "end_turn",
                )],
            )
            .await;
            assert_eq!(out.unwrap(), site.expected_ok(), "{site:?}");
            assert_eq!(reqs.len(), 1, "{site:?}");
            let first = reqs[0].as_object().unwrap();
            let mut keys: Vec<&str> = first.keys().map(String::as_str).collect();
            keys.sort_unstable();
            assert_eq!(
                keys,
                ["max_tokens", "messages", "model", "system"],
                "{site:?}"
            );
            assert_eq!(
                request_max_tokens(&reqs[0]),
                site.initial_max_tokens(),
                "{site:?}"
            );
        }
    }

    #[tokio::test]
    async fn non_tool_calls_retry_once_with_larger_cap_when_thinking_ate_the_budget() {
        for site in ALL_SITES {
            let (out, reqs) = run_site(
                site,
                vec![
                    anthropic_body_blocks(vec![thinking_block()], "max_tokens"),
                    anthropic_body_blocks(
                        vec![thinking_block(), text_block(site.answer())],
                        "end_turn",
                    ),
                ],
            )
            .await;
            assert_eq!(out.unwrap(), site.expected_ok(), "{site:?}");
            assert_eq!(reqs.len(), 2, "{site:?}");
            let (first, second) = (request_max_tokens(&reqs[0]), request_max_tokens(&reqs[1]));
            assert_eq!(first, site.initial_max_tokens(), "{site:?}");
            assert!(second > first, "{site:?}");
            assert!(
                second <= u64::from(resolve_max_tokens_ceiling()),
                "{site:?}"
            );
            assert_eq!(second, site.expected_retry_max_tokens(first), "{site:?}");
            // Only `max_tokens` differs between the two bodies.
            let (mut a, mut b) = (reqs[0].clone(), reqs[1].clone());
            a["max_tokens"] = json!(0);
            b["max_tokens"] = json!(0);
            assert_eq!(a, b, "{site:?}");
        }
    }

    #[tokio::test]
    async fn non_tool_calls_error_names_stop_reason_and_blocks_after_one_retry() {
        for site in ALL_SITES {
            let (out, reqs) = run_site(
                site,
                vec![
                    anthropic_body_blocks(vec![thinking_block()], "max_tokens"),
                    anthropic_body_blocks(vec![thinking_block()], "max_tokens"),
                    // A third reply must never be requested.
                    anthropic_body_blocks(vec![text_block(site.answer())], "end_turn"),
                ],
            )
            .await;
            let err = out.unwrap_err();
            assert!(matches!(err, Error::Ipc(_)), "{site:?}: {err:?}");
            let msg = err.to_string();
            assert!(msg.contains(site.label()), "{site:?}: {msg}");
            assert!(
                msg.contains("stop_reason=max_tokens blocks=[thinking]"),
                "{site:?}: {msg}"
            );
            assert!(!msg.contains(THINKING_SENTINEL), "{site:?}: {msg}");
            assert_eq!(reqs.len(), 2, "{site:?}: exactly one retry");
        }
    }

    #[tokio::test]
    async fn non_tool_calls_do_not_retry_when_missing_text_is_not_a_max_tokens_stop() {
        for site in ALL_SITES {
            let (out, reqs) = run_site(
                site,
                vec![
                    anthropic_body_blocks(vec![thinking_block()], "end_turn"),
                    anthropic_body_blocks(vec![text_block(site.answer())], "end_turn"),
                ],
            )
            .await;
            let msg = out.unwrap_err().to_string();
            assert!(
                msg.contains("stop_reason=end_turn blocks=[thinking]"),
                "{site:?}: {msg}"
            );
            assert_eq!(reqs.len(), 1, "{site:?}");
        }
    }

    #[tokio::test]
    async fn consolidate_and_judge_truncated_answer_with_text_is_not_retried() {
        // A `max_tokens` reply that *has* a text block keeps today's behaviour: no new retry.
        for site in [Site::Consolidate, Site::Judge] {
            let (_out, reqs) = run_site(
                site,
                vec![
                    anthropic_body_blocks(vec![text_block("{\"summary\": \"cut")], "max_tokens"),
                    anthropic_body_blocks(vec![text_block(site.answer())], "end_turn"),
                ],
            )
            .await;
            assert_eq!(reqs.len(), 1, "{site:?}");
        }
    }

    #[tokio::test]
    async fn classify_truncated_answer_with_text_stays_classify_truncated() {
        let (out, reqs) = run_site(
            Site::ClassifyEntities,
            vec![
                anthropic_body_blocks(vec![text_block(r#"["Per"#)], "max_tokens"),
                anthropic_body_blocks(vec![text_block(r#"["Person", "Pl"#)], "max_tokens"),
            ],
        )
        .await;
        assert!(matches!(out.unwrap_err(), Error::ClassifyTruncated { .. }));
        assert_eq!(reqs.len(), 2);
    }

    #[tokio::test]
    async fn consolidation_failure_error_is_what_the_caller_falls_back_on() {
        // `consolidation::finish_consolidation` degrades any non-`Config` consolidation error to
        // `fallback_merge` and logs `{e}`; assert the error is that kind and carries the diagnostic suffix.
        let (out, _reqs) = run_site(
            Site::Consolidate,
            vec![
                anthropic_body_blocks(vec![thinking_block()], "max_tokens"),
                anthropic_body_blocks(vec![thinking_block()], "max_tokens"),
            ],
        )
        .await;
        let err = out.unwrap_err();
        assert!(!matches!(err, Error::Config(_)));
        assert!(err
            .to_string()
            .contains("stop_reason=max_tokens blocks=[thinking]"));
        let merged = crate::summary_merge::fallback_merge("old summary", "new fact");
        assert!(!merged.is_empty());
    }

    // ── Short-answer calls on thinking-by-default models (issue #991) ────────────────────────

    const BEDROCK_HAIKU_5_5: &str = "us.anthropic.claude-haiku-5-5-20260101-v1:0";

    /// Like [`run_site`], with an explicit model, effort setting and telemetry sink.
    async fn run_site_for(
        site: Site,
        model: &str,
        effort: ShortCallEffort,
        bodies: Vec<String>,
    ) -> (Result<String, Error>, Vec<Value>, Arc<CaptureSink>) {
        let (url, reqs, _server) = spawn_sequenced_stub_http_server(bodies).await;
        let sink = Arc::new(CaptureSink::new());
        let extractor = AnthropicExtractor::with_url(
            model.to_string(),
            "key".to_string(),
            url,
            Arc::clone(&sink) as _,
        )
        .with_short_call_effort(effort);
        let out = match site {
            Site::Consolidate => {
                extractor
                    .do_consolidate_summary("Alice", "old summary", "new fact")
                    .await
            }
            Site::Judge => extractor
                .do_judge_duplicates(&judge_pairs(1))
                .await
                .map(|v| format!("{:?}", v[0])),
            Site::ClassifyEntities => extractor
                .do_classify_entities(&[("A", "a")], None)
                .await
                .map(|v| v.join(",")),
            Site::ClassifyRelations => extractor
                .do_classify_relations(
                    &[("Alice works at Acme", "")],
                    &[("WORKS_AT".to_string(), None)],
                )
                .await
                .map(|v| v.join(",")),
        };
        let captured = reqs.lock().unwrap().clone();
        (out, captured, sink)
    }

    fn ok_reply(site: Site) -> String {
        anthropic_body_blocks(vec![text_block(site.answer())], "end_turn")
    }

    fn thinking_only_reply() -> String {
        anthropic_body_blocks(vec![thinking_block()], "max_tokens")
    }

    fn cap_hit_calls(sink: &CaptureSink) -> Vec<String> {
        sink.events()
            .into_iter()
            .filter_map(|e| match e {
                TelemetryEvent::ShortCallCapHit { call, .. } => Some(call),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn thinking_models_first_request_carries_low_effort_and_larger_cap() {
        for model in ["claude-haiku-5-5", BEDROCK_HAIKU_5_5] {
            for site in ALL_SITES {
                let (out, reqs, _) =
                    run_site_for(site, model, ShortCallEffort::Low, vec![ok_reply(site)]).await;
                assert_eq!(out.unwrap(), site.expected_ok(), "{model} {site:?}");
                assert_eq!(reqs.len(), 1, "{model} {site:?}");
                assert_eq!(
                    reqs[0]["output_config"],
                    json!({"effort": "low"}),
                    "{model} {site:?}"
                );
                assert!(reqs[0].get("thinking").is_none(), "{model} {site:?}");
                let cap = request_max_tokens(&reqs[0]);
                assert!(cap >= 2048, "{model} {site:?}: {cap}");
                assert_eq!(cap, site.initial_max_tokens().max(2048), "{model} {site:?}");
            }
        }
    }

    #[tokio::test]
    async fn non_thinking_models_first_request_is_unchanged() {
        for model in ["claude-haiku-4-5", "claude-sonnet-4-6"] {
            for site in ALL_SITES {
                for effort in [ShortCallEffort::Low, ShortCallEffort::High] {
                    let (out, reqs, _) =
                        run_site_for(site, model, effort, vec![ok_reply(site)]).await;
                    assert_eq!(out.unwrap(), site.expected_ok(), "{model} {site:?}");
                    let first = reqs[0].as_object().unwrap();
                    let mut keys: Vec<&str> = first.keys().map(String::as_str).collect();
                    keys.sort_unstable();
                    assert_eq!(keys, ["max_tokens", "messages", "model", "system"]);
                    assert_eq!(
                        request_max_tokens(&reqs[0]),
                        site.initial_max_tokens(),
                        "{model} {site:?}"
                    );
                    // Byte-identical to the request an unrecognised model sends.
                    let (_, control, _) =
                        run_site_for(site, "test-model", effort, vec![ok_reply(site)]).await;
                    let (mut a, mut b) = (reqs[0].clone(), control[0].clone());
                    a["model"] = json!("");
                    b["model"] = json!("");
                    assert_eq!(a, b, "{model} {site:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn effort_setting_selects_output_config_but_keeps_larger_cap() {
        for site in ALL_SITES {
            for (effort, wire) in [
                (ShortCallEffort::Medium, Some("medium")),
                (ShortCallEffort::High, Some("high")),
                (ShortCallEffort::Default, None),
            ] {
                let (_, reqs, _) =
                    run_site_for(site, "claude-haiku-5-5", effort, vec![ok_reply(site)]).await;
                match wire {
                    Some(w) => assert_eq!(reqs[0]["output_config"], json!({"effort": w})),
                    None => assert!(reqs[0].get("output_config").is_none(), "{site:?}"),
                }
                assert!(request_max_tokens(&reqs[0]) >= 2048, "{site:?}");
                assert!(reqs[0].get("thinking").is_none(), "{site:?}");
            }
        }
    }

    #[tokio::test]
    async fn thinking_only_reply_to_new_first_request_retries_once_at_4x_new_cap() {
        for site in [Site::Consolidate, Site::Judge] {
            let (out, reqs, sink) = run_site_for(
                site,
                "claude-haiku-5-5",
                ShortCallEffort::Low,
                vec![thinking_only_reply(), ok_reply(site)],
            )
            .await;
            assert_eq!(out.unwrap(), site.expected_ok(), "{site:?}");
            assert_eq!(reqs.len(), 2, "{site:?}");
            assert_eq!(request_max_tokens(&reqs[0]), 2048, "{site:?}");
            assert_eq!(request_max_tokens(&reqs[1]), 8192, "{site:?}");
            // The retry keeps the effort; only the cap changes.
            assert_eq!(reqs[1]["output_config"], json!({"effort": "low"}));
            assert_eq!(
                cap_hit_calls(&sink).len(),
                1,
                "{site:?}: one first-attempt hit"
            );
        }
    }

    #[tokio::test]
    async fn consolidation_falls_back_after_second_thinking_only_reply_on_new_cap() {
        let (out, reqs, sink) = run_site_for(
            Site::Consolidate,
            "claude-haiku-5-5",
            ShortCallEffort::Low,
            vec![
                thinking_only_reply(),
                thinking_only_reply(),
                ok_reply(Site::Consolidate),
            ],
        )
        .await;
        assert!(out.unwrap_err().to_string().contains("consolidate_summary"));
        assert_eq!(reqs.len(), 2);
        // A second-attempt hit is not a first-attempt cap hit.
        assert_eq!(cap_hit_calls(&sink), vec!["consolidate_summary"]);
    }

    #[tokio::test]
    async fn classify_keeps_doubling_retry_from_new_cap() {
        for site in [Site::ClassifyEntities, Site::ClassifyRelations] {
            let (out, reqs, sink) = run_site_for(
                site,
                "claude-haiku-5-5",
                ShortCallEffort::Low,
                vec![thinking_only_reply(), ok_reply(site)],
            )
            .await;
            assert_eq!(out.unwrap(), site.expected_ok(), "{site:?}");
            assert_eq!(reqs.len(), 2, "{site:?}");
            assert_eq!(request_max_tokens(&reqs[0]), 2048, "{site:?}");
            assert_eq!(request_max_tokens(&reqs[1]), 4096, "{site:?}");
            assert_eq!(cap_hit_calls(&sink).len(), 1, "{site:?}");
        }
    }

    #[tokio::test]
    async fn cap_hit_is_counted_per_call_on_first_attempt_only() {
        // Non-thinking models report too (a before/after baseline), under the call's own name.
        for site in ALL_SITES {
            let (_, _, sink) = run_site_for(
                site,
                "test-model",
                ShortCallEffort::Low,
                vec![thinking_only_reply(), ok_reply(site)],
            )
            .await;
            assert_eq!(cap_hit_calls(&sink), vec![site.label()], "{site:?}");
            let (_, _, sink) = run_site_for(
                site,
                "test-model",
                ShortCallEffort::Low,
                vec![ok_reply(site)],
            )
            .await;
            assert!(cap_hit_calls(&sink).is_empty(), "{site:?}");
        }
    }

    #[tokio::test]
    async fn consolidation_and_judge_usage_carry_their_own_roles() {
        for (site, role) in [
            (Site::Consolidate, "consolidate"),
            (Site::Judge, "dedup"),
            (Site::ClassifyEntities, "classify"),
        ] {
            let (_, _, sink) = run_site_for(
                site,
                "test-model",
                ShortCallEffort::Low,
                vec![ok_reply(site)],
            )
            .await;
            let roles: Vec<String> = sink
                .events()
                .into_iter()
                .filter_map(|e| match e {
                    TelemetryEvent::TokenUsage { role, .. } => Some(role),
                    _ => None,
                })
                .collect();
            assert_eq!(roles, vec![role], "{site:?}");
        }
    }

    #[test]
    fn short_call_plan_respects_ceiling_and_large_classify_cap() {
        let ex = AnthropicExtractor::with_url(
            "claude-haiku-5-5".to_string(),
            "key".to_string(),
            "http://127.0.0.1:1".to_string(),
            Arc::new(NoopSink),
        )
        .with_short_call_effort(ShortCallEffort::Low);
        assert_eq!(ex.short_call_plan(512, 32_768).max_tokens, 2048);
        assert_eq!(ex.short_call_plan(5_000, 32_768).max_tokens, 5_000);
        assert_eq!(ex.short_call_plan(512, 1_000).max_tokens, 1_000);
        let other = AnthropicExtractor::with_url(
            "claude-haiku-4-5".to_string(),
            "key".to_string(),
            "http://127.0.0.1:1".to_string(),
            Arc::new(NoopSink),
        );
        let plan = other.short_call_plan(512, 32_768);
        assert_eq!((plan.max_tokens, plan.effort), (512, None));
    }

    #[tokio::test]
    async fn gateway_shaped_endpoint_gets_cap_and_effort_without_model() {
        let (url, reqs, _server) =
            spawn_sequenced_stub_http_server(vec![ok_reply(Site::Consolidate)]).await;
        let mut cfg = AnthropicEndpointConfig::with_url_and_key(url, "key".to_string());
        cfg.omit_model = true;
        cfg.version_in = VersionPlacement::Body;
        let ex = AnthropicExtractor::from_env(Arc::new(NoopSink)).with_endpoint_config(cfg);
        let ex = AnthropicExtractor {
            model: BEDROCK_HAIKU_5_5.to_string(),
            ..ex
        }
        .with_short_call_effort(ShortCallEffort::Low);
        ex.do_consolidate_summary("Alice", "old", "new")
            .await
            .unwrap();
        let reqs = reqs.lock().unwrap();
        assert!(reqs[0].get("model").is_none());
        assert!(reqs[0].get("anthropic_version").is_some());
        assert_eq!(reqs[0]["output_config"], json!({"effort": "low"}));
        assert_eq!(request_max_tokens(&reqs[0]), 2048);
    }
}
