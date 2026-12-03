use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedSender;
use uuid::Uuid;

use crate::{
    app_state::{build_indices_once, load_db, AppState, GroupDriftStatus, OntologyDriftState},
    assert, backfill, backfill_summary_embeddings, canonicalize, corrections,
    cross_group::{self, CreateCrossGroupEdgeParams, EndpointSpec},
    db::{self, Db},
    embedder::{EmbedRole, EMBEDDER_UNREACHABLE_DEGRADED_REASON},
    episode,
    error::{is_missing_index_error, is_missing_table_error, Error, MISSING_INDEX_USER_MSG},
    group_purge,
    ipc::{IpcRequest, IpcResponse},
    ontology_sidecar,
    pointer::{self, EndpointSide, PointerStateCounts},
    rebuild_job::{JobStatus, RebuildJob},
    reembed_missing,
    replay::{ProgressFn, ReplayOptions, ReplayProgress, WalReplayer},
    reprocess_relations, search,
    telemetry::{now_ms, TelemetryEvent},
    types::{EntityRow, RelatesToEdge, SourceType},
    wal::WalWriter,
    wal_exec, wal_group,
    wal_group::DEFAULT_GROUP_ID,
};

/// Interval (in processed items) between periodic progress sends for long-running
/// reprocess passes. Mirrors `reprocess_relations::PROGRESS_EVERY`.
const REPROCESS_PROGRESS_EVERY: usize = 5000;

/// Dispatches an IPC request to the appropriate library function. [IPC]
///
/// `progress_tx` is `Some` when the caller detected `_progress_token` in the request params;
/// only `knowledge_rebuild_from_wal` uses it. All other handlers ignore it.
pub async fn dispatch(
    req: IpcRequest,
    state: Arc<AppState>,
    progress_tx: Option<UnboundedSender<Value>>,
) -> IpcResponse {
    dispatch_with_policy(req, state, progress_tx, crate::write_policy::current()).await
}

/// [`dispatch`] with an explicit `--writable-groups` policy (issue #742). `None` means every
/// group is writable. Production callers use [`dispatch`], which reads the process-wide policy
/// installed at startup; tests pass a policy directly so they never mutate global state.
pub async fn dispatch_with_policy(
    req: IpcRequest,
    state: Arc<AppState>,
    progress_tx: Option<UnboundedSender<Value>>,
    policy: Option<&crate::write_policy::WritableGroups>,
) -> IpcResponse {
    let cancel = state.cancel_token.clone();
    dispatch_inner(req, state, progress_tx, policy, cancel).await
}

/// [`dispatch`] with a per-request cancellation token (issue #861, ADR-0861).
///
/// The connection layer passes a child of `state.cancel_token` so process shutdown still
/// cascades, while a client disconnect cancels just this request. Only
/// `knowledge_process_chunk` and `knowledge_process_document` honour it, at their pre-commit
/// cancellation points; every other method behaves exactly as under [`dispatch`].
pub async fn dispatch_cancellable(
    req: IpcRequest,
    state: Arc<AppState>,
    progress_tx: Option<UnboundedSender<Value>>,
    cancel: tokio_util::sync::CancellationToken,
) -> IpcResponse {
    dispatch_inner(
        req,
        state,
        progress_tx,
        crate::write_policy::current(),
        cancel,
    )
    .await
}

async fn dispatch_inner(
    req: IpcRequest,
    state: Arc<AppState>,
    progress_tx: Option<UnboundedSender<Value>>,
    policy: Option<&crate::write_policy::WritableGroups>,
    cancel: tokio_util::sync::CancellationToken,
) -> IpcResponse {
    let method = req.method.clone();
    let request_id = req.id.clone();
    let start = Instant::now();

    // Top-level params the method does not read (issue #937). In default mode they ride along as
    // `warnings` on a successful result; `handle` rejects them first under `_strict`.
    let unknown_params = crate::methods::unknown_params(&method, &req.params);

    let (response, success) =
        match handle(&req, Arc::clone(&state), progress_tx, policy, cancel).await {
            Ok(result) => {
                let result =
                    crate::write_policy::annotate_implicit_default(&method, &req.params, result);
                let result = crate::methods::merge_warnings(&method, &unknown_params, result);
                (IpcResponse::ok(req.id, result), true)
            }
            Err(e) => {
                use crate::error::Error;
                // A failure shared with joined requests (#914) keeps its own structured code.
                let e = e.peeled();
                match e {
                    Error::DbUnavailable(reason) => (
                        IpcResponse::err_with_data(
                            req.id,
                            -32001,
                            "DB unavailable, recovery required",
                            json!({"reason": reason}),
                        ),
                        false,
                    ),
                    // A name-only resolution that matched several kinds (issue #615, D2/FR-006): a
                    // distinct code with the candidates as structured data, so a caller can retry
                    // with an explicit `kind` instead of parsing the message.
                    Error::AmbiguousEntity {
                        name,
                        group_id,
                        candidates,
                    } => (
                        IpcResponse::err_with_data(
                            req.id,
                            -32002,
                            e.to_string(),
                            json!({
                                "reason": "ambiguous_entity",
                                "name": name,
                                "group_id": group_id,
                                "candidates": candidates,
                            }),
                        ),
                        false,
                    ),
                    // A group's identity-bearing set changed in a way that would reinterpret existing
                    // entities (issue #616, D1). Structured so a client can name the label.
                    Error::IdentitySetChangeRefused {
                        group_id,
                        label,
                        count,
                        ..
                    } => (
                        IpcResponse::err_with_data(
                            req.id,
                            -32003,
                            e.to_string(),
                            json!({
                                "reason": "identity_set_change_refused",
                                "group_id": group_id,
                                "label": label,
                                "entity_count": count,
                            }),
                        ),
                        false,
                    ),
                    // `knowledge_move_document` refusals (issue #903): code `-32000` as before, now
                    // with every refused move's index and stable code as structured data.
                    Error::MoveRefused { refusals, .. } => (
                        IpcResponse::err_with_data(
                            req.id,
                            -32000,
                            e.to_string(),
                            json!({"reason": "move_refused", "refusals": refusals}),
                        ),
                        false,
                    ),
                    // A write refused by the daemon-wide `--writable-groups` allow-list (issue #742).
                    Error::WriteRefused {
                        reason, group_ids, ..
                    } => (
                        IpcResponse::err_with_data(
                            req.id,
                            -32004,
                            e.to_string(),
                            crate::write_policy::refusal_data(reason, group_ids, policy),
                        ),
                        false,
                    ),
                    // The request's `deadline_ms` passed before commit (issue #914, ADR-0914).
                    Error::DeadlineExceeded {
                        phase,
                        document,
                        units,
                    } => {
                        let mut data = json!({
                            "reason": "deadline_exceeded",
                            "phase": phase,
                            "committed": false,
                        });
                        if *document {
                            data["partial"] = json!(true);
                            // Issue #998: lets a client see whether a retry makes progress.
                            if let Some((done, remaining)) = units {
                                data["units_done"] = json!(done);
                                data["units_remaining"] = json!(remaining);
                            }
                        }
                        (
                            IpcResponse::err_with_data(req.id, -32006, e.to_string(), data),
                            false,
                        )
                    }
                    // Strict mode (`_strict: true`) refused unknown top-level params (issue #937).
                    Error::InvalidParams { params, .. } => (
                        IpcResponse::err_with_data(
                            req.id,
                            -32602,
                            e.to_string(),
                            json!({"reason": "unknown_params", "params": params}),
                        ),
                        false,
                    ),
                    Error::InvalidStrict { .. } => (
                        IpcResponse::err_with_data(
                            req.id,
                            -32602,
                            e.to_string(),
                            json!({"reason": "invalid_strict"}),
                        ),
                        false,
                    ),
                    _ => (IpcResponse::err(req.id, -32000, e.to_string()), false),
                }
            }
        };

    state.sink.emit(TelemetryEvent::IpcCall {
        ts_ms: now_ms(),
        method,
        request_id,
        duration_ms: start.elapsed().as_millis() as u64,
        success,
    });

    response
}

async fn handle(
    req: &IpcRequest,
    state: Arc<AppState>,
    progress_tx: Option<UnboundedSender<Value>>,
    policy: Option<&crate::write_policy::WritableGroups>,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<Value, Error> {
    // Method existence is checked before every other guard (issue #937, FR-013): a method lcg
    // does not have is `Method not found` even when the database is unavailable, so a missing
    // method cannot masquerade as a transient outage. The table is the dispatch table
    // (`methods::METHODS`; a test ties it to the `match` below).
    if crate::methods::find(&req.method).is_none() {
        return Err(Error::Ipc(format!("Method not found: {}", req.method)));
    }

    // A `_strict` that is not a JSON boolean is a client bug; refuse it rather than silently
    // running in the lenient default.
    if let Some(got) = crate::methods::invalid_strict(&req.params) {
        return Err(Error::InvalidStrict { got });
    }

    // Strict mode: refuse unknown top-level params before the degraded guard, the write-policy
    // check and any handler work, so a rejected call has no side effect. Default mode only warns
    // (see `dispatch_inner`).
    if crate::methods::is_strict(&req.params) {
        let unknown = crate::methods::unknown_params(&req.method, &req.params);
        if !unknown.is_empty() {
            return Err(Error::InvalidParams {
                method: req.method.clone(),
                params: unknown,
            });
        }
    }

    // Degraded-mode guard: reject all methods except the recovery-safe subset
    // when the DB is unavailable. See ADR-0009.
    let exempt_in_degraded = matches!(
        req.method.as_str(),
        "health_check"
            | "knowledge_status"
            // Static build information (issue #854): no DB, no lock — most useful exactly when
            // the server is degraded, so a client can learn which version it is talking to.
            | "knowledge_capabilities"
            | "knowledge_recover"
            | "knowledge_recover_full"
            | "knowledge_close"
            // WAL checkpoints (#365, FR-011): list/delete are pure filesystem operations
            // against `.checkpoints/` and must not additionally fail merely because the DB is
            // degraded. `knowledge_wal_mark_create` is deliberately excluded — it depends on
            // applied_seq, which requires an open DB.
            | "knowledge_wal_mark_list"
            | "knowledge_wal_mark_delete"
            // knowledge_strip_wal_embeddings (issue #577): touches only state.wal_root and
            // state.write_lock, never the DB — a pure filesystem transform, same rationale as
            // the wal_mark_* pair above.
            | "knowledge_strip_wal_embeddings"
    );
    if !exempt_in_degraded && state.db.load_full().is_none() {
        let reason = state
            .degraded_reason
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_else(|| "unknown".to_string());
        return Err(Error::DbUnavailable(reason));
    }

    // Per-group write allow-list (issue #742, ADR-0742): the single enforcement point for IPC,
    // standalone MCP and attached MCP. Runs before any handler work so a refused call writes
    // nothing (no embedding, extraction, DB row or WAL event).
    if let Some(policy) = policy {
        crate::write_policy::check_write_allowed(&state, req, policy).await?;
    }

    match req.method.as_str() {
        "health_check" => handle_health_check(state).await,
        "knowledge_status" => handle_knowledge_status(state, &req.params).await,
        "knowledge_capabilities" => Ok(crate::capabilities::payload()),
        "knowledge_process_chunk" => {
            handle_knowledge_process_chunk(req, state, progress_tx, cancel).await
        }
        "knowledge_process_document" => {
            handle_knowledge_process_document(req, state, progress_tx, cancel).await
        }
        "knowledge_preview_chunks" => handle_knowledge_preview_chunks(req).await,
        "knowledge_add_episode" => handle_add_episode(req, state).await,
        "knowledge_find_entities" => handle_find_entities(req, state).await,
        "knowledge_resolve_entity" => handle_resolve_entity(req, state).await,
        "knowledge_find_relationships" => handle_find_relationships(req, state).await,
        "knowledge_get_episodes" => handle_get_episodes(req, state).await,
        "knowledge_lint" => handle_lint(req, state).await,
        "knowledge_delete_episode" => handle_delete_episode(req, state).await,
        "knowledge_get_nodes_by_group" => handle_get_nodes_by_group(req, state).await,
        "knowledge_get_edges_by_group" => handle_get_edges_by_group(req, state).await,
        "knowledge_get_edges_by_uuids" => handle_get_edges_by_uuids(req, state).await,
        "knowledge_get_correction_changes" => handle_get_correction_changes(req, state).await,
        "knowledge_get_affected_work" => handle_get_affected_work(req, state).await,
        "knowledge_query_cypher" => handle_query_cypher(req, state).await,
        "knowledge_build_indices" => handle_build_indices(state).await,
        "knowledge_delete_by_source" => handle_delete_by_source(req, state).await,
        "knowledge_delete_chunk_episode" => handle_delete_chunk_episode(req, state).await,
        "knowledge_mark_chunk_removed" => handle_mark_chunk_removed(req, state).await,
        "knowledge_supersede_document" => handle_supersede_document(req, state).await,
        "knowledge_retire_document" => handle_retire_document(req, state).await,
        "knowledge_stamp_origin" => handle_stamp_origin(req, state).await,
        "knowledge_move_document" => handle_move_document(req, state).await,
        "knowledge_delete_by_group" => handle_delete_by_group(req, state).await,
        "knowledge_reload_ontology" => handle_reload_ontology(req, state).await,
        "knowledge_clear_all" => handle_clear_all(req, state).await,
        "knowledge_dump_wal" => handle_dump_wal(req, state).await,
        "knowledge_prepare_checkpoint" => handle_prepare_checkpoint(state).await,
        "knowledge_strip_wal_embeddings" => handle_strip_wal_embeddings(req, state).await,
        "knowledge_wal_mark_create" => handle_wal_mark_create(req, state).await,
        "knowledge_wal_mark_list" => handle_wal_mark_list(req, state).await,
        "knowledge_wal_mark_delete" => handle_wal_mark_delete(req, state).await,
        "knowledge_rebuild_from_wal" => handle_rebuild_from_wal(req, state, progress_tx).await,
        "knowledge_rebuild_status" => handle_rebuild_status(req, state).await,
        "knowledge_recover" => handle_knowledge_recover(req, state).await,
        "knowledge_recover_full" => handle_knowledge_recover_full(req, state).await,
        "knowledge_close" => Ok(json!({"status": "closed"})),
        "knowledge_search_passages" => handle_search_passages(req, state).await,
        "knowledge_list_entities" => handle_list_entities(req, state).await,
        "knowledge_list_relationships" => handle_list_relationships(req, state).await,
        "knowledge_get_entity_neighbors" => handle_get_entity_neighbors(req, state).await,
        "knowledge_get_ontology" => handle_get_ontology(req, state).await,
        "knowledge_walk" => handle_walk(req, state).await,
        "knowledge_get_entities_by_source" => handle_get_entities_by_source(req, state).await,
        "knowledge_validate_corrections" => handle_validate_corrections(state).await,
        "knowledge_apply_corrections" => handle_apply_corrections(req, state).await,
        "knowledge_merge_entities" => handle_merge_entities(req, state).await,
        "knowledge_add_cross_group_edge" => handle_add_cross_group_edge(req, state).await,
        "knowledge_rebind_pointers" => handle_rebind_pointers(req, state).await,
        "knowledge_assert_entity" => handle_assert_entity(req, state).await,
        "knowledge_assert_relationship" => handle_assert_relationship(req, state).await,
        "knowledge_reprocess_entity_types" => {
            handle_reprocess_entity_types(req, state, progress_tx).await
        }
        "knowledge_canonicalize_relations" => {
            handle_canonicalize_relations(req, state, progress_tx).await
        }
        "knowledge_backfill_relation_types" => {
            handle_backfill_relation_types(req, state, progress_tx).await
        }
        "knowledge_reembed_missing" => handle_reembed_missing(req, state, progress_tx).await,
        "knowledge_backfill_summary_embeddings" => {
            handle_backfill_summary_embeddings(req, state, progress_tx).await
        }
        "knowledge_reprocess_relation_types" => {
            handle_reprocess_relation_types(req, state, progress_tx).await
        }
        _ => Err(Error::Ipc(format!("Method not found: {}", req.method))),
    }
}

/// `knowledge_add_episode`'s `reference_time` is optional. When it is missing or blank it means
/// "now", as it already does for `knowledge_process_chunk`. Before this, a missing value reached
/// the TIMESTAMP column as `""` and the call failed with a conversion error. A supplied value is
/// passed through unchanged; validating it is lbug's job, as before.
fn reference_time_or_now(p: &Value) -> String {
    match p["reference_time"].as_str() {
        Some(s) if !s.trim().is_empty() => s.to_string(),
        _ => chrono::Utc::now().to_rfc3339(),
    }
}

async fn handle_add_episode(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let p = &req.params;
    let name = p["name"].as_str().unwrap_or("").to_string();
    let body = p["episode_body"].as_str().unwrap_or("").to_string();
    let source = p["source"].as_str().unwrap_or("text").to_string();
    let source_desc = p["source_description"].as_str().unwrap_or("").to_string();
    let ref_time = reference_time_or_now(p);
    let group_id = p["group_id"]
        .as_str()
        .unwrap_or(DEFAULT_GROUP_ID)
        .to_string();
    let attributes = attributes_param_to_string(&p["attributes"]);
    let doc_id = optional_doc_id_param(&p["doc_id"])?;
    // Validated before anything runs: an invalid origin writes no episode and no WAL entry (FR-001).
    let origin = crate::origin::parse_origin_param(p)?;

    let source_type = SourceType::from_str_lossy(&source);
    let result = episode::add_episode_with_opts(
        state,
        &name,
        &body,
        &source,
        &source_desc,
        &ref_time,
        &group_id,
        source_type,
        None,
        &attributes,
        episode::EpisodeOpts {
            doc_id,
            origin,
            ..Default::default()
        },
    )
    .await?;

    Ok(json!({ "episode_uuid": result.episode_uuid }))
}

/// Builds the `busy` health payload (issue #628) without touching the DB or awaiting anything.
///
/// If a rebuild job is `Running`, reports `activity: "rebuilding"` with that job's `job_id` and
/// `progress` (earliest `start_time` wins, `job_id` breaks ties). Otherwise — no running job, or
/// the `rebuild_jobs` mutex is contended or poisoned — reports `activity: "writing"` with no
/// progress. `try_lock` keeps this non-blocking (FR-008).
fn busy_health_payload(state: &AppState) -> Value {
    if let Ok(jobs) = state.rebuild_jobs.try_lock() {
        let running = jobs
            .values()
            .filter(|j| j.status == JobStatus::Running)
            .min_by(|a, b| {
                a.start_time
                    .cmp(&b.start_time)
                    .then_with(|| a.job_id.cmp(&b.job_id))
            });
        if let Some(job) = running {
            return crate::capabilities::with_version_fields(json!({
                "ok": true,
                "healthy": false,
                "state": "busy",
                "ready_for_reads": true,
                "activity": "rebuilding",
                "job_id": job.job_id,
                "progress": {
                    "mutations_replayed": job.mutations_replayed,
                    "wal_files_processed": job.wal_files_processed,
                    "wal_files_total": job.wal_files_total,
                    "elapsed_seconds": job.elapsed_seconds(),
                },
            }));
        }
    }
    crate::capabilities::with_version_fields(json!({
        "ok": true,
        "healthy": false,
        "state": "busy",
        "ready_for_reads": true,
        "activity": "writing",
    }))
}

/// Liveness/readiness probe. Never waits on the write lock (issue #628).
///
/// Three fields carry three distinct facts (ADR-0855): `ok` is liveness, `healthy` is
/// "idle and ready for writes", and `ready_for_reads` is "the database is loaded, so reads are
/// served now" (true even while `busy`; it is not a promise that every read succeeds).
///
/// - DB not loaded: `{ok:false, healthy:false, state:"degraded", ready_for_reads:false, reason}`.
/// - Write lock free: probes the DB, `{ok:true, healthy:true, state:"healthy", ready_for_reads:true}`.
/// - Write lock held or a write pending:
///   `{ok:true, healthy:false, state:"busy", ready_for_reads:true, activity, ..}`
///   (alive, reads served, not ready for writes), answered without connecting to the DB;
///   `ready_for_reads` follows from the DB being loaded, not from a probe.
async fn handle_health_check(state: Arc<AppState>) -> Result<Value, Error> {
    let providers = providers_payload(&state);
    let mut result = handle_health_check_inner(state).await?;
    // Cassette replay only (issue #1006): misses by call type, which replay otherwise swallows.
    let cassette_misses = crate::cassette::active_miss_counts();
    if let Some(obj) = result.as_object_mut() {
        if let Some(m) = cassette_misses {
            obj.insert("cassette_misses".to_string(), json!(m));
        }
        obj.insert("providers".to_string(), providers);
    }
    Ok(result)
}

/// Additive `providers` object (#851) reported by `health_check` and `knowledge_status`:
/// `{"embedder": "test"|"real", "extractor": "test"|"real"|"none"}`. `"test"` means the built-in
/// deterministic provider selected by `--embedder test` / `--extractor test`; `"none"` means no
/// extractor is configured.
pub fn providers_payload(state: &AppState) -> Value {
    let embedder = if state.embedder.is_test_provider() {
        "test"
    } else {
        "real"
    };
    let extractor = if state.extractor.is_test_provider() {
        "test"
    } else if state.extractor.is_configured() {
        "real"
    } else {
        "none"
    };
    json!({"embedder": embedder, "extractor": extractor})
}

async fn handle_health_check_inner(state: Arc<AppState>) -> Result<Value, Error> {
    let db_opt = state.db.load_full();
    match db_opt {
        None => {
            let reason = state
                .degraded_reason
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(|| "unknown".to_string());
            Ok(crate::capabilities::with_version_fields(json!({
                "ok": false,
                "healthy": false,
                "state": "degraded",
                "ready_for_reads": false,
                "reason": reason,
            })))
        }
        Some(db) => {
            let Ok(_guard) = state.write_lock.try_read() else {
                return Ok(busy_health_payload(&state));
            };
            tokio::task::spawn_blocking(move || {
                let conn = db.connect().map_err(|e| Error::Ipc(format!("db: {e}")))?;
                conn.probe().map_err(|e| Error::Ipc(format!("db: {e}")))
            })
            .await??;
            drop(_guard);
            Ok(crate::capabilities::with_version_fields(json!({
                "ok": true,
                "healthy": true,
                "state": "healthy",
                "ready_for_reads": true,
            })))
        }
    }
}

/// Aggregated counts + WAL metadata gathered inside one blocking task, for the healthy
/// (graph queryable) case.
/// One group's `(group_id, applied_seq, max_seq, generation, embedding_model, embedding_dim)` in
/// `knowledge_status`'s `wal_groups` breakdown (issue #378 FR-007; generation added by issue
/// #387; embedding_model/embedding_dim added by issue #440 FR-007).
/// The trailing elements are the recorded document prefix (#790) and the group's zero-vector row
/// counts (#808).
type WalGroupPosition = (
    String,
    Option<u64>,
    Option<u64>,
    Option<String>,
    Option<String>,
    Option<i64>,
    // Recorded document prefix (issue #790); `None` = pre-#790 row, read as the empty prefix.
    Option<String>,
    // Rows stored with a fallback zero vector because the embedder failed (issue #808).
    crate::zero_vector_record::ZeroVectorCounts,
);

struct StatusFields {
    entity_count: u64,
    episode_count: u64,
    edge_count: u64,
    legacy_edge_count: u64,
    wal_exists: bool,
    wal_file_count: u64,
    wal_byte_size: u64,
    wal_applied_seq: Option<u64>,
    wal_max_seq: Option<u64>,
    /// The default group's current on-disk generation (issue #387) — the source-side value, not
    /// lcg's DB-recorded consumer-side position, mirroring `wal_max_seq`'s "what's actually on
    /// disk right now" role. `None` for a pre-#387 stream that has never had one recorded.
    wal_generation: Option<String>,
    /// The embedding model identity under which the default group's currently-applied vectors
    /// were computed (issue #440, FR-007) — `None` when no position has been recorded, or it
    /// predates this feature, or was recorded with recompute disabled.
    wal_embedding_model: Option<String>,
    wal_embedding_dim: Option<i64>,
    /// Recorded document prefix for the default group (issue #790, FR-008).
    wal_embedding_doc_prefix: Option<String>,
    /// Per-group `(group_id, applied_seq, max_seq, generation, embedding_model, embedding_dim)`
    /// for every group that has a WAL directory (issue #378 FR-007; generation added by issue
    /// #387; embedding_model/embedding_dim added by issue #440 FR-007) — additive to the flat
    /// `wal_applied_seq`/`wal_max_seq`/`wal_generation`/`wal_embedding_model`/`wal_embedding_dim`
    /// fields above, which stay pinned to the default group.
    wal_group_positions: Vec<WalGroupPosition>,
    last_index_time: Option<String>,
    index_created_at: Option<String>,
    name_index_trusted: bool,
    name_index_fallback_scans: u64,
    cross_group_pointers: PointerStateCounts,
}

/// Outcome of the status-gathering blocking task: either the graph is open and every
/// table-touching query succeeded, or a core table (e.g. `Entity`) is missing and the graph is
/// open-but-not-queryable — a second degraded state distinct from ADR-0009's "DB never opened"
/// (see ADR-0325). WAL metadata and the in-memory name-index counters don't depend on the
/// broken table, so both outcomes carry them.
enum StatusOutcome {
    Queryable(StatusFields),
    NotQueryable {
        reason: String,
        wal_exists: bool,
        wal_file_count: u64,
        wal_byte_size: u64,
        wal_applied_seq: Option<u64>,
        wal_max_seq: Option<u64>,
        wal_generation: Option<String>,
        wal_embedding_model: Option<String>,
        wal_embedding_dim: Option<i64>,
        wal_embedding_doc_prefix: Option<String>,
        wal_group_positions: Vec<WalGroupPosition>,
        name_index_trusted: bool,
        name_index_fallback_scans: u64,
    },
}

/// `knowledge_status` wrapper: adds the additive top-level `providers` (#851) and
/// `search_min_score_default` (issue
/// #812) to every response shape (degraded, queryable, not-queryable) in one place.
async fn handle_knowledge_status(state: Arc<AppState>, params: &Value) -> Result<Value, Error> {
    // Opt-in (issue #884): only a literal JSON `true` turns the breakdown on; absent or any
    // other value keeps the pre-existing behaviour and runs no extra query.
    let want_breakdown = params.get("include_episode_breakdown") == Some(&Value::Bool(true));
    let providers = providers_payload(&state);
    let mut result = handle_knowledge_status_inner(Arc::clone(&state)).await?;
    if want_breakdown {
        let queryable = result.get("queryable") == Some(&Value::Bool(true));
        match episode_breakdown(&state, queryable).await {
            Ok(b) => {
                result["episode_breakdown"] = b;
            }
            Err(reason) => {
                result["episode_breakdown"] = Value::Null;
                result["episode_breakdown_unavailable"] = json!(reason);
            }
        }
    }
    if let Some(obj) = result.as_object_mut() {
        obj.insert("providers".to_string(), providers);
        obj.insert(
            "search_min_score_default".to_string(),
            serde_json::json!(crate::search_config::default_min_score()),
        );
    }
    Ok(result)
}

/// The opt-in `episode_breakdown` block (issue #884, ADR-0884). `Err(reason)` means unavailable
/// (degraded, not queryable, or a scan error); it never fails the surrounding status call
/// (FR-011). Runs in its own read-locked pass so episodes, `MENTIONS` and edges are consistent
/// with each other; writers are blocked while it runs, which is why it is opt-in.
async fn episode_breakdown(state: &Arc<AppState>, queryable: bool) -> Result<Value, String> {
    if !queryable {
        return Err("database not queryable".to_string());
    }
    let db = state
        .db
        .load_full()
        .ok_or_else(|| "database not open".to_string())?;
    let _guard = state.write_lock.read().await;
    // Taken after the lock is held so `as_of_us` is the instant the scan actually evaluates
    // liveness at, not an earlier one a slow writer made stale.
    let now_us = chrono::Utc::now().timestamp_micros();
    tokio::task::spawn_blocking(move || {
        let conn = db.connect()?;
        crate::status_breakdown::compute(&conn, now_us).map(|b| b.to_json())
    })
    .await
    .map_err(|e| format!("breakdown task failed: {e}"))?
    .map_err(|e| format!("breakdown scan failed: {e}"))
}

async fn handle_knowledge_status_inner(state: Arc<AppState>) -> Result<Value, Error> {
    // Workspace-wide ontology/drift (unchanged since #446/ADR-0446 Decision 3, FR-008/FR-004).
    let ontology_summary = {
        let drift = state
            .ontology_drift
            .lock()
            .map(|g| (g.drifted, g.drift_summary.clone()))
            .unwrap_or((false, None));
        let (drifted, drift_summary) = drift;
        match &state.ontology {
            Some(o) => json!({
                "present": true,
                "loaded": true,
                "mode": o.mode.to_string(),
                "entity_type_count": o.entity_types.len(),
                "relation_type_count": o.relation_types.len(),
                "drifted": drifted,
                "drift_summary": drift_summary,
            }),
            None => json!({
                "present": false,
                "loaded": false,
                "mode": null,
                "entity_type_count": 0,
                "relation_type_count": 0,
                "drifted": drifted,
                "drift_summary": drift_summary,
            }),
        }
    };

    // Per-group drift breakdown (issue #451, FR-002a): purely from the in-memory
    // `group_ontologies` cache, populated lazily by `resolve_ontology` (FR-007) — never a disk
    // scan, unlike `wal_group_positions` below, so a group this process hasn't resolved yet is
    // simply absent from the array rather than falsely reported as "not drifted" (User Story 4,
    // Scenario 2).
    let group_ontology_drift = group_ontology_drift_json(&state.all_group_drift_statuses());

    let db_opt = state.db.load_full();
    if db_opt.is_none() {
        let reason = state
            .degraded_reason
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_else(|| "unknown".to_string());
        // Only advertise rebuild_from_workspace_wal when a WAL root is actually configured;
        // otherwise clients would offer an option that always fails immediately.
        //
        // #499: no strategy is offered when the reason is "embedder unreachable at startup" —
        // every knowledge_recover strategy needs a committed embedding dimension, which was
        // never probed in this state (see handle_knowledge_recover's own guard). The only path
        // out is restarting the process once the embedder is reachable.
        let recovery_available: Vec<&str> = if reason == EMBEDDER_UNREACHABLE_DEGRADED_REASON {
            vec![]
        } else {
            let mut v = vec!["drop_lbug_wal"];
            if state.wal_root.is_some() {
                v.push("rebuild_from_workspace_wal");
            }
            v
        };
        return Ok(json!({
            "running": true,
            "degraded": true,
            "reason": reason,
            "context_graph_initialized": false,
            "connected": false,
            "queryable": false,
            "initializing": false,
            "recovery_available": recovery_available,
            "dedup_mode": state.dedup.mode().as_str(),
            "ontology": ontology_summary,
            "group_ontology_drift": group_ontology_drift,
            "group_identity_refusals": state
                .all_group_identity_refusals()
                .into_iter()
                .map(|(group_id, message)| json!({"group_id": group_id, "message": message}))
                .collect::<Vec<_>>(),
            "indices_built": state.indices_built.load(Ordering::Acquire),
            "name_index_trusted": null,
            "name_index_fallback_scans": null,
            "fts_repair_count": null,
            "fts_last_repair_unix_ms": null,
            "cross_group_pointers": null,
        }));
    }
    let db = db_opt.unwrap();
    let db_path = state.db_path.clone();
    let embedding_model = state.embedding_model.clone();
    let embedding_dim = state.embedder.dim();
    // Instructions in effect (issue #790, FR-017) and the running document prefix, the one half
    // of the instructions that is part of the embedding identity.
    let instructions = state.embedder.instructions();
    let running_doc_prefix = instructions.document_prefix.clone();
    let wal_root = state.wal_root.clone();
    // The flat wal.* fields stay pinned to the default group's own WAL directory (issue #378
    // FR-007), never the root itself — an existing consumer (e.g. orac) that only reads these
    // flat fields must see exactly the default group's position, unchanged from a pre-378
    // single-group instance.
    let default_group_dir = wal_root
        .as_deref()
        .map(|root| crate::wal_group::group_wal_dir(root, DEFAULT_GROUP_ID))
        .transpose()?;

    // Phase 0 (write lock): backfill every group's applied_seq that isn't known yet, before the
    // read-locked status computation below reads it (issue #378 Review finding). Every other
    // write in this codebase goes through the exclusive write_lock; backfill_applied_seq_if_absent
    // can issue a real MERGE...SET (set_wal_position) once per group, the first time that group is
    // ever queried, so it must not run under a shared read lock — otherwise two concurrent
    // knowledge_status calls racing to backfill the same not-yet-backfilled group could issue
    // concurrent write transactions against the single-writer embedded DB with no serialization.
    // Held only for this narrow pass, not the whole handler, so status calls after the first one
    // per group (the common case — backfill_applied_seq_if_absent's own early-return makes every
    // later call a pure read) still mostly see read-lock-only contention below.
    {
        let db_c = Arc::clone(&db);
        let wal_root_c = wal_root.clone();
        let _write_guard = state.write_lock.write().await;
        tokio::task::spawn_blocking(move || {
            let conn = db_c.connect()?;
            if let Some(root) = wal_root_c.as_deref() {
                for (gid, dir) in crate::wal_group::list_group_wal_dirs(root).unwrap_or_default() {
                    let _ = crate::recovery::backfill_applied_seq_if_absent(&conn, &gid, &dir);
                }
            }
            Ok::<(), crate::error::Error>(())
        })
        .await??;
    }

    let _guard = state.write_lock.read().await;
    // Snapshot both repair fields as one pair while the read guard is held: repairs run under
    // the write lock, so none can interleave (issue #649).
    let fts_repair = db.fts_repair_snapshot();
    let outcome =
        tokio::task::spawn_blocking(move || -> Result<StatusOutcome, crate::error::Error> {
            let conn = db.connect()?;
            let (wal_exists, wal_file_count, wal_byte_size) =
                scan_wal_dir(default_group_dir.as_deref());
            // Read fresh on every call, never cached on AppState (FR-001, SC-001: must prove
            // persistence across restart, not memoisation). Each is best-effort: a read failure
            // (e.g. the WalPosition table or WAL dir is transiently unreadable) degrades to
            // `null`, the same "unknown position" value a genuine backfill failure reports —
            // never fatal to the rest of the status response. If the default group has no WAL
            // directory at all (e.g. a pure replica that only ever hydrated other groups), both
            // stay `null` — a documented signal of "no default group", not an error.
            let default_group_position =
                conn.get_wal_position(DEFAULT_GROUP_ID).unwrap_or_default();
            let wal_applied_seq = default_group_position.applied_seq;
            // issue #440 FR-007: the embedding identity under which the default group's
            // currently-applied vectors were computed — read from the same WalPosition row as
            // wal_applied_seq/generation, not a separate query.
            let wal_embedding_model = default_group_position.embedding_model;
            let wal_embedding_dim = default_group_position.embedding_dim;
            let wal_embedding_doc_prefix = default_group_position.embedding_doc_prefix;
            let wal_max_seq = default_group_dir
                .as_deref()
                .and_then(|d| crate::wal::wal_max_seq(d).unwrap_or(None));
            // On-disk (source-side) generation for the default group (issue #387) — mirrors
            // wal_max_seq's role: what's actually on disk right now, read from the same sidecar
            // file `wal_max_seq` reads its manifest from, no extra directory scan.
            let wal_generation = default_group_dir
                .as_deref()
                .and_then(crate::wal_generation::read_generation);
            // Per-group breakdown (FR-007): every group that currently has a WAL directory.
            // Backfilling already happened above under the write lock (Phase 0) — this is a pure
            // read of whatever that pass established, never a write, so it's safe under the
            // shared read lock this closure runs under.
            // One grouped count over the (normally empty) zero-vector record for every group at
            // once (issue #808): counts only, never a list, inside this already read-locked
            // closure — no extra lock. Best-effort like the other reads here: a failure degrades
            // to "none recorded" rather than failing the whole status response.
            let mut zero_vector_counts = conn.zero_vector_counts_all().unwrap_or_default();
            let wal_group_positions: Vec<WalGroupPosition> = wal_root
                .as_deref()
                .and_then(|root| crate::wal_group::list_group_wal_dirs(root).ok())
                .unwrap_or_default()
                .into_iter()
                .map(|(gid, dir)| {
                    let gid_for_counts = gid.clone();
                    let position = conn.get_wal_position(&gid).unwrap_or_default();
                    let max = crate::wal::wal_max_seq(&dir).unwrap_or(None);
                    let generation = crate::wal_generation::read_generation(&dir);
                    (
                        gid,
                        position.applied_seq,
                        max,
                        generation,
                        position.embedding_model,
                        position.embedding_dim,
                        position.embedding_doc_prefix,
                        zero_vector_counts
                            .remove(&gid_for_counts)
                            .unwrap_or_default(),
                    )
                })
                .collect();
            let name_index_trusted = conn.lookup_key_migrated();
            let name_index_fallback_scans = conn.lookup_key_fallback_scan_count();

            // Only the table-touching queries below can hit "table does not exist" (FR-001); the
            // WAL scan and name-index counters above are in-memory/filesystem and always succeed.
            let table_result: Result<_, crate::error::Error> = (|| {
                let entity_count = conn.count_nodes("Entity")?;
                let episode_count = conn.count_nodes("Episodic")?;
                let edge_count = conn.count_relates_to_edges()?;
                let last_index_time = conn.get_latest_episode_time()?;
                let index_created_at = conn.get_earliest_episode_time()?;
                let cross_group_pointers = conn.count_cross_group_pointers()?;
                let legacy_edge_count = conn.count_legacy_edges(None)?;
                Ok((
                    entity_count,
                    episode_count,
                    edge_count,
                    last_index_time,
                    index_created_at,
                    cross_group_pointers,
                    legacy_edge_count,
                ))
            })();

            match table_result {
                Ok((
                    entity_count,
                    episode_count,
                    edge_count,
                    last_index_time,
                    index_created_at,
                    cross_group_pointers,
                    legacy_edge_count,
                )) => Ok(StatusOutcome::Queryable(StatusFields {
                    legacy_edge_count,
                    entity_count,
                    episode_count,
                    edge_count,
                    wal_exists,
                    wal_file_count,
                    wal_byte_size,
                    wal_applied_seq,
                    wal_max_seq,
                    wal_generation,
                    wal_embedding_model,
                    wal_embedding_dim,
                    wal_embedding_doc_prefix,
                    wal_group_positions,
                    last_index_time,
                    index_created_at,
                    name_index_trusted,
                    name_index_fallback_scans,
                    cross_group_pointers,
                })),
                // A missing core table means the graph is open but not queryable — degrade to a
                // status response (FR-001) rather than propagating (see ADR-0325). Any other error
                // (a genuinely different query failure) still propagates via `?` below (FR-006).
                Err(e) if is_missing_table_error(&e) => Ok(StatusOutcome::NotQueryable {
                    reason: e.to_string(),
                    wal_exists,
                    wal_file_count,
                    wal_byte_size,
                    wal_applied_seq,
                    wal_max_seq,
                    wal_generation,
                    wal_embedding_model,
                    wal_embedding_dim,
                    wal_embedding_doc_prefix,
                    wal_group_positions,
                    name_index_trusted,
                    name_index_fallback_scans,
                }),
                Err(e) => Err(e),
            }
        })
        .await??;
    drop(_guard);

    // startup sequence (Db::open → init_schema → bind socket) completes before any request
    // can arrive, so these lifecycle values are always true/true/false at handler time
    let mut result = match outcome {
        StatusOutcome::Queryable(fields) => {
            let mut result = json!({
                "database_path": db_path,
                "embedding_model": embedding_model,
                "embedding_dim": embedding_dim,
                // issue #790, FR-017: the instruction profile in effect, who applies it
                // (`none` | `lcg` | `embedder`) and the effective per-role prefixes. Only the
                // document prefix is part of embedding identity (`wal.embedding_doc_prefix`).
                "embedding_instructions": embedding_instructions_json(&instructions),
                "entity_count": fields.entity_count,
                "relationship_count": fields.edge_count,
                // Issue #705, FR-007: edges with no producing episode and no warrant marker —
                // written before belief time existed, so they cannot be soundly backfilled
                // (endpoint co-occurrence is not provenance, #404). Believed, but reported.
                "legacy_edge_count": fields.legacy_edge_count,
                "episode_count": fields.episode_count,
                "last_index_time": fields.last_index_time,
                "context_graph_initialized": true,
                "connected": true,
                "queryable": true,
                "initializing": false,
                "wal": {
                    "exists": fields.wal_exists,
                    "file_count": fields.wal_file_count,
                    "byte_size": fields.wal_byte_size,
                    // issue #353: null = unknown (backfill failed — full rebuild required),
                    // 0 = nothing applied, integer = known applied position. See
                    // docs/operations.md for the consumer comparison and the JS `null < 5`
                    // footgun (null coerces to true in JS numeric comparisons, unlike Rust
                    // and Python where it breaks arithmetic).
                    "applied_seq": fields.wal_applied_seq,
                    "max_seq": fields.wal_max_seq,
                    // issue #387: the default group's current on-disk (source-side) generation —
                    // null for a pre-#387 stream that has never had one recorded (Story 5).
                    // Compared for equality only; never ordered or interpreted.
                    "generation": fields.wal_generation,
                    // issue #414 FR-001: distinguishes "no stream yet" from "stream exists but
                    // its generation is unknown" — both previously collapsed to `generation: null`
                    // above with no way to tell them apart.
                    "generation_status": wal_generation_status(fields.wal_max_seq, fields.wal_generation.as_deref()),
                    // issue #456 FR-001: distinguishes "empty because there's nothing" from
                    // "empty because it hasn't been replayed" — both previously required a
                    // caller to compare applied_seq/max_seq itself.
                    "hydration_status": wal_hydration_status(fields.wal_applied_seq, fields.wal_max_seq),
                    // issue #440 FR-007/FR-008: the embedding identity under which the default
                    // group's currently-applied vectors were computed, compared against the
                    // running embedder's identity — independent of whether a replay happened in
                    // this session (FR-007's "at query time (including startup)").
                    "embedding_model": fields.wal_embedding_model,
                    "embedding_dim": fields.wal_embedding_dim,
                    "embedding_doc_prefix": fields.wal_embedding_doc_prefix,
                    "embedding_model_status": embedding_model_status(
                        fields.wal_applied_seq,
                        fields.wal_embedding_model.as_deref().zip(fields.wal_embedding_dim),
                        fields.wal_embedding_doc_prefix.as_deref(),
                        (&embedding_model, embedding_dim as i64, &running_doc_prefix),
                    ),
                },
                // Additive per-group breakdown (issue #378 FR-007): a map keyed by group_id,
                // each shaped like the flat "wal" object above. The flat fields above remain
                // pinned to the default group specifically, so an existing consumer that only
                // reads them (e.g. orac) requires no change.
                "wal_groups": wal_group_positions_json(&fields.wal_group_positions, (&embedding_model, embedding_dim as i64, &running_doc_prefix)),
                "indices_built": state.indices_built.load(Ordering::Acquire),
                "name_index_trusted": fields.name_index_trusted,
                "name_index_fallback_scans": fields.name_index_fallback_scans,
                "fts_repair_count": fts_repair.0,
                "fts_last_repair_unix_ms": fts_repair.1,
                "cross_group_pointers": {
                    "bound": fields.cross_group_pointers.bound,
                    "unbound": fields.cross_group_pointers.unbound,
                    "ambiguous": fields.cross_group_pointers.ambiguous,
                },
            });
            if let Some(t) = fields.index_created_at {
                result["index_created_at"] = json!(t);
            }
            result
        }
        StatusOutcome::NotQueryable {
            reason,
            wal_exists,
            wal_file_count,
            wal_byte_size,
            wal_applied_seq,
            wal_max_seq,
            wal_generation,
            wal_embedding_model,
            wal_embedding_dim,
            wal_embedding_doc_prefix,
            wal_group_positions,
            name_index_trusted,
            name_index_fallback_scans,
        } => json!({
            "database_path": db_path,
            "embedding_model": embedding_model,
            "embedding_dim": embedding_dim,
            "embedding_instructions": embedding_instructions_json(&instructions),
            // Counts are null, not 0, so a broken graph can never be mistaken for an empty one
            // (FR-003) — a genuinely empty graph reports 0 via the Queryable branch above.
            "entity_count": null,
            "relationship_count": null,
            "episode_count": null,
            "last_index_time": null,
            // Present as null (not omitted) so a caller reading this specific field doesn't see
            // it silently disappear the moment the table breaks. This does not make the key's
            // presence uniform across all three status states in general: the Queryable branch
            // above only sets it when a value exists (an empty graph omits it, matching
            // pre-existing behavior — see `test_knowledge_status_empty_db`), and the DB-not-open
            // branch (ADR-0009) omits it too. A caller must still treat the key as optional.
            "index_created_at": null,
            "context_graph_initialized": true,
            "connected": true,
            "queryable": false,
            "reason": reason,
            "initializing": false,
            "wal": {
                "exists": wal_exists,
                "file_count": wal_file_count,
                "byte_size": wal_byte_size,
                "applied_seq": wal_applied_seq,
                "max_seq": wal_max_seq,
                "generation": wal_generation,
                "generation_status": wal_generation_status(wal_max_seq, wal_generation.as_deref()),
                "hydration_status": wal_hydration_status(wal_applied_seq, wal_max_seq),
                "embedding_model": wal_embedding_model,
                "embedding_dim": wal_embedding_dim,
                "embedding_doc_prefix": wal_embedding_doc_prefix,
                "embedding_model_status": embedding_model_status(
                    wal_applied_seq,
                    wal_embedding_model.as_deref().zip(wal_embedding_dim),
                    wal_embedding_doc_prefix.as_deref(),
                    (&embedding_model, embedding_dim as i64, &running_doc_prefix),
                ),
            },
            "wal_groups": wal_group_positions_json(&wal_group_positions, (&embedding_model, embedding_dim as i64, &running_doc_prefix)),
            // Forced false rather than reading the live atomic (FR-002): if the core table is
            // missing, any index built against it is meaningless, regardless of whether a
            // `knowledge_build_indices` call has run since the table broke to store `false`
            // itself. Reading the atomic here would let a stale `true` from before the table
            // went missing leak into a `queryable:false` response — the same class of staleness
            // bug #297 fixed for a different code path.
            "indices_built": false,
            "name_index_trusted": name_index_trusted,
            "name_index_fallback_scans": name_index_fallback_scans,
            "fts_repair_count": fts_repair.0,
            "fts_last_repair_unix_ms": fts_repair.1,
            "cross_group_pointers": {
                "bound": null,
                "unbound": null,
                "ambiguous": null,
            },
        }),
    };
    // Issue #667: with a WAL root configured the flat `wal` block describes only the default
    // group's own stream, so it reads `exists: false` when that group has no directory even while
    // `wal_groups` shows other groups hydrated. Label it (additively — every existing key is
    // untouched, ADR-0378) rather than omit it. With no WAL root the block is unchanged.
    if state.wal_root.is_some() {
        if let Some(wal) = result["wal"].as_object_mut() {
            wal.insert("scope".to_string(), json!("default_group"));
            wal.insert("default_group".to_string(), json!(DEFAULT_GROUP_ID));
            wal.insert("see".to_string(), json!("wal_groups"));
        }
    }
    result["ontology"] = ontology_summary;
    result["group_ontology_drift"] = group_ontology_drift;
    // Per-group identity-bearing-set refusals (issue #616, D1): only groups whose ontology
    // change was refused appear; absent means no refusal (or not yet resolved this process).
    result["group_identity_refusals"] = Value::Array(
        state
            .all_group_identity_refusals()
            .into_iter()
            .map(|(group_id, message)| json!({"group_id": group_id, "message": message}))
            .collect(),
    );
    // Extraction-time dedup mode (#652): "veto-only" or "llm-verified". Set once here so every
    // non-degraded branch above (Queryable and NotQueryable) carries it.
    result["dedup_mode"] = json!(state.dedup.mode().as_str());
    Ok(result)
}

/// Renders `handle_knowledge_status`'s per-group drift breakdown (issue #451, FR-002a) into a
/// JSON array of `{group_id, drifted, drift_summary}` — one entry per group this process has
/// resolved an ontology for (see `AppState::all_group_drift_statuses`). A group never resolved
/// this process is simply absent, not present with `drifted: false`.
fn group_ontology_drift_json(statuses: &[(String, GroupDriftStatus)]) -> Value {
    Value::Array(
        statuses
            .iter()
            .map(|(group_id, status)| {
                json!({
                    "group_id": group_id,
                    "drifted": status.drifted,
                    "drift_summary": status.drift_summary,
                })
            })
            .collect(),
    )
}

/// Classifies a group's generation reporting into the three states FR-001 requires be
/// distinguishable (issue #414): a stream that was never hydrated (no `*.jsonl` content and no
/// generation record) is `"not_applicable"`, a stream with content but no readable generation
/// record — the reproduction's case, and the state of any stream whose publish step dropped the
/// dot-namespace — is `"unknown"`, and a stream with a recorded generation is `"known"`
/// regardless of whether it has any content yet (a freshly-minted, still-empty stream is
/// `"known"`, not `"not_applicable"`).
///
/// Pure classification of values `handle_knowledge_status` already reads (`wal_max_seq`,
/// `wal_generation::read_generation`) — no new filesystem I/O.
fn wal_generation_status(max_seq: Option<u64>, generation: Option<&str>) -> &'static str {
    match (max_seq, generation) {
        (_, Some(_)) => "known",
        (None, None) => "not_applicable",
        (Some(_), None) => "unknown",
    }
}

/// Classifies a group's hydration state (issue #456 FR-001) by comparing the DB-derived
/// `applied_seq` against the WAL-derived `max_seq` — the same two values `knowledge_status`
/// already reads, never previously compared. `"not_applicable"` when the group has no WAL
/// content at all (`max_seq` zero or absent — a group with no content has nothing to be behind
/// on, regardless of `applied_seq`); `"wal_ahead"` when the WAL holds content the DB has not
/// applied yet (an absent/never-backfilled `applied_seq` is treated as `0` for this comparison);
/// `"hydrated"` when `applied_seq` is at or beyond `max_seq`, including the `applied_seq >
/// max_seq` case (e.g. following a generation reset elsewhere) which is deliberately not a
/// distinct anomaly state — see the issue's Assumptions.
///
/// Pure classification of values `handle_knowledge_status` already reads — no new filesystem or
/// database I/O (FR-006).
///
/// **Known narrow limitation**: `wal_max_seq` reports the *literal* highest seq value present
/// (0-indexed — a group's very first-ever WAL write has `seq: 0`, not `seq: 1`; see
/// `wal_max_seq_reports_the_literal_highest_seq`), so a group whose entire WAL history is
/// exactly one entry has `max_seq == Some(0)`. That is indistinguishable, via `max_seq` alone,
/// from "no WAL content at all" — matching FR-001(c)'s literal text and `wal_generation_status`'s
/// sibling `(None, None)` case being the only `"not_applicable"` state there. This collapses to
/// `"not_applicable"` here rather than comparing against `applied_seq`, because `applied_seq == 0`
/// is *itself* an overloaded sentinel in this codebase (`backfill_applied_seq_if_absent`,
/// `recovery.rs`) — it means both "genuinely fresh, nothing ever applied" and "genuinely caught
/// up through WAL seq 0" and the two are indistinguishable once backfilled. Treating `Some(0)`
/// as content-bearing here would not resolve that ambiguity, only move it from a false
/// `"not_applicable"` to a false `"hydrated"` for the same colliding case — the latter is a
/// stronger, more actively misleading claim for exactly the wiped-DB scenario this field exists
/// to catch (see `wal_hydration_status_not_applicable_for_single_entry_wal_is_a_known_limitation`
/// below). The window is narrow and self-resolving: it applies only until a group's WAL receives
/// a second write, after which `max_seq` and `applied_seq` diverge normally.
fn wal_hydration_status(applied_seq: Option<u64>, max_seq: Option<u64>) -> &'static str {
    match max_seq {
        None | Some(0) => "not_applicable",
        Some(max) => {
            let applied = applied_seq.unwrap_or(0);
            if applied >= max {
                "hydrated"
            } else {
                "wal_ahead"
            }
        }
    }
}

/// Classifies FR-007/FR-008's embedding-identity comparison (issue #440) into four states,
/// mirroring `wal_generation_status`'s three-state shape but distinguishing a genuine value
/// mismatch from "unknown": `"not_applicable"` (nothing has ever been applied for this group —
/// `applied_seq` itself is `None`), `"unknown"` (a position is recorded, but no embedding
/// identity was recorded alongside it — a pre-#440 write, or one with recompute disabled),
/// `"match"` (recorded identity equals the running embedder's), or `"mismatch"` (recorded
/// identity differs by model name or dimension — FR-008's "surface it clearly and visibly"
/// signal, evaluated independent of whether a replay happened in this session).
///
/// Issue #790 (FR-008/FR-011): the **document prefix** is part of identity — `recorded_doc_prefix`
/// vs `running.2`, with an absent (NULL, pre-#790) recorded prefix read as the empty prefix so a
/// pre-feature workspace under profile `none` stays `match`. The *query* prefix is deliberately
/// not an input: it never affects stored vectors (FR-010).
fn embedding_model_status(
    applied_seq: Option<u64>,
    recorded: Option<(&str, i64)>,
    recorded_doc_prefix: Option<&str>,
    running: (&str, i64, &str),
) -> &'static str {
    match (applied_seq, recorded) {
        (None, _) => "not_applicable",
        (Some(_), None) => "unknown",
        (Some(_), Some((model, dim))) => {
            if model == running.0
                && dim == running.1
                && recorded_doc_prefix.unwrap_or("") == running.2
            {
                "match"
            } else {
                "mismatch"
            }
        }
    }
}

/// Renders `handle_knowledge_status`'s per-group `(group_id, applied_seq, max_seq, generation,
/// embedding_model, embedding_dim)` tuples (issue #378 FR-007; generation added by issue #387;
/// embedding_model/embedding_dim added by issue #440 FR-007) into the additive `wal_groups` JSON
/// map. `generation_status`/`hydration_status`/`embedding_model_status` are sibling fields, not
/// replacements — the underlying `generation`/`embedding_model`/`embedding_dim` values keep their
/// existing meaning so a caller that only reads those is unaffected. `running` is the process's
/// own embedder identity, compared against every group's recorded identity (there is one embedder
/// per process, not one per group).
fn wal_group_positions_json(positions: &[WalGroupPosition], running: (&str, i64, &str)) -> Value {
    let map: serde_json::Map<String, Value> = positions
        .iter()
        .map(
            |(
                gid,
                applied,
                max,
                generation,
                embedding_model,
                embedding_dim,
                doc_prefix,
                zero_vector_rows,
            )| {
                (
                    gid.clone(),
                    json!({
                        "applied_seq": applied,
                        "max_seq": max,
                        "generation": generation,
                        "generation_status": wal_generation_status(*max, generation.as_deref()),
                        "hydration_status": wal_hydration_status(*applied, *max),
                        "embedding_model": embedding_model,
                        "embedding_dim": embedding_dim,
                        "embedding_doc_prefix": doc_prefix,
                        "embedding_model_status": embedding_model_status(
                            *applied,
                            embedding_model.as_deref().zip(*embedding_dim),
                            doc_prefix.as_deref(),
                            running,
                        ),
                        // Rows currently stored with a fallback zero vector because the embedder
                        // failed during replay (issue #808) — invisible to vector search. Always
                        // present, all zeros when clean; additive.
                        "zero_vector_rows": zero_vector_rows.to_json(),
                    }),
                )
            },
        )
        .collect();
    Value::Object(map)
}

/// Renders the effective embedding instructions for `knowledge_status` (issue #790, FR-017).
fn embedding_instructions_json(i: &crate::embedder::EffectiveInstructions) -> Value {
    json!({
        "profile": i.profile.as_str(),
        "source": i.source.as_str(),
        "query_prefix": i.query_prefix,
        "document_prefix": i.document_prefix,
    })
}

fn scan_wal_dir(wal_dir: Option<&std::path::Path>) -> (bool, u64, u64) {
    let dir = match wal_dir {
        Some(d) => d,
        None => return (false, 0, 0),
    };
    if !dir.exists() {
        return (false, 0, 0);
    }
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return (true, 0, 0),
    };
    let mut file_count: u64 = 0;
    let mut byte_size: u64 = 0;
    for entry in rd.flatten() {
        if entry.path().extension().and_then(|x| x.to_str()) == Some("jsonl") {
            file_count += 1;
            if let Ok(meta) = entry.metadata() {
                byte_size += meta.len();
            }
        }
    }
    (true, file_count, byte_size)
}

/// Default advisory threshold (in characters) above which `chunk_text` is considered oversized
/// (#407 FR-002). Traced through #282's Plan to a maintainer comment on #202: chunking to
/// roughly 8KB retains most of the graph — the evidence in #407's spec shows 0% edge-drop at
/// 4,797 chars and 5.6% drop already present at 12,785 chars. Overridable via
/// `LCG_CHUNK_TEXT_ADVISORY_MAX_CHARS`.
const CHUNK_TEXT_ADVISORY_MAX_CHARS_DEFAULT: usize = 8_000;

/// Resolves the advisory threshold from `LCG_CHUNK_TEXT_ADVISORY_MAX_CHARS`, falling back to
/// [`CHUNK_TEXT_ADVISORY_MAX_CHARS_DEFAULT`] on an absent, non-numeric, zero, or negative value
/// (discoverable soft fallback + warn, matching `token_budget::resolve_max_tokens_ceiling`'s
/// pattern rather than `episode::hybrid_threshold`'s silent one — #407's edge cases require the
/// fallback to be discoverable). Re-read per call rather than cached: the cost is negligible next
/// to the extraction LLM round-trip it precedes.
fn resolve_chunk_text_advisory_max_chars() -> usize {
    std::env::var("LCG_CHUNK_TEXT_ADVISORY_MAX_CHARS")
        .ok()
        .and_then(|v| match v.parse::<usize>() {
            Ok(parsed) if parsed > 0 => Some(parsed),
            Ok(parsed) => {
                eprintln!(
                    "liminis-context-graph: LCG_CHUNK_TEXT_ADVISORY_MAX_CHARS={parsed} must be \
                     positive; using default {CHUNK_TEXT_ADVISORY_MAX_CHARS_DEFAULT}"
                );
                None
            }
            Err(_) => {
                eprintln!(
                    "liminis-context-graph: LCG_CHUNK_TEXT_ADVISORY_MAX_CHARS={v:?} is not a \
                     valid positive integer; using default \
                     {CHUNK_TEXT_ADVISORY_MAX_CHARS_DEFAULT}"
                );
                None
            }
        })
        .unwrap_or(CHUNK_TEXT_ADVISORY_MAX_CHARS_DEFAULT)
}

async fn handle_knowledge_process_chunk(
    req: &IpcRequest,
    state: Arc<AppState>,
    progress_tx: Option<UnboundedSender<Value>>,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<Value, Error> {
    let p = &req.params;
    // Issue #914: validated before any registration or work.
    let deadline_ms = crate::deadline::parse_deadline_ms(p)?;

    let chunk_text = p["chunk_text"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Ipc("chunk_text is required and must be non-empty".to_string()))?
        .to_string();

    // #293 / ADR-0293: refuse an oversized chunk before any splitting, extraction or write.
    // Byte length (O(1)), like the document cap; distinct from the character-based advisory
    // warning below, which stays unchanged for anything at or under this cap.
    let chunk_cap = crate::request_limits::chunk_text_max_bytes();
    if chunk_text.len() > chunk_cap {
        return Err(Error::Ipc(format!(
            "chunk_text_too_large: chunk_text is {} bytes, over the LCG_CHUNK_TEXT_MAX_BYTES cap \
             of {chunk_cap} bytes; split the text into smaller chunks, use \
             knowledge_process_document for whole documents, or raise LCG_CHUNK_TEXT_MAX_BYTES \
             (nothing was extracted or written)",
            chunk_text.len()
        )));
    }

    let chunk_id = p["chunk_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Ipc("chunk_id is required".to_string()))?
        .to_string();

    let source_file = p["source_file"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Ipc("source_file is required".to_string()))?
        .to_string();

    let group_id = p["group_id"]
        .as_str()
        .unwrap_or(DEFAULT_GROUP_ID)
        .to_string();
    let attributes = attributes_param_to_string(&p["attributes"]);
    let origin = crate::origin::parse_origin_param(p)?;

    // `explicit_reference_time_us` is the parsed instant of a caller-supplied `reference_time`
    // (none when omitted, i.e. "now"); the unchanged check (#858) reuses it rather than re-parsing.
    let (ref_time, explicit_reference_time_us) = match p["reference_time"].as_str() {
        Some(s) => {
            let t = chrono::DateTime::parse_from_rfc3339(s)
                .map_err(|_| Error::Ipc(format!("reference_time is not valid ISO 8601: {s}")))?;
            (s.to_string(), Some(t.timestamp_micros()))
        }
        None => (chrono::Utc::now().to_rfc3339(), None),
    };

    // #407 FR-001/FR-006: purely observational — character count (not bytes), computed
    // independent of add_episode's outcome, changing nothing about its inputs or the
    // episode/WAL/DB path (FR-004, SC-005).
    let chunk_text_chars = chunk_text.chars().count();
    let threshold_chars = resolve_chunk_text_advisory_max_chars();

    let start = Instant::now();
    let source_desc = format!("{}:{}", source_file, chunk_id);
    let source_type = if source_file.to_lowercase().ends_with(".json") {
        SourceType::Json
    } else {
        SourceType::Text
    };
    // Issue #705, FR-003: resubmitting a `chunk_id` supersedes that chunk's earlier live episodes in
    // this group once this ingest has fully succeeded. A multi-unit revision (one chunk split into
    // several calls under the same `chunk_id`) sends `supersede: false` on every non-final unit and
    // passes the episode uuids those units returned as `same_revision_episode_uuids` on the final
    // one, which are then kept live. Stateless: a unit that fails means the final call never
    // happens and the old episodes stay live.
    let supersede = match &p["supersede"] {
        Value::Null => true,
        Value::Bool(b) => *b,
        _ => return Err(Error::Ipc("supersede must be a boolean".to_string())),
    };
    let keep: Vec<String> = match &p["same_revision_episode_uuids"] {
        Value::Null => Vec::new(),
        Value::Array(a) => a
            .iter()
            .map(|v| {
                v.as_str().map(str::to_string).ok_or_else(|| {
                    Error::Ipc("same_revision_episode_uuids must be an array of strings".into())
                })
            })
            .collect::<Result<_, _>>()?,
        _ => {
            return Err(Error::Ipc(
                "same_revision_episode_uuids must be an array of strings".to_string(),
            ))
        }
    };
    // Issue #707: never defaulted from `source_file` — omitted means none (FR-001, FR-010).
    let doc_id = optional_doc_id_param(&p["doc_id"])?;

    let view = crate::chunk_unchanged::ChunkRequestView {
        chunk_text: &chunk_text,
        chunk_id: &chunk_id,
        attributes: &attributes,
        origin: origin.unwrap_or(crate::origin::Origin::Primary),
        source_file: &source_file,
        doc_id: doc_id.as_deref(),
        explicit_reference_time_us,
    };

    // Issue #914 (ADR-0914): the optional deadline. The clock starts here, after validation; its
    // token replaces the request's own at every pre-commit cancellation point, so it adds none.
    let deadline = crate::deadline::RequestDeadline::start(cancel, deadline_ms);
    let token = deadline.token();
    let phase = crate::deadline::PhaseCell::new("embed");

    // Issue #858 (ADR-0858): register this call as in flight for its chunk until the handler
    // returns, whatever path it takes. The no-op below is taken only when no other
    // `process_chunk` / `mark_chunk_removed` call for the same chunk is in flight (otherwise
    // commit-instant ordering, ADR-0705, must decide), so an acknowledged revert cannot be
    // overwritten by an earlier edit that is still extracting.
    //
    // Issue #914 (ADR-0914): a request identical to one already in flight does not extract again.
    // It waits for that request (the leader) and returns its result, marked `joined`. Only a plain
    // supersede (`supersede` true, no `same_revision_episode_uuids`) takes part; anything else, and
    // a request that differs from the in-flight one, registers independently as before.
    let joinable = supersede && keep.is_empty();
    let fingerprint = crate::chunk_join::ChunkFingerprint::from_view(&view);
    // A leader's own `chunk_inflight` registration lives inside its `LeaderHandle` (released before
    // followers are woken); every other path holds the guard here.
    let (_inflight, alone, leader) = loop {
        if !joinable {
            let (g, a) = state.chunk_inflight_enter(&group_id, &chunk_id);
            break (Some(g), a, None);
        }
        match crate::chunk_join::enter(&state, &group_id, &chunk_id, fingerprint.clone()) {
            crate::chunk_join::JoinRole::Leader { alone, handle } => {
                break (None, alone, Some(handle))
            }
            crate::chunk_join::JoinRole::Independent => {
                let (g, a) = state.chunk_inflight_enter(&group_id, &chunk_id);
                break (Some(g), a, None);
            }
            crate::chunk_join::JoinRole::Follower(rx) => {
                use crate::chunk_join::JoinOutcome;
                eprintln!(
                    "liminis-context-graph: process_chunk joined in-flight request \
                     group={group_id} chunk={chunk_id}"
                );
                match crate::chunk_join::wait(rx, &token).await {
                    Ok(JoinOutcome::Done(body)) => {
                        return Ok(finish_chunk_response(
                            (*body).clone(),
                            start,
                            true,
                            &deadline,
                            chunk_text_chars,
                            threshold_chars,
                        ));
                    }
                    Ok(JoinOutcome::Failed(e)) => return Err(Error::Shared(e)),
                    // The leader was cancelled (or vanished): this request must not inherit that.
                    // Re-elect; one waiter becomes the new leader and the rest join it.
                    Ok(JoinOutcome::Abandoned) | Ok(JoinOutcome::Pending) => {
                        if token.is_cancelled() {
                            return Err(deadline.classify(
                                Error::Cancelled,
                                "awaiting_inflight",
                                false,
                            ));
                        }
                        eprintln!(
                            "liminis-context-graph: process_chunk join leader abandoned; \
                             re-electing group={group_id} chunk={chunk_id}"
                        );
                    }
                    Err(e) => return Err(deadline.classify(e, "awaiting_inflight", false)),
                }
            }
        }
    };

    let work = async {
        // A resubmission identical to the chunk's single live episode is a no-op — no embed, no
        // extract, no write, no WAL record. Runs only after every validation above (FR-008) and
        // never for a multi-unit revision (FR-007). Fails closed: anything but one
        // chunk-attributable live episode that matches on every compared field takes the ordinary
        // supersede path below.
        if supersede && keep.is_empty() && alone {
            // Refusals (#616 identity drift) apply to a no-op exactly as to an ingest.
            state.check_identity(&group_id)?;
            let db = load_db(&state)?;
            let (gid, cid) = (group_id.clone(), chunk_id.clone());
            // Read under the shared lock, like the other read handlers, so a rebuild or clear in
            // progress cannot be observed half-applied. Released before the ingest below, which
            // takes the exclusive lock itself.
            let live = {
                let _read = state.write_lock.read().await;
                tokio::task::spawn_blocking(move || {
                    let conn = db.connect()?;
                    conn.live_chunk_snapshot_for_chunk(&cid, &gid, &chrono::Utc::now().to_rfc3339())
                })
                .await??
            };
            if let Some(existing) = crate::chunk_unchanged::unchanged_episode_uuid(&live, &view) {
                let existing = existing.to_string();
                // "One document has one origin": a no-op must be refused exactly where the ingest
                // it replaces would be (the matched row has the request's origin, but the
                // document's other chunks may not).
                if doc_id.is_some() {
                    let db = load_db(&state)?;
                    let (gid, cid, did) = (group_id.clone(), chunk_id.clone(), doc_id.clone());
                    let org = origin.unwrap_or(crate::origin::Origin::Primary);
                    let _read = state.write_lock.read().await;
                    tokio::task::spawn_blocking(move || {
                        let conn = db.connect()?;
                        episode::check_origin_guards(&conn, &cid, &gid, org, did.as_deref(), true)
                    })
                    .await??;
                }
                return Ok::<Value, Error>(json!({
                    "success": true,
                    "status": "unchanged",
                    "chunk_id": chunk_id,
                    "source_file": source_file,
                    "episode_uuid": existing,
                }));
            }
        }
        let opts = episode::EpisodeOpts {
            supersede: if supersede {
                episode::SupersedePolicy::ReviseChunk { keep: keep.clone() }
            } else {
                episode::SupersedePolicy::None
            },
            doc_id: doc_id.clone(),
            origin,
            // `chunk_id` is a chunk identity here: a derived/answer unit may not revise a primary
            // one.
            guard_chunk_collision: true,
            // Issue #292: only this handler stamps `chunk`, which is what makes its own prior
            // writes recognisable to a later revise.
            write_path: episode::WritePath::Chunk,
            document: None,
            // Issue #853: store the two halves of `source_description` separately.
            source_file: Some(source_file.clone()),
            // Issue #861: per-request cancel (client disconnect) and phase progress. Issue #914:
            // the cancel token is the deadline's child, and the phase cell names where a deadline
            // landed.
            cancel: Some(token.clone()),
            progress: progress_tx,
            phase: Some(phase.clone()),
            retiring_episode_uuids: Vec::new(),
        };
        let result = episode::add_episode_with_opts(
            Arc::clone(&state),
            &chunk_id,
            &chunk_text,
            "text",
            &source_desc,
            &ref_time,
            &group_id,
            source_type,
            None,
            &attributes,
            opts,
        )
        .await?;

        let mut body = json!({
            "success": true,
            "chunk_id": chunk_id,
            "superseded_episode_uuids": result.superseded_episode_uuids,
            "source_file": source_file,
            "episode_uuid": result.episode_uuid,
            "nodes_extracted": result.nodes_extracted,
            "edges_extracted": result.edges_extracted,
            "edges_dropped_unresolvable": result.edges_dropped_unresolvable,
            "edges_dropped_self_loop": result.edges_dropped_self_loop,
            "dropped_edges": result.dropped_edges,
            "edges_reclassified_unclassified": result.edges_reclassified_unclassified,
            "edges_swapped": result.edges_swapped,
            "edges_signature_mismatch": result.edges_signature_mismatch,
            "edges_literal_object": result.edges_literal_object,
            "edges_literal_repointed": result.edges_literal_repointed,
            "edges_literal_misattached": result.edges_literal_misattached,
            "edges_group_collapsed": result.edges_group_collapsed,
            "edges_group_flagged": result.edges_group_flagged,
            "edges_suspected_misattachment": result.edges_suspected_misattachment,
            "entities_reclassified_unclassified": result.entities_reclassified_unclassified,
            "entities_dropped_malformed": result.entities_dropped_malformed,
            "entities_dropped_source_id": result.entities_dropped_source_id,
            "edges_dropped_malformed": result.edges_dropped_malformed,
            "dedup_paths": result.dedup_paths,
        });
        // Issue #292: present only when a same-named episode written by another path was left
        // alone, so an unambiguous call's response is unchanged.
        if !result.left_alone_episode_uuids.is_empty() {
            body["left_alone_episode_uuids"] = json!(result.left_alone_episode_uuids);
        }
        // #407: oversize telemetry is the leader's alone — a joined request adds no extraction.
        if chunk_text_chars > threshold_chars {
            state.sink.emit(TelemetryEvent::ChunkTextOversized {
                ts_ms: now_ms(),
                chunk_id: chunk_id.clone(),
                source_file: source_file.clone(),
                chunk_text_chars,
                threshold_chars,
            });
        }
        Ok(body)
    };
    let outcome = work.await;

    let body = match outcome {
        Ok(body) => {
            if let Some(handle) = leader {
                handle.finish(crate::chunk_join::JoinOutcome::Done(Arc::new(body.clone())));
            }
            body
        }
        Err(e) => {
            let e = deadline.classify(e, phase.get(), false);
            return Err(match (e, leader) {
                // A cancelled leader publishes nothing (`Abandoned` on drop): joined requests
                // re-elect instead of inheriting the cancellation.
                (e @ (Error::Cancelled | Error::DeadlineExceeded { .. }), _) => e,
                // Any other failure is shared with the requests that joined.
                (e, Some(handle)) => {
                    let shared = Arc::new(e);
                    handle.finish(crate::chunk_join::JoinOutcome::Failed(Arc::clone(&shared)));
                    Error::Shared(shared)
                }
                (e, None) => e,
            });
        }
    };
    Ok(finish_chunk_response(
        body,
        start,
        false,
        &deadline,
        chunk_text_chars,
        threshold_chars,
    ))
}

/// Adds a request's own per-request fields to the leader's result body: `duration_seconds`, the
/// `joined` marker, `deadline_exceeded` when the request overran its deadline but its write
/// completed (issue #914), and the oversize `warning`. An `unchanged` no-op returned before any
/// cancellation point, so neither the deadline flag nor the warning applies to it.
fn finish_chunk_response(
    mut body: Value,
    start: Instant,
    joined: bool,
    deadline: &crate::deadline::RequestDeadline,
    chunk_text_chars: usize,
    threshold_chars: usize,
) -> Value {
    body["duration_seconds"] = json!(start.elapsed().as_secs_f64());
    if joined {
        body["joined"] = json!(true);
    }
    if body["status"] == "unchanged" {
        return body;
    }
    if deadline.exceeded() {
        body["deadline_exceeded"] = json!(true);
    }
    if chunk_text_chars > threshold_chars {
        body["warning"] = json!({
            "type": "chunk_text_oversized",
            "chunk_text_chars": chunk_text_chars,
            "recommended_max_chars": threshold_chars,
            "message": format!(
                "chunk_text is {chunk_text_chars} characters, which exceeds the recommended \
                 maximum of {threshold_chars} characters; extraction quality degrades well \
                 before any context-window limit. For a whole document or a long page, send it to \
                 knowledge_process_document instead: the server chunks it by section, \
                 extracts only what changed and handles updates and removed sections."
            ),
        });
    }
    body
}

/// Parses an optional RFC 3339 timestamp param; a present non-string or unparsable value is an
/// error rather than "omitted".
fn optional_rfc3339_param(p: &Value, key: &str) -> Result<Option<String>, Error> {
    match &p[key] {
        Value::Null => Ok(None),
        Value::String(s) => {
            chrono::DateTime::parse_from_rfc3339(s)
                .map_err(|_| Error::Ipc(format!("{key} is not valid ISO 8601: {s}")))?;
            Ok(Some(s.clone()))
        }
        _ => Err(Error::Ipc(format!("{key} must be an ISO 8601 string"))),
    }
}

fn optional_string_param(p: &Value, key: &str) -> Result<Option<String>, Error> {
    match &p[key] {
        Value::Null => Ok(None),
        Value::String(s) if s.trim().is_empty() => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        _ => Err(Error::Ipc(format!("{key} must be a string"))),
    }
}

/// `knowledge_process_document` (issue #785, ADR-0785): ingests one whole document under a
/// completeness claim. The server chunks it, diffs it against the document's previous committed
/// revision, extracts only added/changed chunks (with document context) and, once every chunk
/// has succeeded, commits the revision — superseding changed chunks and retiring removed ones in
/// one step. A failed call retires nothing. `_progress_token` streams per-chunk progress.
async fn handle_knowledge_process_document(
    req: &IpcRequest,
    state: Arc<AppState>,
    progress_tx: Option<UnboundedSender<Value>>,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<Value, Error> {
    let p = &req.params;
    // Issue #914: validated before any work.
    let deadline_ms = crate::deadline::parse_deadline_ms(p)?;
    let doc_id = optional_doc_id_param(&p["doc_id"])?.ok_or_else(|| {
        Error::Ipc(
            "doc_id is required: a document-mode ingest is a completeness claim about one document"
                .to_string(),
        )
    })?;
    let content = match &p["content"] {
        Value::String(s) => s.clone(),
        Value::Null => return Err(Error::Ipc("content is required".to_string())),
        _ => return Err(Error::Ipc("content must be a string".to_string())),
    };
    let group_id = p["group_id"]
        .as_str()
        .unwrap_or(DEFAULT_GROUP_ID)
        .to_string();
    let explicit_reference_time = optional_rfc3339_param(p, "reference_time")?;
    let reference_time_explicit = explicit_reference_time.is_some();
    let reference_time = explicit_reference_time.unwrap_or_else(|| chrono::Utc::now().to_rfc3339());
    let deadline = crate::deadline::RequestDeadline::start(cancel, deadline_ms);
    let phase = crate::deadline::PhaseCell::new("chunked");
    let unit_counts = crate::deadline::UnitCountsCell::new();
    let request = crate::document::DocumentRequest {
        doc_id,
        group_id,
        content,
        origin: crate::origin::parse_origin_param(p)?,
        title: optional_string_param(p, "title")?,
        source_path: optional_string_param(p, "source_path")?,
        effective_at: optional_rfc3339_param(p, "effective_at")?,
        reference_time,
        attributes: attributes_param_to_string(&p["attributes"]),
        phase: Some(phase.clone()),
        reference_time_explicit,
        unit_counts: Some(unit_counts.clone()),
        extraction_concurrency: parse_extraction_concurrency_param(&p["extraction_concurrency"])?,
    };
    let result = crate::document::process_document(state, request, progress_tx, deadline.token())
        .await
        .map_err(|e| match deadline.classify(e, phase.get(), true) {
            Error::DeadlineExceeded {
                phase, document, ..
            } => Error::DeadlineExceeded {
                phase,
                document,
                units: unit_counts.get(),
            },
            other => other,
        })?;
    // The revision's commit step is never interrupted: a deadline that passed after it began
    // leaves a completed write, which the response says (issue #914).
    let mut result = result;
    if deadline.exceeded() {
        result["deadline_exceeded"] = json!(true);
    }
    Ok(result)
}

/// Parses the optional `extraction_concurrency` param (issue #1006): absent/null is `None` (use
/// the configured default); an integer is taken as is (below 1 is treated as 1 by the engine);
/// anything else is a validation error.
fn parse_extraction_concurrency_param(v: &Value) -> Result<Option<usize>, Error> {
    match v {
        Value::Null => Ok(None),
        Value::Number(n) => match n.as_i64() {
            Some(i) => Ok(Some(i.clamp(1, i64::from(u32::MAX)) as usize)),
            None => Err(Error::Ipc(
                "extraction_concurrency must be an integer".to_string(),
            )),
        },
        _ => Err(Error::Ipc(
            "extraction_concurrency must be an integer".to_string(),
        )),
    }
}

/// `knowledge_preview_chunks` (issue #785, FR-006): the chunks `knowledge_process_document`
/// would produce for `content`, with heading paths, hashes and byte spans. Touches neither the
/// graph nor the WAL.
async fn handle_knowledge_preview_chunks(req: &IpcRequest) -> Result<Value, Error> {
    let content = match &req.params["content"] {
        Value::String(s) => s.clone(),
        Value::Null => return Err(Error::Ipc("content is required".to_string())),
        _ => return Err(Error::Ipc("content must be a string".to_string())),
    };
    crate::document::preview(&content)
}

// ── Search handlers — no lock (hot read path, never blocked by writes) ────────

/// `knowledge_resolve_entity` (issue #615, FR-005/FR-006): resolves one entity by
/// `(group_id, name[, kind])`. With `kind` it is an exact, indexed lookup that never reports
/// ambiguity across kinds. Without one it spans **all** kinds (D2's read rule) and fails with
/// `Error::AmbiguousEntity` listing each candidate's kind and uuid when more than one kind
/// matches — never a silent pick. A `Merged` tombstone is followed to its canonical, as in
/// `knowledge_assert_relationship`. Returns `{"found": false, "node": null}` on no match.
async fn handle_resolve_entity(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let p = &req.params;
    let name = p["name"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| Error::Ipc("name is required".to_string()))?
        .to_string();
    let group_id = p["group_id"]
        .as_str()
        .unwrap_or(DEFAULT_GROUP_ID)
        .to_string();
    let kind = optional_kind_param(&p["kind"])?;

    let db = load_db(&state)?;
    let _guard = state.write_lock.read().await;
    let resolved = tokio::task::spawn_blocking(move || {
        let conn = db.connect()?;
        assert::resolve_entity_by_name(
            &conn,
            &group_id,
            &name,
            assert::KindScope::for_read(kind.as_deref()),
        )
    })
    .await??;
    drop(_guard);

    Ok(match resolved {
        assert::Resolved::Existing(e) => json!({ "found": true, "node": *e }),
        assert::Resolved::NotFound => json!({ "found": false, "node": Value::Null }),
    })
}

/// Parses an optional `kind` param (issue #615): absent/null ⇒ `None`; otherwise validated and
/// normalised (FR-012). A non-string value is a validation error, not "omitted".
fn optional_kind_param(v: &Value) -> Result<Option<String>, Error> {
    if v.is_null() {
        return Ok(None);
    }
    crate::types::normalize_kind(Some(v.as_str().unwrap_or(""))).map(Some)
}

/// Parses an optional `min_similarity` param (issue #629): absent/null ⇒ `None` (no floor);
/// a number is clamped to 0.0–1.0, as `min_score` is for `search_passages`; any other type is a
/// validation error. Unlike `min_score` there is deliberately no default — unset means no floor.
fn optional_min_similarity_param(v: &Value) -> Result<Option<f64>, Error> {
    if v.is_null() {
        return Ok(None);
    }
    v.as_f64()
        .map(|x| Some(x.clamp(0.0, 1.0)))
        .ok_or_else(|| Error::Ipc("min_similarity must be a number".to_string()))
}

/// Parses `include_episodes`: absent/null ⇒ `false`; any non-boolean is a validation error.
fn parse_include_episodes(v: &Value) -> Result<bool, Error> {
    match v {
        Value::Null => Ok(false),
        Value::Bool(b) => Ok(*b),
        _ => Err(Error::Ipc("include_episodes must be a boolean".to_string())),
    }
}

async fn handle_find_entities(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let p = &req.params;
    let query = p["query"].as_str().unwrap_or("").to_string();
    let group_ids = extract_optional_group_ids_preserve_empty(&p["group_ids"]);
    let limit = p["num_results"].as_u64().unwrap_or(10) as usize;
    // Optional kind filter (issue #615): omitted ⇒ all kinds (D2's read rule). Multi-row, so
    // there is nothing to be ambiguous about — every candidate is returned with its own `kind`.
    let kind = optional_kind_param(&p["kind"])?;
    // Optional similarity floor (issue #629), parsed once and reused by the retry below.
    let min_similarity = optional_min_similarity_param(&p["min_similarity"])?;
    // Optional origin filter (issue #752, FR-014). Applied after fusion — the BM25/vector pools
    // know nothing about origin — so over-fetch like the belief filter and truncate afterwards.
    let origins = crate::origin::parse_origins_param(p)?;
    // Optional provenance (issue #857): fill each hit's mentioning live episodes.
    let include_episodes = parse_include_episodes(&p["include_episodes"])?;
    let requested = limit;
    let limit = if origins.is_some() {
        limit.saturating_mul(BELIEF_OVERFETCH)
    } else {
        limit
    };

    let result = search::hybrid_entity_search_scored(
        load_db(&state)?,
        Arc::clone(&state.embedder),
        &query,
        group_ids.clone(),
        limit,
        kind.clone(),
        min_similarity,
    )
    .await;

    let entities = match result {
        Ok(e) => e,
        Err(e) if is_missing_index_error(&e) => {
            if !state.indices_built.load(Ordering::Acquire) {
                build_indices_once(&state).await?;
                search::hybrid_entity_search_scored(
                    load_db(&state)?,
                    Arc::clone(&state.embedder),
                    &query,
                    group_ids,
                    limit,
                    kind,
                    min_similarity,
                )
                .await
                .map_err(|e2| {
                    if is_missing_index_error(&e2) {
                        Error::Ipc(MISSING_INDEX_USER_MSG.to_string())
                    } else {
                        e2
                    }
                })?
            } else {
                return Err(Error::Ipc(MISSING_INDEX_USER_MSG.to_string()));
            }
        }
        Err(e) => return Err(e),
    };

    // `support` (always) and the `origins` filter (opt-in), derived from mentioning episodes.
    let db = load_db(&state)?;
    let nodes = tokio::task::spawn_blocking(move || -> Result<Vec<Value>, Error> {
        let conn = db.connect()?;
        let uuids: Vec<String> = entities.iter().map(|e| e.entity.uuid.clone()).collect();
        let sup = crate::origin_reads::entity_support_with_episodes(
            &conn,
            &uuids,
            origins.as_deref(),
            chrono::Utc::now().timestamp_micros(),
            include_episodes,
        )?;
        let mut out = Vec::with_capacity(entities.len());
        for e in entities {
            let s = &sup[&e.entity.uuid];
            if origins.is_some() && !s.matches {
                continue;
            }
            let mut v = serde_json::to_value(&e).unwrap_or(Value::Null);
            s.annotate(&mut v);
            s.annotate_provenance(&mut v);
            out.push(v);
        }
        out.truncate(requested);
        Ok(out)
    })
    .await??;
    let count = nodes.len();
    Ok(json!({"nodes": nodes, "count": count}))
}

// ── Belief-time reads (issue #705, ADR-0705) ──────────────────────────────────

/// Over-fetch factor applied to a capped relationship read when a belief filter is active, so
/// post-filtering still tends to fill `num_results`. Fewer results than requested remain possible.
const BELIEF_OVERFETCH: usize = 3;

/// The opt-in belief parameters of a relationship read (FR-009). `believed_only` filters out
/// edges the graph did not believe at `as_of`; either parameter attaches a `belief` annotation to
/// every returned edge. `as_of` alone implies the filter; `believed_only: false` with an `as_of`
/// annotates without filtering.
struct BeliefQuery {
    filter: bool,
    as_of_us: i64,
}

fn parse_belief_query(p: &Value) -> Result<Option<BeliefQuery>, Error> {
    let believed_only = match &p["believed_only"] {
        Value::Null => None,
        Value::Bool(b) => Some(*b),
        _ => return Err(Error::Ipc("believed_only must be a boolean".to_string())),
    };
    let as_of_us = match &p["as_of"] {
        Value::Null => None,
        Value::String(s) => {
            let odt = crate::db::parse_timestamp_str(s).ok_or_else(|| {
                Error::Ipc(format!(
                    "as_of '{s}' is not a valid RFC-3339 or 'YYYY-MM-DD HH:MM:SS' timestamp"
                ))
            })?;
            Some((odt.unix_timestamp_nanos() / 1_000) as i64)
        }
        _ => return Err(Error::Ipc("as_of must be a timestamp string".to_string())),
    };
    if believed_only.is_none() && as_of_us.is_none() {
        return Ok(None);
    }
    Ok(Some(BeliefQuery {
        filter: believed_only.unwrap_or(true),
        as_of_us: as_of_us.unwrap_or_else(|| chrono::Utc::now().timestamp_micros()),
    }))
}

/// Evaluates belief for `edges` and returns them as JSON with a `belief` annotation, dropping the
/// unbelieved ones when the query filters. Batched uuid-keyed lookups, so the group scoping of
/// the read that produced `edges` carries over.
fn apply_belief<T: serde::Serialize>(
    conn: &crate::db::Conn<'_>,
    edges: Vec<T>,
    uuid_of: impl Fn(&T) -> &str,
    q: &BeliefQuery,
) -> Result<Vec<Value>, Error> {
    let uuids: Vec<String> = edges.iter().map(|e| uuid_of(e).to_string()).collect();
    let rows = conn.get_edge_belief_rows(&uuids)?;
    let mut ep_uuids: Vec<String> = rows
        .values()
        .flat_map(|r| r.episodes.iter().cloned())
        .collect();
    ep_uuids.sort();
    ep_uuids.dedup();
    let episodes = conn.get_episode_supersession(&ep_uuids)?;
    // Document supersession records (issue #707), fetched only when some producing episode was
    // superseded by a document, so reads without one issue no extra query.
    let mut doc_keys: Vec<(String, String)> = episodes
        .values()
        .filter(|e| e.kind.as_deref() == Some("document"))
        .filter_map(|e| Some((e.group_id.clone(), e.doc_id.clone()?)))
        .collect();
    doc_keys.sort();
    doc_keys.dedup();
    let docs = conn.get_doc_supersessions(&doc_keys)?;
    let mut out = Vec::with_capacity(edges.len());
    for edge in edges {
        let uuid = uuid_of(&edge).to_string();
        let row = rows
            .get(&uuid)
            .cloned()
            .unwrap_or_else(|| crate::belief::EdgeBeliefRow {
                uuid,
                ..Default::default()
            });
        let state = crate::belief::evaluate(&row, &episodes, q.as_of_us);
        if q.filter && !state.is_believed() {
            continue;
        }
        let mut v = serde_json::to_value(&edge).unwrap_or(Value::Null);
        let in_force = crate::belief::in_force(&row, &episodes, &docs, q.as_of_us);
        let supersession = crate::belief::supersession_info(&row, &episodes, &docs);
        v["belief"] = serde_json::to_value(crate::belief::BeliefAnnotation::new(
            &row,
            state,
            in_force,
            supersession,
        ))
        .unwrap_or(Value::Null);
        out.push(v);
    }
    Ok(out)
}

/// Attaches edge provenance to already-serialized edges (issue #960): `episodes` (the episodes
/// that produced the edge, #705) and `episode_source_descriptions`, index-aligned with it. A
/// producing episode that no longer exists, or has no description, gives `""`. Edges with no
/// producing episodes (direct assertions, legacy rows) get neither key. Only the producing
/// episodes are looked up; the endpoint-mention fields (`episode_uuids`, `source_descriptions`,
/// ADR-0012) are untouched.
fn attach_edge_provenance(conn: &crate::db::Conn<'_>, edges: &mut [Value]) -> Result<(), Error> {
    let uuids: Vec<String> = edges
        .iter()
        .filter_map(|v| v["uuid"].as_str().map(str::to_string))
        .collect();
    let mut rows: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
    for chunk in uuids.chunks(200) {
        for (uuid, row) in conn.get_edge_belief_rows(chunk)? {
            rows.insert(uuid, row.episodes);
        }
    }
    let mut ep_uuids: Vec<String> = rows.values().flatten().cloned().collect();
    ep_uuids.sort();
    ep_uuids.dedup();
    let descs = conn.get_episode_source_descriptions(&ep_uuids)?;
    for v in edges.iter_mut() {
        let Some(eps) = v["uuid"].as_str().and_then(|u| rows.get(u)) else {
            continue;
        };
        if eps.is_empty() {
            continue;
        }
        let sds: Vec<Value> = eps
            .iter()
            .map(|e| Value::String(descs.get(e).cloned().unwrap_or_default()))
            .collect();
        v["episodes"] = json!(eps);
        v["episode_source_descriptions"] = Value::Array(sds);
    }
    Ok(())
}

async fn handle_find_relationships(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let p = &req.params;
    let query = p["query"].as_str().unwrap_or("").to_string();
    let group_ids = extract_optional_group_ids_preserve_empty(&p["group_ids"]);
    let limit = p["num_results"].as_u64().unwrap_or(10) as usize;
    let min_similarity = optional_min_similarity_param(&p["min_similarity"])?;
    let belief = parse_belief_query(p)?;
    let origins = crate::origin::parse_origins_param(p)?;
    let requested = limit;
    // Belief and origin filtering happen after fusion (the FTS/vector candidate pools know nothing
    // about supersession or origin), so over-fetch when either is on and truncate afterwards.
    let limit = if belief.as_ref().is_some_and(|b| b.filter) || origins.is_some() {
        limit.saturating_mul(BELIEF_OVERFETCH)
    } else {
        limit
    };

    let result = search::hybrid_edge_search_scored(
        load_db(&state)?,
        Arc::clone(&state.embedder),
        &query,
        group_ids.clone(),
        limit,
        min_similarity,
    )
    .await;

    let edges = match result {
        Ok(e) => e,
        Err(e) if is_missing_index_error(&e) => {
            if !state.indices_built.load(Ordering::Acquire) {
                build_indices_once(&state).await?;
                search::hybrid_edge_search_scored(
                    load_db(&state)?,
                    Arc::clone(&state.embedder),
                    &query,
                    group_ids,
                    limit,
                    min_similarity,
                )
                .await
                .map_err(|e2| {
                    if is_missing_index_error(&e2) {
                        Error::Ipc(MISSING_INDEX_USER_MSG.to_string())
                    } else {
                        e2
                    }
                })?
            } else {
                return Err(Error::Ipc(MISSING_INDEX_USER_MSG.to_string()));
            }
        }
        Err(e) => return Err(e),
    };

    let db = load_db(&state)?;
    let support_as_of_us = belief
        .as_ref()
        .map_or_else(|| chrono::Utc::now().timestamp_micros(), |b| b.as_of_us);
    let mut edges = tokio::task::spawn_blocking(move || -> Result<Vec<Value>, Error> {
        let conn = db.connect()?;
        // `support` (always) and the `origins` filter (opt-in), from each edge's producing
        // episodes and its same-fact siblings (issue #752).
        let keys: Vec<crate::origin_reads::EdgeKey> = edges
            .iter()
            .map(|e| crate::origin_reads::EdgeKey {
                uuid: e.edge.uuid.clone(),
                group_id: e.edge.group_id.clone(),
                source_uuid: e.edge.source_node_uuid.clone(),
                target_uuid: e.edge.target_node_uuid.clone(),
                name: e.edge.name.clone(),
            })
            .collect();
        let sup = crate::origin_reads::edge_support(
            &conn,
            &keys,
            origins.as_deref(),
            // Evaluate liveness at the belief query's instant when one is present, so `as_of` +
            // `origins` / `support` agree with the `belief` block; otherwise "now".
            support_as_of_us,
        )?;
        let edges: Vec<_> = if origins.is_some() {
            edges
                .into_iter()
                .filter(|e| sup[&e.edge.uuid].matches)
                .collect()
        } else {
            edges
        };
        let mut vals: Vec<Value> = match &belief {
            Some(q) => apply_belief(&conn, edges, |e| e.edge.uuid.as_str(), q)?,
            None => edges
                .iter()
                .map(|e| serde_json::to_value(e).unwrap_or(Value::Null))
                .collect(),
        };
        for v in &mut vals {
            if let Some(s) = v["uuid"].as_str().and_then(|u| sup.get(u)) {
                s.clone().annotate(v);
            }
        }
        Ok(vals)
    })
    .await??;
    edges.truncate(requested);
    let count = edges.len();
    Ok(json!({"edges": edges, "count": count}))
}

// ── Other read handlers — hold shared read guard across spawn_blocking ────────
//
// Guard stays in the async scope while spawn_blocking executes.
// RwLockReadGuard is not 'static so it cannot move into the closure.

/// Parses the optional `uuids` filter: absent/null ⇒ `None`; an array of strings ⇒ the
/// de-duplicated list (first-seen order); anything else is a validation error.
fn parse_uuids_param(v: &Value) -> Result<Option<Vec<String>>, Error> {
    let err = || Error::Ipc("uuids must be an array of strings".to_string());
    match v {
        Value::Null => Ok(None),
        Value::Array(a) => {
            let mut out: Vec<String> = Vec::with_capacity(a.len());
            for item in a {
                let s = item.as_str().ok_or_else(err)?;
                if !out.iter().any(|x| x == s) {
                    out.push(s.to_string());
                }
            }
            Ok(Some(out))
        }
        _ => Err(err()),
    }
}

async fn handle_get_episodes(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    use crate::read_page as rp;

    let p = &req.params;
    // Optional uuid filter (issue #857). Without it `last_n` defaults to 50 as ever; with it the
    // default is "every requested uuid", and an explicit `last_n` still caps the result.
    let uuids = parse_uuids_param(&p["uuids"])?;
    let last_n = match (p["last_n"].as_u64(), &uuids) {
        (Some(n), _) => n as usize,
        (None, Some(u)) => u.len(),
        (None, None) => 50,
    };
    let opts = rp::parse_read_opts(p, rp::EPISODE_FIELDS)?;
    // Issue #667: `group_ids` and the legacy single-group `group_id` alias are unioned; neither
    // given ⇒ every group (reads broad, ADR-0615 D2), not the old `liminis` default.
    let groups = episode_group_scope(p);
    // An empty `uuids` array selects nothing (not "all episodes").
    if uuids.as_ref().is_some_and(|u| u.is_empty()) {
        return Ok(if opts.paged {
            json!({"episodes": [], "count": 0, "next_cursor": null})
        } else {
            json!({"episodes": [], "count": 0})
        });
    }
    let mut shape = rp::shape_hash(
        rp::EPISODES_TAG,
        groups.as_deref(),
        None,
        opts.name_prefix.as_deref(),
    );
    if let Some(u) = &uuids {
        shape = rp::episodes_uuids_shape_hash(&shape, u);
    }
    let after: Option<(i64, String)> = match opts.cursor.as_deref() {
        None => None,
        Some(c) => {
            let pos = rp::decode_cursor(c, rp::EPISODES_TAG, &shape)?;
            match (pos["created_at_us"].as_i64(), pos["uuid"].as_str()) {
                (Some(us), Some(uuid)) => Some((us, uuid.to_string())),
                _ => return Err(Error::Ipc("invalid cursor: malformed".to_string())),
            }
        }
    };

    let name_prefix = opts.name_prefix.clone();
    let db = load_db(&state)?;
    let _guard = state.write_lock.read().await;
    let mut rows = tokio::task::spawn_blocking(move || {
        let conn = db.connect()?;
        let gid_refs: Vec<&str> = groups
            .as_deref()
            .map(|v| v.iter().map(String::as_str).collect())
            .unwrap_or_default();
        let gid_slice = groups.as_deref().map(|_| gid_refs.as_slice());
        // Fetch one extra row to learn whether another page exists.
        let uuid_refs: Option<Vec<&str>> = uuids
            .as_ref()
            .map(|v| v.iter().map(String::as_str).collect());
        conn.retrieve_episodes_page_by_uuids(
            gid_slice,
            last_n.saturating_add(1),
            name_prefix.as_deref(),
            after.as_ref().map(|(us, u)| (*us, u.as_str())),
            uuid_refs.as_deref(),
        )
    })
    .await??;
    drop(_guard);

    let next_cursor = if rows.len() > last_n {
        rows.truncate(last_n);
        rows.last().map(|(row, us)| {
            rp::encode_cursor(
                rp::EPISODES_TAG,
                &shape,
                json!({ "created_at_us": us, "uuid": row.uuid }),
            )
        })
    } else {
        None
    };

    let count = rows.len();
    let episodes: Vec<Value> = rows
        .into_iter()
        .map(|(row, _)| {
            let item = serde_json::to_value(row).unwrap_or(Value::Null);
            match &opts.fields {
                Some(fields) => rp::project(item, fields),
                None => item,
            }
        })
        .collect();
    if opts.paged {
        Ok(json!({"episodes": episodes, "count": count, "next_cursor": next_cursor}))
    } else {
        Ok(json!({"episodes": episodes, "count": count}))
    }
}

/// `knowledge_lint` (issue #755, ADR-0755): a deterministic, LLM-free, read-only health report.
///
/// Validation (including the cursor) happens before any DB work. The read lock is held only while
/// the snapshot loads — a consistent view — and released before the CPU-bound analysis, so writers
/// never queue behind it; it is re-taken briefly to hydrate the returned page with entity names.
async fn handle_lint(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    use crate::lint;

    let p = &req.params;
    let lreq = lint::LintRequest::parse(p, episode_group_scope(p))?;
    // Embedding- and LLM-free by construction: nothing below touches `state.embedder` or
    // `state.extractor`.
    let as_of_us = chrono::Utc::now().timestamp_micros();

    let db = load_db(&state)?;
    let lreq = Arc::new(lreq);
    let snap = {
        let _guard = state.write_lock.read().await;
        let (db, lreq) = (Arc::clone(&db), Arc::clone(&lreq));
        tokio::task::spawn_blocking(move || {
            let conn = db.connect()?;
            lint::snapshot::LintSnapshot::load(
                &conn,
                lreq.groups.as_deref(),
                lreq.needs(),
                lint::snapshot::DEFAULT_CHUNK,
            )
        })
        .await??
    };

    let analysis = {
        let lreq = Arc::clone(&lreq);
        tokio::task::spawn_blocking(move || lint::analyse(&snap, &lreq, as_of_us)).await?
    };

    let findings = {
        let _guard = state.write_lock.read().await;
        let page = analysis.page;
        tokio::task::spawn_blocking(move || {
            let conn = db.connect()?;
            lint::hydrate(&conn, page)
        })
        .await??
    };
    Ok(lint::response(
        &lreq,
        analysis.summary,
        findings,
        analysis.next_cursor,
    ))
}

/// Effective group scope for `knowledge_get_episodes` (issue #667): the deduplicated union of
/// `group_ids` (array or string; an explicit `[]` collapses to "all groups" like the other
/// `list_*` reads) and the legacy `group_id` alias (an empty string counts as absent).
/// `None` means every group.
fn episode_group_scope(p: &Value) -> Option<Vec<String>> {
    let mut out = extract_optional_group_ids(&p["group_ids"]).unwrap_or_default();
    if let Some(g) = p["group_id"].as_str().filter(|s| !s.is_empty()) {
        out.push(g.to_string());
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|g| seen.insert(g.clone()));
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

async fn handle_delete_episode(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let episode_uuid = req.params["episode_uuid"]
        .as_str()
        .unwrap_or("")
        .to_string();

    let db = load_db(&state)?;
    let state_c = Arc::clone(&state);
    let _guard = state.write_lock.write().await;
    tokio::task::spawn_blocking(move || -> Result<(), Error> {
        let conn = db.connect()?;
        // The request names no group_id, but this deletes exactly one episode in exactly one
        // group — unlike the genuinely multi-group FR-004-exempt sites, that group is knowable
        // by reading it before the delete runs, so the WAL flush below routes to it directly
        // rather than the default group's writer. A missing episode (already deleted, or a
        // bogus uuid) has no group to route to and no mutation to flush either — DEFAULT_GROUP_ID
        // is used only as a harmless fallback for that no-op case.
        let group_id = conn
            .get_episode_group_id(&episode_uuid)?
            .unwrap_or_else(|| DEFAULT_GROUP_ID.to_string());
        conn.remove_episode(&episode_uuid)?;
        let seq = wal_exec::wal_flush_ungrouped(&state_c, &group_id, conn.drain_mutations());
        wal_exec::advance_wal_position(&conn, &group_id, seq, &state_c);
        Ok(())
    })
    .await??;
    drop(_guard);

    Ok(json!({"status": "deleted"}))
}

async fn handle_get_nodes_by_group(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let group_ids = extract_optional_group_ids_preserve_empty(&req.params["group_ids"]);

    let db = load_db(&state)?;
    let _guard = state.write_lock.read().await;
    let nodes = tokio::task::spawn_blocking(move || {
        let conn = db.connect()?;
        let gid_refs: Option<Vec<&str>> = group_ids
            .as_ref()
            .map(|v| v.iter().map(String::as_str).collect());
        conn.get_entities_by_group_ids(gid_refs.as_deref())
    })
    .await??;
    drop(_guard);

    let count = nodes.len();
    Ok(json!({"nodes": nodes, "count": count}))
}

async fn handle_get_edges_by_group(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let group_ids = extract_optional_group_ids_preserve_empty(&req.params["group_ids"]);
    let belief = parse_belief_query(&req.params)?;

    let db = load_db(&state)?;
    let _guard = state.write_lock.read().await;
    let edges = tokio::task::spawn_blocking(move || {
        let conn = db.connect()?;
        let gid_refs: Option<Vec<&str>> = group_ids
            .as_ref()
            .map(|v| v.iter().map(String::as_str).collect());
        let edges = conn.get_edges_by_group_ids(gid_refs.as_deref())?;
        match &belief {
            Some(q) => apply_belief(&conn, edges, |e| e.uuid.as_str(), q),
            None => Ok(edges
                .into_iter()
                .map(|e| serde_json::to_value(e).unwrap_or(Value::Null))
                .collect()),
        }
    })
    .await??;
    drop(_guard);

    let count = edges.len();
    Ok(json!({"edges": edges, "count": count}))
}

async fn handle_get_edges_by_uuids(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let uuids: Vec<String> = req.params["uuids"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let belief = parse_belief_query(&req.params)?;

    let db = load_db(&state)?;
    let _guard = state.write_lock.read().await;
    let edges = tokio::task::spawn_blocking(move || {
        let conn = db.connect()?;
        let uuid_refs: Vec<&str> = uuids.iter().map(String::as_str).collect();
        let edges = conn.get_edges_by_uuids(&uuid_refs)?;
        match &belief {
            Some(q) => apply_belief(&conn, edges, |e| e.uuid.as_str(), q),
            None => Ok(edges
                .into_iter()
                .map(|e| serde_json::to_value(e).unwrap_or(Value::Null))
                .collect()),
        }
    })
    .await??;
    drop(_guard);

    let count = edges.len();
    Ok(json!({"edges": edges, "count": count}))
}

/// A required, non-empty string parameter.
fn required_uuid_param(p: &Value, key: &str) -> Result<String, Error> {
    match &p[key] {
        Value::String(s) if !s.is_empty() => Ok(s.clone()),
        Value::Null => Err(Error::Ipc(format!("{key} is required"))),
        _ => Err(Error::Ipc(format!("{key} must be a non-empty string"))),
    }
}

/// `knowledge_get_correction_changes` (issue #706, ADR-0706): the facts a superseded episode
/// supported that its replacement does not, and the reverse. Read-only: no write lock, no WAL.
async fn handle_get_correction_changes(
    req: &IpcRequest,
    state: Arc<AppState>,
) -> Result<Value, Error> {
    let episode_uuid = required_uuid_param(&req.params, "episode_uuid")?;

    let db = load_db(&state)?;
    let _guard = state.write_lock.read().await;
    let result = tokio::task::spawn_blocking(move || -> Result<Value, Error> {
        use crate::correction_reads as cr;
        let conn = db.connect()?;
        let ep = conn
            .get_episode_rows(std::slice::from_ref(&episode_uuid))?
            .remove(&episode_uuid)
            .ok_or_else(|| Error::Ipc(format!("episode '{episode_uuid}' not found")))?;
        if ep.superseded_at_us.is_none() {
            return Ok(cr::changes_not_superseded(&ep));
        }
        let pool = conn.get_episode_rows_by_name(&ep.group_id, &ep.name)?;
        let units = cr::revision_unit_uuids(&ep, &pool);
        let old = conn.get_edges_produced_by_episodes(&ep.group_id, &[episode_uuid])?;
        let new = conn.get_edges_produced_by_episodes(&ep.group_id, &units)?;
        let (removed, added) = cr::diff_facts(old, new);
        // A removed fact can still be supported by a live episode outside the replacement.
        let removed_uuids: Vec<String> = removed.iter().map(|e| e.uuid.clone()).collect();
        let rows = conn.get_edge_belief_rows(&removed_uuids)?;
        let producer_uuids: Vec<String> = rows
            .values()
            .flat_map(|r| r.episodes.iter().cloned())
            .collect();
        let producers = conn.get_episode_supersession(&producer_uuids)?;
        let still_believed: std::collections::HashSet<String> = rows
            .iter()
            .filter(|(_, r)| {
                crate::belief::belief_interval(r, &producers) == crate::belief::BeliefInterval::Open
            })
            .map(|(u, _)| u.clone())
            .collect();
        Ok(cr::changes_superseded(
            &ep,
            &units,
            &removed,
            &added,
            &still_believed,
        ))
    })
    .await??;
    drop(_guard);
    Ok(result)
}

/// `knowledge_get_affected_work` (issue #706, ADR-0706): for an edge no longer believed, the
/// episodes ingested inside its belief interval that mention either endpoint entity. Candidates
/// by entity overlap, not dependents. Read-only: no write lock, no WAL.
async fn handle_get_affected_work(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let edge_uuid = required_uuid_param(&req.params, "edge_uuid")?;

    let db = load_db(&state)?;
    let _guard = state.write_lock.read().await;
    let result = tokio::task::spawn_blocking(move || -> Result<Value, Error> {
        use crate::belief::{belief_interval, BeliefInterval};
        use crate::correction_reads as cr;
        let conn = db.connect()?;
        let edge = conn
            .get_relates_to_by_uuids(std::slice::from_ref(&edge_uuid))?
            .into_iter()
            .next()
            .ok_or_else(|| Error::Ipc(format!("edge '{edge_uuid}' not found")))?;
        let row = conn
            .get_edge_belief_rows(std::slice::from_ref(&edge_uuid))?
            .remove(&edge_uuid)
            .ok_or_else(|| Error::Ipc(format!("edge '{edge_uuid}' not found")))?;
        let producers = conn.get_episode_supersession(&row.episodes)?;
        let interval = belief_interval(&row, &producers);
        let candidates = match interval {
            BeliefInterval::Closed { t1_us, t2_us, .. } => {
                let endpoints: Vec<String> = [&edge.source_node_uuid, &edge.target_node_uuid]
                    .into_iter()
                    .filter(|u| !u.is_empty())
                    .cloned()
                    .collect();
                let mentioning = conn.get_mentioning_episodes(&edge.group_id, &endpoints)?;
                // The correction that closed the interval is not work done under the old belief,
                // and a split revision's earlier units are ingested before its final unit (T2):
                // exclude every unit of the revision that superseded each producer.
                let mut excluded = row.episodes.clone();
                for producer in conn.get_episode_rows(&row.episodes)?.values() {
                    if producer.superseded_by.is_some() {
                        let pool =
                            conn.get_episode_rows_by_name(&producer.group_id, &producer.name)?;
                        excluded.extend(cr::revision_unit_uuids(producer, &pool));
                    }
                }
                cr::filter_window(mentioning, t1_us, t2_us, &excluded)
            }
            _ => Vec::new(),
        };
        Ok(cr::affected_work_response(
            &edge.uuid,
            &edge.group_id,
            &interval,
            &candidates,
        ))
    })
    .await??;
    drop(_guard);
    Ok(result)
}

async fn handle_query_cypher(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let query = req.params["query"].as_str().unwrap_or("").to_string();

    let db = load_db(&state)?;
    let state_c = Arc::clone(&state);
    // Write lock required: this handler may execute mutations, and the WAL flush must
    // be serialized with all other write paths to preserve replay order.
    let _guard = state.write_lock.write().await;
    let rows = tokio::task::spawn_blocking(move || -> Result<Vec<Vec<String>>, Error> {
        let conn = db.connect()?;
        // Raw Cypher is passed directly to lbug with no param interpolation or value coercion.
        // User-supplied strings are never rewritten, so this path has no type-coercion surface
        // and is explicitly out of scope per Issue #170 FR-008.
        let rows = conn.cypher_query(&query)?;
        // Arbitrary Cypher carries no group attribution at all (FR-004): routes through the
        // default group's writer, a documented limitation rather than mutation-level tracking.
        // Its applied_seq advances uniformly with every other wal_flush_ungrouped caller (issue
        // #383 FR-006) — no per-caller exception for raw cypher's trust level.
        let seq = wal_exec::wal_flush_ungrouped(&state_c, DEFAULT_GROUP_ID, conn.drain_mutations());
        wal_exec::advance_wal_position(&conn, DEFAULT_GROUP_ID, seq, &state_c);
        // The raw-Cypher escape hatch bypasses the host-side `lookup_key` write path (issue
        // #221): a CREATE/SET/DELETE/etc. issued here can create, rename, or remove an Entity
        // row without `lookup_key` ever being set or updated. Unlike ADR-0038's in-process
        // `NameIndex`, there is no proactive rebuild to run here — `Entity.lookup_key`'s ART
        // index is a database-native structure lbug maintains automatically for whatever rows
        // do carry the column, and a row with a NULL/stale key degrades only the three
        // documented-acceptable call sites (FR-011) or self-heals on its next hit at the
        // authority call site (FR-010, `get_entity_by_name_ci_with_scan_fallback`).
        Ok(rows)
    })
    .await??;
    drop(_guard);

    Ok(json!({"rows": rows}))
}

async fn handle_build_indices(state: Arc<AppState>) -> Result<Value, Error> {
    let db = load_db(&state)?;
    let _guard = state.write_lock.write().await;
    // Preset to false before attempting the build: if spawn_blocking's join itself fails (e.g. a
    // panic), the early `?` return below must not leave a stale `true` from a prior successful
    // build in place.
    state.indices_built.store(false, Ordering::Release);
    let build_result = tokio::task::spawn_blocking(move || {
        let conn = db.connect()?;
        conn.build_indices_and_constraints()
    })
    .await?;
    drop(_guard);

    // Unconditional store of the real outcome (FR-006), before propagating any error — a prior
    // successful build's `true` must not survive this call's failure.
    state
        .indices_built
        .store(build_result.is_ok(), Ordering::Release);
    build_result?;
    Ok(json!({"status": "ok", "indices_built": true}))
}

// ── Tier 1b read handlers ─────────────────────────────────────────────────────

async fn handle_search_passages(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let p = &req.params;
    let query = p["query"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Ipc("query is required and must be non-empty".to_string()))?
        .to_string();
    let num_results = (p["num_results"].as_u64().unwrap_or(10) as usize).clamp(1, 100);
    let min_score = p["min_score"]
        .as_f64()
        .unwrap_or_else(crate::search_config::default_min_score)
        .clamp(0.0, 1.0);
    let group_ids = extract_optional_group_ids(&p["group_ids"]);
    let origins = crate::origin::parse_origins_param(p)?;
    // Retrieval mode (issue #789, FR-003): an unknown or non-string value is a validation error,
    // never silently ignored. Omitted ⇒ the configured default (`LCG_PASSAGE_SEARCH_MODE`).
    let mode = match p.get("mode").filter(|v| !v.is_null()) {
        None => search::PassageSearchMode::default_from_env(),
        Some(v) => v
            .as_str()
            .ok_or_else(|| Error::Ipc("mode must be a string".to_string()))?
            .parse::<search::PassageSearchMode>()
            .map_err(Error::Ipc)?,
    };
    // Belief-aware re-ranking (issues #789, #806): derived pages rank below the primary note they
    // cite, and superseded passages below their successor. On by default in both modes. An
    // explicit request value wins, then `LCG_PASSAGE_BELIEF_AWARE`, then `true`. Opting out routes
    // to the untouched raw paths, so the output is byte-for-byte the pre-#806 one.
    let belief_request = match p.get("belief_aware").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => Some(
            v.as_bool()
                .ok_or_else(|| Error::Ipc("belief_aware must be a boolean".to_string()))?,
        ),
    };
    let belief =
        search::resolve_belief_aware(belief_request, search::belief_aware_default_from_env());

    // Caller-supplied variants (issue #802). Validated before any embedding; empty means the
    // unchanged single-query path. Variants run the request's full pipeline (`mode`,
    // `belief_aware`), with belief-aware ranking applied once after fusion.
    let variants = crate::query_variants::parse_query_variants(&p["queries"], &query)?;

    // Optional stages (issue #796). A call that opts in to neither — and a workspace that has not
    // made rerank its default — takes the original path below, untouched.
    let stages = state.search_stages.load_full();
    let rerank_requested = optional_bool_param(&p["rerank"], "rerank")?
        .unwrap_or_else(|| stages.as_ref().is_some_and(|s| s.config.rerank_default));
    let expand_requested = optional_bool_param(&p["expand"], "expand")?.unwrap_or(false);
    if rerank_requested || expand_requested {
        let default_n = stages
            .as_ref()
            .map_or(crate::search_stages::DEFAULT_RERANK_CANDIDATES, |s| {
                s.config.rerank_candidates
            });
        // Present means a non-negative integer, and an explicit `null` is rejected too; only an
        // absent key takes the configured default. (Unlike `rerank` / `expand`, where `null` means
        // "not specified".)
        let requested_n = match p.get("rerank_candidates") {
            None => default_n,
            Some(v) => v.as_u64().map(|n| n as usize).ok_or_else(|| {
                Error::Ipc("rerank_candidates must be a non-negative integer".to_string())
            })?,
        };
        let n = requested_n.clamp(1, crate::search_stages::MAX_RERANK_CANDIDATES);
        if n != requested_n {
            eprintln!(
                "liminis-context-graph: rerank_candidates={requested_n} is outside 1..={}; using {n}",
                crate::search_stages::MAX_RERANK_CANDIDATES
            );
        }
        let first_stage = staged_first_stage(
            Arc::clone(&state),
            group_ids,
            min_score,
            origins,
            mode,
            belief,
            query.clone(),
            variants.clone(),
        );
        let outcome = crate::staged_search::search_passages_staged(
            load_db(&state)?,
            stages,
            &query,
            crate::staged_search::StagedRequest {
                num_results,
                rerank_candidates: rerank_requested.then_some(n),
                expand: expand_requested,
            },
            first_stage,
        )
        .await?;
        let count = outcome.passages.len();
        let mut resp = json!({ "passages": outcome.passages, "count": count });
        if let Some(r) = &outcome.rerank {
            resp["rerank"] = r.to_json("candidates");
        }
        if let Some(e) = &outcome.expansion {
            resp["expansion"] = e.to_json("variants");
        }
        return Ok(resp);
    }

    let run = |state: Arc<AppState>| {
        let query = query.clone();
        let variants = variants.clone();
        let group_ids = group_ids.clone();
        let origins = origins.clone();
        async move {
            let db = load_db(&state)?;
            let embedder = Arc::clone(&state.embedder);
            if !variants.is_empty() {
                return search::search_passages_variants(
                    db,
                    embedder,
                    &query,
                    &variants,
                    group_ids,
                    num_results,
                    min_score,
                    origins,
                    mode,
                    belief,
                )
                .await;
            }
            match mode {
                search::PassageSearchMode::Vector if !belief => {
                    search::search_passages(
                        db,
                        embedder,
                        &query,
                        group_ids,
                        num_results,
                        min_score,
                        origins,
                    )
                    .await
                }
                search::PassageSearchMode::Vector => {
                    search::search_passages_vector_belief(
                        db,
                        embedder,
                        &query,
                        group_ids,
                        num_results,
                        min_score,
                        origins,
                    )
                    .await
                }
                search::PassageSearchMode::Hybrid => {
                    search::search_passages_hybrid(
                        db,
                        embedder,
                        &query,
                        group_ids,
                        num_results,
                        min_score,
                        origins,
                        belief,
                    )
                    .await
                }
            }
        }
    };

    let passages = match run(Arc::clone(&state)).await {
        Ok(p) => p,
        Err(e) if is_missing_index_error(&e) => {
            if !state.indices_built.load(Ordering::Acquire) {
                build_indices_once(&state).await?;
                run(Arc::clone(&state)).await.map_err(|e2| {
                    if is_missing_index_error(&e2) {
                        Error::Ipc(MISSING_INDEX_USER_MSG.to_string())
                    } else {
                        e2
                    }
                })?
            } else {
                return Err(Error::Ipc(MISSING_INDEX_USER_MSG.to_string()));
            }
        }
        Err(e) => return Err(e),
    };

    let count = passages.len();
    Ok(json!({ "passages": passages, "count": count }))
}

/// Optional boolean request parameter: absent/null ⇒ `None`; any non-boolean is an error.
fn optional_bool_param(v: &Value, name: &str) -> Result<Option<bool>, Error> {
    match v {
        Value::Null => Ok(None),
        Value::Bool(b) => Ok(Some(*b)),
        _ => Err(Error::Ipc(format!("{name} must be a boolean"))),
    }
}

/// One first-stage passage search for the staged path (issue #796), with the same
/// missing-index self-heal as the default path in [`handle_search_passages`].
#[allow(clippy::too_many_arguments)]
fn staged_first_stage(
    state: Arc<AppState>,
    group_ids: Option<Vec<String>>,
    min_score: f64,
    origins: Option<Vec<crate::origin::Origin>>,
    mode: search::PassageSearchMode,
    belief: bool,
    original_query: String,
    caller_variants: Vec<crate::query_variants::Variant>,
) -> crate::staged_search::FirstStageFn {
    Arc::new(move |query, role, n| {
        let state = Arc::clone(&state);
        let group_ids = group_ids.clone();
        let origins = origins.clone();
        let original_query = original_query.clone();
        let caller_variants = caller_variants.clone();
        Box::pin(async move {
            let run = |state: &Arc<AppState>| {
                let db = load_db(state);
                let embedder = Arc::clone(&state.embedder);
                let (query, group_ids, origins) =
                    (query.clone(), group_ids.clone(), origins.clone());
                let (original_query, caller_variants) =
                    (original_query.clone(), caller_variants.clone());
                async move {
                    let db = db?;
                    // A hypothetical-answer variant is embedded as a `Document`, which only the
                    // vector search supports; every `Query`-role search (the original query and
                    // the lexical / semantic variants) follows the call's retrieval mode, so a
                    // hybrid workspace keeps its BM25 leg under the staged path too.
                    if role == EmbedRole::Document {
                        return search::search_passages_with_role(
                            db, embedder, &query, role, group_ids, n, min_score, origins,
                        )
                        .await;
                    }
                    // Caller-supplied `queries` (issue #802) belong to the user's own query: that one
                    // search runs the weighted-RRF variants pipeline, and the LLM expansion
                    // variants (issue #796) are single queries searched as before.
                    if !caller_variants.is_empty() && query == original_query {
                        return search::search_passages_variants(
                            db,
                            embedder,
                            &query,
                            &caller_variants,
                            group_ids,
                            n,
                            min_score,
                            origins,
                            mode,
                            belief,
                        )
                        .await;
                    }
                    match mode {
                        search::PassageSearchMode::Vector if !belief => {
                            search::search_passages(
                                db, embedder, &query, group_ids, n, min_score, origins,
                            )
                            .await
                        }
                        search::PassageSearchMode::Vector => {
                            search::search_passages_vector_belief(
                                db, embedder, &query, group_ids, n, min_score, origins,
                            )
                            .await
                        }
                        search::PassageSearchMode::Hybrid => {
                            search::search_passages_hybrid(
                                db, embedder, &query, group_ids, n, min_score, origins, belief,
                            )
                            .await
                        }
                    }
                }
            };
            match run(&state).await {
                Ok(p) => Ok(p),
                Err(e) if is_missing_index_error(&e) => {
                    // Unlike the default path, several first-stage searches (the original query
                    // and each expansion variant) run concurrently here, so another one may
                    // have built the indices between our failure and this check. Always go
                    // through `build_indices_once` (it double-checks under the write lock and
                    // is a no-op once built), then retry once; the error is final only if the
                    // retry still reports a missing index.
                    build_indices_once(&state).await?;
                    run(&state).await.map_err(|e2| {
                        if is_missing_index_error(&e2) {
                            Error::Ipc(MISSING_INDEX_USER_MSG.to_string())
                        } else {
                            e2
                        }
                    })
                }
                Err(e) => Err(e),
            }
        })
    })
}

async fn handle_list_entities(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let p = &req.params;
    let num_results_raw = p["num_results"].as_i64().unwrap_or(500);
    if num_results_raw <= 0 {
        return Err(Error::Ipc("num_results must be > 0".to_string()));
    }
    let num_results = num_results_raw as usize;
    let group_ids = extract_optional_group_ids(&p["group_ids"]);
    // Optional kind filter (issue #615): omitted ⇒ all kinds.
    let kind = optional_kind_param(&p["kind"])?;
    // Paging / projection / prefix filter (issue #667).
    use crate::read_page as rp;
    let opts = rp::parse_read_opts(p, rp::ENTITY_FIELDS)?;
    let shape = rp::shape_hash(
        rp::ENTITIES_TAG,
        group_ids.as_deref(),
        kind.as_deref(),
        opts.name_prefix
            .as_deref()
            .map(str::to_lowercase)
            .as_deref(),
    );
    let after_uuid: Option<String> = match opts.cursor.as_deref() {
        None => None,
        Some(c) => {
            let pos = rp::decode_cursor(c, rp::ENTITIES_TAG, &shape)?;
            match pos["uuid"].as_str() {
                Some(u) => Some(u.to_string()),
                None => return Err(Error::Ipc("invalid cursor: malformed".to_string())),
            }
        }
    };
    // The enrichment pass only feeds these two fields; skip it when they are projected away.
    let needs_enrichment = opts.fields.as_ref().is_none_or(|f| {
        f.iter()
            .any(|n| n == "episode_uuids" || n == "source_descriptions")
    });

    let name_prefix = opts.name_prefix.clone();
    let db = load_db(&state)?;
    let _guard = state.write_lock.read().await;
    let (nodes, has_more) = tokio::task::spawn_blocking(move || {
        let conn = db.connect()?;
        let gid_refs: Vec<&str> = group_ids
            .as_deref()
            .map(|v| v.iter().map(String::as_str).collect())
            .unwrap_or_default();
        let gid_slice = group_ids.as_deref().map(|_| gid_refs.as_slice());
        // Fetch one extra row to learn whether another page exists.
        let mut nodes = conn.list_entities_page(
            gid_slice,
            num_results.saturating_add(1),
            kind.as_deref(),
            name_prefix.as_deref(),
            after_uuid.as_deref(),
        )?;
        let has_more = nodes.len() > num_results;
        nodes.truncate(num_results);
        if needs_enrichment {
            let uuid_owned: Vec<String> = nodes.iter().map(|n| n.uuid.clone()).collect();
            let uuid_refs: Vec<&str> = uuid_owned.iter().map(String::as_str).collect();
            let mut ep_info = conn
                .get_episode_info_for_entities(&uuid_refs, gid_slice)
                .unwrap_or_default();
            for node in &mut nodes {
                if let Some((ep_uuids, src_descs)) = ep_info.remove(&node.uuid) {
                    node.episode_uuids = ep_uuids;
                    node.source_descriptions = src_descs;
                }
            }
        }
        Ok::<_, crate::error::Error>((nodes, has_more))
    })
    .await??;
    drop(_guard);

    let next_cursor = if has_more {
        nodes
            .last()
            .map(|n| rp::encode_cursor(rp::ENTITIES_TAG, &shape, json!({ "uuid": n.uuid })))
    } else {
        None
    };
    let count = nodes.len();
    let nodes: Vec<Value> = nodes
        .into_iter()
        .map(|n| {
            let item = serde_json::to_value(n).unwrap_or(Value::Null);
            match &opts.fields {
                Some(fields) => rp::project(item, fields),
                None => item,
            }
        })
        .collect();
    if opts.paged {
        Ok(json!({ "nodes": nodes, "count": count, "next_cursor": next_cursor }))
    } else {
        Ok(json!({ "nodes": nodes, "count": count }))
    }
}

async fn handle_list_relationships(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let p = &req.params;
    let num_results_raw = p["num_results"].as_i64().unwrap_or(1000);
    if num_results_raw <= 0 {
        return Err(Error::Ipc("num_results must be > 0".to_string()));
    }
    let num_results = num_results_raw as usize;
    let group_ids = extract_optional_group_ids(&p["group_ids"]);
    let belief = parse_belief_query(p)?;
    let fetch = if belief.as_ref().is_some_and(|b| b.filter) {
        num_results.saturating_mul(BELIEF_OVERFETCH)
    } else {
        num_results
    };

    let db = load_db(&state)?;
    let _guard = state.write_lock.read().await;
    let facts = tokio::task::spawn_blocking(move || {
        let conn = db.connect()?;
        let gid_refs: Vec<&str> = group_ids
            .as_deref()
            .map(|v| v.iter().map(String::as_str).collect())
            .unwrap_or_default();
        let gid_slice = group_ids.as_deref().map(|_| gid_refs.as_slice());
        let mut facts = conn.list_relationships(gid_slice, fetch)?;
        let entity_uuids_owned = edge_endpoint_uuids(&facts);
        let entity_uuid_refs: Vec<&str> = entity_uuids_owned.iter().map(String::as_str).collect();
        let ep_info = conn
            .get_episode_info_for_entities(&entity_uuid_refs, gid_slice)
            .unwrap_or_default();
        for edge in &mut facts {
            enrich_edge_from_entity_ep_info(edge, &ep_info);
        }
        let mut facts: Vec<Value> = match &belief {
            Some(q) => {
                let mut v = apply_belief(&conn, facts, |e| e.uuid.as_str(), q)?;
                v.truncate(num_results);
                v
            }
            None => facts
                .into_iter()
                .map(|e| serde_json::to_value(e).unwrap_or(Value::Null))
                .collect(),
        };
        attach_edge_provenance(&conn, &mut facts)?;
        Ok::<_, crate::error::Error>(facts)
    })
    .await??;
    drop(_guard);

    let count = facts.len();
    Ok(json!({ "edges": facts, "count": count }))
}

// ── knowledge_get_ontology / knowledge_walk (issue #820, ADR-0820) ────────────

/// Builds the `knowledge_get_ontology` view of an effective ontology. This is the one place that
/// maps the in-memory `Ontology` to the wire shape. Signatures are the declared
/// `source_types`/`target_types` lists, alongside `inverse_aliases` and `symmetric` (#816).
///
/// `extract: false` (assert-only) types are omitted unless `include_asserted`. `ontology_hash`
/// is the semantic [`crate::ontology::content_hash`] of the *whole* ontology (`"none"` when there
/// is none) — independent of `include_asserted` — so a client can verify which ontology the
/// service actually loaded (#881).
fn ontology_view(onto: Option<&crate::ontology::Ontology>, include_asserted: bool) -> Value {
    let Some(o) = onto else {
        return json!({
            "has_ontology": false,
            "mode": "free-form",
            "ontology_hash": crate::ontology::content_hash(None),
            "entity_types": [],
            "entity_type_count": 0,
            "relation_types": [],
            "relation_type_count": 0,
        });
    };
    let entity_types: Vec<Value> = o
        .entity_types
        .iter()
        .filter(|t| include_asserted || t.extract)
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "parent": t.parent,
                "identity": t.identity,
                "extract": t.extract,
                "short_name_resolution": t.short_name_resolution,
            })
        })
        .collect();
    let relation_types: Vec<Value> = o
        .relation_types
        .iter()
        .filter(|r| include_asserted || r.extract)
        .map(|r| {
            json!({
                "name": r.name,
                "description": r.description,
                "source_type": r.source_types,
                "target_type": r.target_types,
                "inverse_aliases": r.inverse_aliases,
                "symmetric": r.symmetric,
                "aliases": r.aliases,
                "keywords": r.keywords,
                "extract": r.extract,
                "literal_object": r.literal_object,
                "literal_target": r.literal_target,
            })
        })
        .collect();
    json!({
        "has_ontology": true,
        "mode": o.mode.to_string(),
        "ontology_hash": crate::ontology::content_hash(Some(o)),
        "entity_type_count": entity_types.len(),
        "entity_types": entity_types,
        "relation_type_count": relation_types.len(),
        "relation_types": relation_types,
    })
}

/// `knowledge_get_ontology`: the effective ontology of a group (group file → workspace → none),
/// as a planning menu for `knowledge_walk`. Read-only.
async fn handle_get_ontology(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let p = &req.params;
    let group_id = p["group_id"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(DEFAULT_GROUP_ID)
        .to_string();
    let include_asserted = match &p["include_asserted"] {
        Value::Null => false,
        Value::Bool(b) => *b,
        _ => return Err(Error::Ipc("include_asserted must be a boolean".to_string())),
    };
    let onto = state.peek_or_load_ontology(&group_id);
    let mut v = ontology_view(onto.as_deref(), include_asserted);
    v["group_id"] = json!(group_id);
    v["include_asserted"] = json!(include_asserted);
    Ok(v)
}

/// `Db`-backed [`crate::walk::WalkGraph`]: batched incident-edge reads (no `LIMIT`, group
/// filtered) and entity lookups.
struct DbWalkGraph<'a, 'db> {
    conn: &'a db::Conn<'db>,
    group_ids: Vec<String>,
}

impl crate::walk::WalkGraph for DbWalkGraph<'_, '_> {
    fn incident_edges(
        &self,
        frontier: &[String],
        include_invalidated: bool,
    ) -> Result<Vec<RelatesToEdge>, Error> {
        let gids: Vec<&str> = self.group_ids.iter().map(String::as_str).collect();
        let mut out: Vec<RelatesToEdge> = Vec::new();
        for chunk in frontier.chunks(200) {
            out.extend(
                self.conn
                    .get_walk_edges(chunk, Some(&gids), include_invalidated)?,
            );
        }
        // An edge whose endpoints fall in different chunks is returned by both calls; keep one.
        let mut seen = std::collections::HashSet::new();
        out.retain(|e| seen.insert(e.uuid.clone()));
        Ok(out)
    }

    fn entities(&self, uuids: &[String]) -> Result<Vec<EntityRow>, Error> {
        let mut out = Vec::new();
        for chunk in uuids.chunks(200) {
            out.extend(self.conn.get_entities_by_uuids(chunk)?);
        }
        Ok(out)
    }

    /// Live episodes only (#860): `EpisodeSupersession::live_at(now)` — the predicate belief,
    /// search and rerank use — so a superseded, pending-revision or hard-deleted episode is
    /// absent from the result.
    fn live_episode_sources(
        &self,
        uuids: &[String],
    ) -> Result<std::collections::HashMap<String, crate::walk::EpisodeSource>, Error> {
        let now_us = chrono::Utc::now().timestamp_micros();
        let mut out = std::collections::HashMap::new();
        for chunk in uuids.chunks(200) {
            for (uuid, p) in self.conn.get_episode_provenance(chunk)? {
                if p.supersession.live_at(now_us) {
                    out.insert(
                        uuid,
                        crate::walk::EpisodeSource {
                            group_id: p.supersession.group_id,
                            source_file: p.source_file,
                            source_description: p.source_description,
                        },
                    );
                }
            }
        }
        Ok(out)
    }

    fn mentioning_episodes(
        &self,
        entity_uuids: &[String],
        group_ids: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<String>>, Error> {
        let gids: Vec<&str> = group_ids.iter().map(String::as_str).collect();
        let mut out: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for chunk in entity_uuids.chunks(200) {
            let refs: Vec<&str> = chunk.iter().map(String::as_str).collect();
            let info = self
                .conn
                .get_episode_info_for_entities(&refs, Some(&gids))?;
            for (ent, (eps, _)) in info {
                out.entry(ent).or_default().extend(eps);
            }
        }
        Ok(out)
    }
}

/// Resolves `start` to every matching entity: a UUID-shaped string is tried as an entity uuid
/// first (within `group_ids`), then — or if it is not UUID-shaped — as a name in every listed
/// group across all kinds (unlike `knowledge_resolve_entity`, an ambiguous name is not an error:
/// the walk starts from every match). `Merged` tombstones are followed to their canonical.
fn resolve_walk_start(
    conn: &db::Conn<'_>,
    group_ids: &[String],
    start: &str,
) -> Result<Vec<EntityRow>, Error> {
    let mut found: Vec<EntityRow> = Vec::new();
    if Uuid::parse_str(start).is_ok() {
        found = conn
            .get_entities_by_uuids(&[start.to_string()])?
            .into_iter()
            .filter(|e| group_ids.contains(&e.group_id))
            .collect();
    }
    if found.is_empty() {
        for gid in group_ids {
            found.extend(conn.resolve_entities_by_name_any_kind(start, gid)?);
        }
    }
    let mut out: Vec<EntityRow> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for e in found {
        let e = if e.labels.iter().any(|l| l == "Merged") {
            match cross_group::follow_merged_into_chain(conn, &e.group_id.clone(), e)? {
                Some(c) => c,
                None => continue,
            }
        } else {
            e
        };
        if seen.insert(e.uuid.clone()) {
            out.push(e);
        }
    }
    Ok(out)
}

/// `knowledge_walk`: executes a caller-planned typed walk (see [`crate::walk`]). Read-only; makes
/// no LLM call (it only embeds the hop phrases and `query`).
async fn handle_walk(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    use crate::walk;
    let p = &req.params;
    let group_ids = extract_optional_group_ids(&p["group_ids"])
        .unwrap_or_else(|| vec![DEFAULT_GROUP_ID.to_string()]);
    // Pure param parsing and shape validation live in `walk::parse_request`, so a caller that
    // builds walk requests (lcg-eval graph-qa, #821) can check them with the same code.
    let walk::ParsedWalkRequest { start, mut plan } = walk::parse_request(p)?;
    let (mode, direction_mode) = (plan.mode, plan.direction_mode);

    // Embed the hop phrases and the query (query-side instruction). An embedder failure is an
    // explicit error, never a walk over zero vectors.
    let mut hop_embs = Vec::with_capacity(plan.hops.len());
    for h in &plan.hops {
        hop_embs.push(state.embedder.embed(&h.phrase, EmbedRole::Query).await?);
    }
    let query_emb = match plan.query.as_deref() {
        Some(q) if plan.answer_type.is_some() => {
            Some(state.embedder.embed(q, EmbedRole::Query).await?)
        }
        _ => None,
    };
    let embeddings = walk::WalkEmbeddings {
        hops: hop_embs,
        query: query_emb,
    };

    // One effective ontology per walked group: `signature_mismatch` is checked against the
    // ontology of each edge's own group.
    let ontologies: std::collections::HashMap<String, Option<Arc<crate::ontology::Ontology>>> =
        group_ids
            .iter()
            .map(|g| (g.clone(), state.peek_or_load_ontology(g)))
            .collect();
    let db = load_db(&state)?;
    let _guard = state.write_lock.read().await;
    let gids = group_ids.clone();
    let start_name = start.clone();
    let result = tokio::task::spawn_blocking(move || {
        let conn = db.connect()?;
        let starts = resolve_walk_start(&conn, &gids, &start_name)?;
        if starts.is_empty() {
            return Ok::<_, Error>(None);
        }
        plan.start = starts.iter().map(|e| e.uuid.clone()).collect();
        let graph = DbWalkGraph {
            conn: &conn,
            group_ids: gids,
        };
        let resolve = |gid: &str| ontologies.get(gid).and_then(|o| o.as_deref());
        let outcome = walk::run_with_ontologies(&graph, &resolve, &plan, &embeddings)?;
        Ok(Some((starts, outcome)))
    })
    .await??;
    drop(_guard);

    let (starts, outcome) = match result {
        Some(r) => r,
        None => {
            return Ok(json!({
                "found": false,
                "start": start,
                "message": format!(
                    "start {start:?} did not resolve to any entity in group(s) {group_ids:?}"
                ),
                "start_entities": [],
                "start_entity_count": 0,
                "hops": [],
                "fallbacks": walk::WalkFallbacks::default(),
                "completion_hop_ran": false,
                "dead_end_at": null,
                "facts_text": "",
            }));
        }
    };
    let start_entities: Vec<Value> = starts
        .iter()
        .map(|e| {
            json!({
                "uuid": e.uuid,
                "name": e.name,
                "type": walk::primary_type(&e.labels),
                "group_id": e.group_id,
            })
        })
        .collect();
    let hops: Vec<Value> = outcome
        .hops
        .iter()
        .map(|h| {
            json!({
                "hop": h.hop,
                "completion": h.completion,
                "candidate_count": h.candidate_count,
                "count": h.edges.len(),
                "edges": h.edges,
            })
        })
        .collect();
    Ok(json!({
        "found": true,
        "start": start,
        "group_ids": group_ids,
        "mode": mode,
        "direction_mode": direction_mode,
        "start_entity_count": start_entities.len(),
        "start_entities": start_entities,
        "hops": hops,
        "fallbacks": outcome.fallbacks,
        "completion_hop_ran": outcome.completion_hop_ran,
        "dead_end_at": outcome.dead_end_at,
        "facts_text": outcome.facts_text,
    }))
}

async fn handle_get_entity_neighbors(
    req: &IpcRequest,
    state: Arc<AppState>,
) -> Result<Value, Error> {
    let p = &req.params;
    let entity_uuid = p["entity_uuid"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Ipc("entity_uuid is required".to_string()))?
        .to_string();
    let num_results = p["num_results"].as_u64().unwrap_or(50) as usize;
    let group_ids = extract_optional_group_ids(&p["group_ids"]);
    let belief = parse_belief_query(p)?;
    let fetch = if belief.as_ref().is_some_and(|b| b.filter) {
        num_results.saturating_mul(BELIEF_OVERFETCH)
    } else {
        num_results
    };

    let db = load_db(&state)?;
    let _guard = state.write_lock.read().await;
    let (edges, nodes) = tokio::task::spawn_blocking(move || {
        let conn = db.connect()?;
        let gid_refs: Vec<&str> = group_ids
            .as_deref()
            .map(|v| v.iter().map(String::as_str).collect())
            .unwrap_or_default();
        let gid_slice = group_ids.as_deref().map(|_| gid_refs.as_slice());
        let (mut edges, neighbor_uuids) =
            conn.get_entity_neighbors(&entity_uuid, gid_slice, fetch)?;
        let mut nodes = conn.get_entities_by_uuids(&neighbor_uuids)?;
        // Collect all entity UUIDs: neighbor nodes + edge endpoints (for edge enrichment).
        let mut all_entity_uuids_owned = edge_endpoint_uuids(&edges);
        let mut seen: std::collections::HashSet<String> =
            all_entity_uuids_owned.iter().cloned().collect();
        for n in &nodes {
            if seen.insert(n.uuid.clone()) {
                all_entity_uuids_owned.push(n.uuid.clone());
            }
        }
        let all_entity_uuid_refs: Vec<&str> =
            all_entity_uuids_owned.iter().map(String::as_str).collect();
        let ep_info = conn
            .get_episode_info_for_entities(&all_entity_uuid_refs, gid_slice)
            .unwrap_or_default();
        for node in &mut nodes {
            if let Some((ep_uuids, src_descs)) = ep_info.get(&node.uuid) {
                node.episode_uuids = ep_uuids.clone();
                node.source_descriptions = src_descs.clone();
            }
        }
        for edge in &mut edges {
            enrich_edge_from_entity_ep_info(edge, &ep_info);
        }
        let mut edges: Vec<Value> = match &belief {
            Some(q) => {
                let mut v = apply_belief(&conn, edges, |e| e.uuid.as_str(), q)?;
                v.truncate(num_results);
                v
            }
            None => edges
                .into_iter()
                .map(|e| serde_json::to_value(e).unwrap_or(Value::Null))
                .collect(),
        };
        attach_edge_provenance(&conn, &mut edges)?;
        Ok::<_, crate::error::Error>((edges, nodes))
    })
    .await??;
    drop(_guard);

    let center_uuid = p["entity_uuid"].as_str().unwrap_or("").to_string();
    let node_count = nodes.len();
    let edge_count = edges.len();
    Ok(json!({
        "center_uuid": center_uuid,
        "nodes": nodes,
        "edges": edges,
        "count": node_count,
        "node_count": node_count,
        "edge_count": edge_count,
    }))
}

async fn handle_get_entities_by_source(
    req: &IpcRequest,
    state: Arc<AppState>,
) -> Result<Value, Error> {
    let p = &req.params;
    let source = p["source"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Ipc("source is required and must be non-empty".to_string()))?
        .to_string();
    let num_results = p["num_results"].as_u64().unwrap_or(100) as usize;
    let group_ids = extract_optional_group_ids(&p["group_ids"]);

    let db = load_db(&state)?;
    let _guard = state.write_lock.read().await;
    let nodes = tokio::task::spawn_blocking(move || {
        let conn = db.connect()?;
        let gid_refs: Vec<&str> = group_ids
            .as_deref()
            .map(|v| v.iter().map(String::as_str).collect())
            .unwrap_or_default();
        let gid_slice = group_ids.as_deref().map(|_| gid_refs.as_slice());
        let mut nodes = conn.get_entities_by_source(&source, gid_slice, num_results)?;
        let uuid_owned: Vec<String> = nodes.iter().map(|n| n.uuid.clone()).collect();
        let uuid_refs: Vec<&str> = uuid_owned.iter().map(String::as_str).collect();
        let mut ep_info = conn
            .get_episode_info_for_entities(&uuid_refs, gid_slice)
            .unwrap_or_default();
        for node in &mut nodes {
            if let Some((ep_uuids, src_descs)) = ep_info.remove(&node.uuid) {
                node.episode_uuids = ep_uuids;
                node.source_descriptions = src_descs;
            }
        }
        Ok::<_, crate::error::Error>(nodes)
    })
    .await??;
    drop(_guard);

    let source_val = p["source"].as_str().unwrap_or("").to_string();
    let count = nodes.len();
    Ok(json!({ "source": source_val, "nodes": nodes, "count": count }))
}

/// Deletes all Episodic nodes matching source_file, scoped to the required `group_ids`
/// (issue #406 — an unscoped, all-groups delete is rejected outright). Orphaned entities are
/// reported and optionally pruned, as in [`handle_delete_chunk_episode`] (issue #859).
async fn handle_delete_by_source(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let p = &req.params;
    let source_file = p["source_file"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Ipc("source_file is required and must be non-empty".to_string()))?
        .to_string();

    let group_ids_owned = extract_required_group_ids(&p["group_ids"])?;
    let prune_orphans = prune_orphans_param(p)?;

    let db = load_db(&state)?;
    let state_c = Arc::clone(&state);
    let _guard = state.write_lock.write().await;
    let outcome =
        tokio::task::spawn_blocking(move || -> Result<crate::db::DeleteOutcome, Error> {
            let conn = db.connect()?;
            let gid_refs: Vec<&str> = group_ids_owned.iter().map(String::as_str).collect();
            let mut outcome =
                conn.remove_episodes_by_source(&source_file, &gid_refs, prune_orphans)?;
            let grouped = std::mem::take(&mut outcome.grouped);
            // Each affected group's own deletions are already bucketed by the group whose data they
            // actually modified (issue #402, following ADR-0385's precedent for
            // handle_delete_by_group) — flush each bucket to its own group's writer, never the
            // default group's, so a group-scoped rebuild of any named group sees its own deletion on
            // its own WAL stream.
            for (group_id, mutations) in grouped {
                let seq = wal_exec::wal_flush_ungrouped(&state_c, &group_id, mutations);
                wal_exec::advance_wal_position(&conn, &group_id, seq, &state_c);
            }
            Ok(outcome)
        })
        .await??;
    drop(_guard);

    let mut resp = json!({
        "success": true,
        "source_file": req.params["source_file"],
        "deleted_count": outcome.uuids.len(),
        "deleted_uuids": outcome.uuids,
    });
    add_orphan_fields(
        &mut resp,
        outcome.orphaned_entity_uuids,
        outcome.pruned_entity_count,
        outcome.pruned_edge_count,
    );
    Ok(resp)
}

/// Optional `prune_orphans` param of the hard deletes (issue #859): absent or null means `false`.
fn prune_orphans_param(p: &Value) -> Result<bool, Error> {
    match &p["prune_orphans"] {
        Value::Null => Ok(false),
        Value::Bool(b) => Ok(*b),
        _ => Err(Error::Ipc("prune_orphans must be a boolean".to_string())),
    }
}

/// Adds the orphan-report fields every hard delete returns (issue #859): the entities the delete
/// left with no mentioning episode, and how many entities / edges `prune_orphans` deleted (0 when
/// it was not requested).
fn add_orphan_fields(
    resp: &mut Value,
    orphans: Vec<String>,
    pruned_entities: usize,
    pruned_edges: usize,
) {
    resp["orphaned_entity_count"] = json!(orphans.len());
    resp["orphaned_entity_uuids"] = json!(orphans);
    resp["pruned_entity_count"] = json!(pruned_entities);
    resp["pruned_edge_count"] = json!(pruned_edges);
}

/// Deletes all Episodic nodes for the given chunk_id, scoped to the required `group_ids`
/// (issue #406 — an unscoped, all-groups delete is rejected outright).
///
/// Only the episode nodes are removed by default. Entities left with no mentioning episode are
/// *reported* as `orphaned_entity_uuids` (issue #859, ADR-0859) and stay in the graph; with
/// `prune_orphans: true` they are deleted in the same operation, together with the edges left
/// with no episodes.
async fn handle_delete_chunk_episode(
    req: &IpcRequest,
    state: Arc<AppState>,
) -> Result<Value, Error> {
    let p = &req.params;
    let chunk_id = p["chunk_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Ipc("chunk_id is required and must be non-empty".to_string()))?
        .to_string();

    let group_ids_owned = extract_required_group_ids(&p["group_ids"])?;
    let prune_orphans = prune_orphans_param(p)?;

    let db = load_db(&state)?;
    let state_c = Arc::clone(&state);
    let _guard = state.write_lock.write().await;
    let outcome =
        tokio::task::spawn_blocking(move || -> Result<crate::db::DeleteOutcome, Error> {
            let conn = db.connect()?;
            let gid_refs: Vec<&str> = group_ids_owned.iter().map(String::as_str).collect();
            let mut outcome =
                conn.remove_episodes_by_chunk_id(&chunk_id, &gid_refs, prune_orphans)?;
            let grouped = std::mem::take(&mut outcome.grouped);
            // Same rationale as handle_delete_by_source above (issue #402): each affected group's
            // own deletions are already bucketed by the group they actually modified — flush each
            // bucket to its own group's writer, never the default group's.
            for (group_id, mutations) in grouped {
                let seq = wal_exec::wal_flush_ungrouped(&state_c, &group_id, mutations);
                wal_exec::advance_wal_position(&conn, &group_id, seq, &state_c);
            }
            Ok(outcome)
        })
        .await??;
    drop(_guard);

    let mut resp = json!({
        "success": true,
        "chunk_id": req.params["chunk_id"],
        "deleted_count": outcome.uuids.len(),
        "deleted_uuids": outcome.uuids,
    });
    add_orphan_fields(
        &mut resp,
        outcome.orphaned_entity_uuids,
        outcome.pruned_entity_count,
        outcome.pruned_edge_count,
    );
    Ok(resp)
}

/// `knowledge_mark_chunk_removed` (issue #705, FR-004): records that a chunk no longer exists in
/// its document. Supersedes the chunk's live episodes in each of `group_ids` with reason
/// `chunk_removed` — the graph stops believing what they asserted, the episodes and the edges
/// they produced stay readable as history, and `valid_at` / `invalid_at` are never written.
/// Additive sibling of [`handle_delete_chunk_episode`], whose explicit-deletion contract is
/// unchanged. `group_ids` is required, as there (issue #406). Idempotent: already-superseded
/// episodes are not touched, so a repeat reports `superseded_count: 0`.
async fn handle_mark_chunk_removed(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let p = &req.params;
    let chunk_id = p["chunk_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Ipc("chunk_id is required and must be non-empty".to_string()))?
        .to_string();
    let group_ids_owned = extract_required_group_ids(&p["group_ids"])?;
    // The origin acting on the chunk (issue #752, FR-012). Absent means `primary`, so a client that
    // never sends it is never refused.
    let acting_origin =
        crate::origin::parse_origin_param(p)?.unwrap_or(crate::origin::Origin::Primary);

    // Counts as an in-flight chunk call so a concurrent identical resubmission does not take the
    // unchanged no-op and then have its episode removed under it (issue #858, ADR-0858).
    let _inflight: Vec<_> = group_ids_owned
        .iter()
        .map(|g| state.chunk_inflight_enter(g, &chunk_id).0)
        .collect();
    let db = load_db(&state)?;
    let state_c = Arc::clone(&state);
    let _guard = state.write_lock.write().await;
    let (superseded_uuids, superseded_at) =
        tokio::task::spawn_blocking(move || -> Result<(Vec<String>, String), Error> {
            let conn = db.connect()?;
            let gid_refs: Vec<&str> = group_ids_owned.iter().map(String::as_str).collect();
            let superseded_at = crate::db::ingested_at_or_now("");
            // A derived/answer removal must not end belief in a primary/external episode. Checked
            // for every group before the first mutation, so a refusal writes nothing.
            if !acting_origin.is_corroborating() {
                for gid in &gid_refs {
                    let live = conn.live_origins_for_chunk(&chunk_id, gid, &superseded_at)?;
                    if live.iter().any(|o| o.is_corroborating()) {
                        return Err(crate::origin::conflict(format!(
                            "chunk {chunk_id:?} in group {gid:?} has a live primary or external \
                             episode; a {:?} removal would end belief in it and is refused",
                            acting_origin.as_str()
                        )));
                    }
                }
            }
            let (uuids, grouped) =
                conn.supersede_chunk_episodes(&chunk_id, &gid_refs, &superseded_at)?;
            // Per-group attribution, as in `handle_delete_chunk_episode` (issue #402/#385).
            for (group_id, mutations) in grouped {
                let seq = wal_exec::wal_flush_ungrouped(&state_c, &group_id, mutations);
                wal_exec::advance_wal_position(&conn, &group_id, seq, &state_c);
            }
            Ok((uuids, superseded_at))
        })
        .await??;
    drop(_guard);

    Ok(json!({
        "success": true,
        "chunk_id": req.params["chunk_id"],
        "superseded_count": superseded_uuids.len(),
        "superseded_uuids": superseded_uuids,
        "superseded_at": superseded_at,
    }))
}

/// Optional `doc_id` param (issue #707): absent or null means none; otherwise a non-empty string.
fn optional_doc_id_param(v: &Value) -> Result<Option<String>, Error> {
    match v {
        Value::Null => Ok(None),
        Value::String(s) if !s.is_empty() => Ok(Some(s.clone())),
        _ => Err(Error::Ipc(
            "doc_id must be a non-empty string when provided".to_string(),
        )),
    }
}

/// Cap on the `changes` list of a `knowledge_stamp_origin` reply (the counts are always exact).
const STAMP_CHANGES_CAP: usize = 200;
/// Episodes per `SET` statement when stamping.
const STAMP_BATCH: usize = 500;

/// `knowledge_stamp_origin` (issue #752, ADR-0752): sets `origin` on **existing** episodes of one
/// group, selected by `source_path_prefix` and/or `attributes_kind` rules — the migration path for
/// a graph that predates origin. No extraction, no embedding. `dry_run` reports and writes nothing.
///
/// Idempotent (an episode already at its target is not rewritten), whole-document (an episode with
/// a `doc_id` pulls in its document, and conflicting origins for one document are refused), and
/// never retroactive: past supersessions and invalidations are not revisited. The statements are
/// uuid-keyed and fixed-valued, so WAL replay — including over an overlapping tail range — is
/// idempotent and a rebuild preserves the stamped origins.
async fn handle_stamp_origin(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let p = &req.params;
    let group_id = extract_required_group_id(&p["group_id"])?;
    let rules = crate::origin::parse_stamp_rules(p)?;
    let dry_run = match &p["dry_run"] {
        Value::Null => false,
        Value::Bool(b) => *b,
        _ => return Err(Error::Ipc("dry_run must be a boolean".to_string())),
    };

    let db = load_db(&state)?;
    let state_c = Arc::clone(&state);
    let gid = group_id.clone();
    let plan_and_write = move |write: bool| -> Result<crate::origin::StampPlan, Error> {
        let conn = db.connect()?;
        let inputs: Vec<crate::origin::StampInput> = conn
            .stamp_candidates(&gid)?
            .into_iter()
            .map(|c| crate::origin::StampInput {
                uuid: c.uuid,
                doc_id: c.doc_id,
                current: c.origin,
                source_description: c.source_description,
                attributes: c.attributes,
            })
            .collect();
        let plan = crate::origin::plan_stamp(&inputs, &rules)?;
        if write && !plan.changes.is_empty() {
            for origin in crate::origin::ALL {
                let uuids: Vec<String> = plan
                    .changes
                    .iter()
                    .filter(|c| c.to == origin)
                    .map(|c| c.uuid.clone())
                    .collect();
                for batch in uuids.chunks(STAMP_BATCH) {
                    conn.stamp_origin(batch, origin)?;
                }
            }
            let seq = wal_exec::wal_flush_ungrouped(&state_c, &gid, conn.drain_mutations());
            wal_exec::advance_wal_position(&conn, &gid, seq, &state_c);
        }
        Ok(plan)
    };

    let plan = if dry_run {
        let _guard = state.write_lock.read().await;
        tokio::task::spawn_blocking(move || plan_and_write(false)).await??
    } else {
        let _guard = state.write_lock.write().await;
        tokio::task::spawn_blocking(move || plan_and_write(true)).await??
    };

    let changed = plan.changes.len();
    let truncated = changed > STAMP_CHANGES_CAP;
    let changes: Vec<Value> = plan
        .changes
        .iter()
        .take(STAMP_CHANGES_CAP)
        .map(|c| {
            json!({
                "uuid": c.uuid,
                "doc_id": c.doc_id,
                "from": c.from.as_str(),
                "to": c.to.as_str(),
            })
        })
        .collect();
    Ok(json!({
        "success": true,
        "dry_run": dry_run,
        "group_id": group_id,
        "matched": plan.matched,
        "changed": changed,
        "unchanged": plan.matched - changed,
        "changes": changes,
        "truncated": truncated,
    }))
}

/// Identity as a reply object: only the kinds the move names.
fn move_identity_json(id: &crate::document::move_doc::Identity) -> Value {
    let mut o = serde_json::Map::new();
    if let Some(d) = &id.doc_id {
        o.insert("doc_id".into(), json!(d));
    }
    if let Some(p) = &id.source_path {
        o.insert("source_path".into(), json!(p));
    }
    Value::Object(o)
}

/// The refusal error of `knowledge_move_document`: stable `move_refused:` prefix, every
/// offending move with its index and code. Nothing was changed.
fn move_refused(refusals: &[crate::document::move_doc::Refusal]) -> Error {
    let detail = refusals
        .iter()
        .map(|r| format!("moves[{}] {}: {}", r.index, r.code, r.message))
        .collect::<Vec<_>>()
        .join("; ");
    Error::MoveRefused {
        message: format!(
            "move_refused: {} move(s) refused, nothing was changed: {detail}",
            refusals
                .iter()
                .map(|r| r.index)
                .collect::<std::collections::BTreeSet<_>>()
                .len()
        ),
        refusals: refusals
            .iter()
            .map(crate::document::move_doc::Refusal::to_json)
            .collect(),
    }
}

/// Plans a move batch against the group's current episodes and the destinations' footprints
/// (refusals classified).
fn plan_move_batch(
    conn: &crate::db::Conn<'_>,
    group_id: &str,
    specs: &[crate::document::move_doc::MoveSpec],
) -> Result<crate::document::move_doc::MovePlan, Error> {
    use crate::document::move_doc as md;
    let live_at = crate::db::ingested_at_or_now("");
    let live = conn.move_candidates(Some(group_id), &live_at)?;
    // The one look at the destinations (ADR-0903 decision 5); a failure to read is an error.
    let footprints = md::destination_footprints(conn, group_id, &live, specs)?;
    let plan = md::plan_moves(specs, &live, &footprints).map_err(|mut refusals| {
        if refusals.iter().any(|r| r.code == md::code::UNKNOWN_SOURCE) {
            // A different group is only consulted to tell a cross-group request from a typo.
            if let Ok(all) = conn.move_candidates(None, &live_at) {
                md::classify_cross_group(&mut refusals, specs, group_id, &all);
            }
        }
        move_refused(&refusals)
    })?;
    Ok(plan)
}

/// `knowledge_move_document` (issue #903, ADR-0903): re-keys a document's episodes from one
/// identity (`doc_id` and/or source path) to another **without re-extraction** — no extractor,
/// LLM or embedder call. Live episodes identify the document and its superseded revisions move
/// with it. Rewrites `doc_id`, `source_file`, `source_description` and (with a `chunk_id_prefix`)
/// the chunk id on each; re-keys the `DocRevision` and supersession state keyed by `doc_id` so the
/// next ingest at the new identity finds its baseline. Entities, relationships, embeddings, belief
/// history and origin are untouched.
///
/// The destination must be empty: no episodes or document state of any kind (ADR-0903 decision 5).
///
/// Batch form: `moves` is validated as a whole against the state before the batch, under the
/// per-document locks and the write lock, before the first write; any refusal changes nothing and
/// writes nothing to the WAL. The writes are fixed-valued and uuid-keyed and flushed as one WAL
/// chunk, so replay, overlapping tail replay and dump agree with the live graph.
async fn handle_move_document(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let p = &req.params;
    let group_id = extract_required_group_id(&p["group_id"])?;
    let specs = crate::document::move_doc::parse_moves(p)?;
    let dry_run = match &p["dry_run"] {
        Value::Null => false,
        Value::Bool(b) => *b,
        _ => return Err(Error::Ipc("dry_run must be a boolean".to_string())),
    };
    let db = load_db(&state)?;

    let reply = |plan: &crate::document::move_doc::MovePlan, dry_run: bool| -> Value {
        let moves: Vec<Value> = plan
            .moves
            .iter()
            .map(|m| {
                json!({
                    "from": move_identity_json(&m.spec.from),
                    "to": move_identity_json(&m.spec.to),
                    "episodes": m.episodes.len(),
                    "chunk_ids_rewritten": m.chunk_ids_rewritten,
                })
            })
            .collect();
        json!({
            "success": true,
            "dry_run": dry_run,
            "group_id": group_id,
            "moved": plan.moves.len(),
            "episodes_rekeyed": plan.episodes_rekeyed(),
            "moves": moves,
        })
    };

    if dry_run {
        let _guard = state.write_lock.read().await;
        let gid = group_id.clone();
        let plan = tokio::task::spawn_blocking(move || {
            let conn = db.connect()?;
            plan_move_batch(&conn, &gid, &specs)
        })
        .await??;
        return Ok(reply(&plan, true));
    }

    // Pre-plan (read lock) to learn which documents to lock and which chunk ids are moving; the
    // authoritative plan is re-made under the locks. Locks are taken in sorted order (document
    // ingest takes one at a time, and never while holding the write lock). Two things can change
    // between the pre-plan and the write lock, and each sends the call round the loop again:
    //
    // * the lock set grows (e.g. a path-only move picking up a new `doc_id` at its source) — all
    //   locks are released and retried with the larger set, up to `MAX_LOCK_ATTEMPTS` times;
    // * a `knowledge_process_chunk` of one of the moving chunks is in flight. Chunk mode takes no
    //   document lock and matches the episodes it revises by chunk id alone, so re-keying a chunk
    //   that is still being extracted would let the ingest commit afterwards, supersede the moved
    //   episode and write a new one at the old path: one document split across two identities.
    //   The call waits (outside the write lock, which that ingest needs to commit) until none is in
    //   flight, up to `MOVE_INFLIGHT_WAIT`, then fails with nothing changed.
    //
    // The moving chunk ids are registered as in flight for the whole call, like
    // `knowledge_retire_document` does (#859), so an identical resubmission arriving meanwhile sees
    // another call in flight, skips the `unchanged` no-op and cannot be told its episode is believed
    // and then have it moved away.
    let (mut lock_ids, mut chunk_names) = {
        let _guard = state.write_lock.read().await;
        let (db, gid, specs) = (Arc::clone(&db), group_id.clone(), specs.clone());
        tokio::task::spawn_blocking(move || {
            let conn = db.connect()?;
            plan_move_batch(&conn, &gid, &specs).map(|p| (p.lock_doc_ids(), p.chunk_names()))
        })
        .await??
    };
    const MAX_LOCK_ATTEMPTS: usize = 5;
    const MOVE_INFLIGHT_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
    let started = std::time::Instant::now();
    let mut lock_attempts = 0usize;
    let mut registered: HashMap<String, crate::app_state::ChunkInflightGuard> = HashMap::new();
    enum Step {
        Done(crate::document::move_doc::MovePlan),
        /// The authoritative plan needs more locks / more registered names than were held.
        Grew(
            std::collections::BTreeSet<String>,
            std::collections::BTreeSet<String>,
        ),
        /// Another chunk call of a moving chunk is in flight.
        ChunkInFlight,
    }
    loop {
        let mut doc_guards = Vec::with_capacity(lock_ids.len());
        for doc_id in &lock_ids {
            doc_guards
                .push(crate::document::ingest::lock_document(&state, &group_id, doc_id).await);
        }
        for n in &chunk_names {
            registered
                .entry(n.clone())
                .or_insert_with(|| state.chunk_inflight_enter(&group_id, n).0);
        }
        let _guard = state.write_lock.write().await;
        let (state_c, gid, specs_c, db_c) = (
            Arc::clone(&state),
            group_id.clone(),
            specs.clone(),
            Arc::clone(&db),
        );
        let (held, mine): (_, std::collections::BTreeSet<String>) =
            (lock_ids.clone(), registered.keys().cloned().collect());
        let step = tokio::task::spawn_blocking(move || -> Result<Step, Error> {
            let conn = db_c.connect()?;
            let plan = plan_move_batch(&conn, &gid, &specs_c)?;
            let (needed, names) = (plan.lock_doc_ids(), plan.chunk_names());
            if !needed.is_subset(&held) || !names.is_subset(&mine) {
                return Ok(Step::Grew(needed, names));
            }
            // Calls other than this move's own registration.
            if names
                .iter()
                .any(|n| state_c.chunk_inflight_count(&gid, n) > 1)
            {
                return Ok(Step::ChunkInFlight);
            }
            // All-or-nothing: one transaction, rolled back and never logged on failure.
            crate::document::move_doc::apply_plan(&conn, &gid, &plan)?;
            let seq = wal_exec::wal_flush_chunk(&state_c, &gid, conn.drain_mutations());
            wal_exec::advance_wal_position(&conn, &gid, seq, &state_c);
            Ok(Step::Done(plan))
        })
        .await??;
        drop(_guard);
        drop(doc_guards);
        match step {
            Step::Done(plan) => return Ok(reply(&plan, false)),
            Step::Grew(needed, names) => {
                lock_attempts += 1;
                if lock_attempts >= MAX_LOCK_ATTEMPTS {
                    return Err(Error::Ipc(
                        "knowledge_move_document: documents kept changing while the move was \
                         being prepared; nothing was changed, retry the call"
                            .to_string(),
                    ));
                }
                lock_ids.extend(needed);
                chunk_names.extend(names);
            }
            Step::ChunkInFlight => {
                if started.elapsed() >= MOVE_INFLIGHT_WAIT {
                    return Err(Error::Ipc(
                        "knowledge_move_document: a chunk ingest of this document is still in \
                         flight; nothing was changed, retry the call when it has finished"
                            .to_string(),
                    ));
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        }
    }
}

fn required_string_param(p: &Value, key: &str) -> Result<String, Error> {
    p[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| Error::Ipc(format!("{key} is required and must be a non-empty string")))
}

/// `knowledge_supersede_document` (issue #707): records that document `superseding_doc_id`
/// replaced `superseded_doc_id` in one group, effective at `effective_at`. Always explicit — the
/// graph never infers supersession.
///
/// Writes one durable `DocSupersession` record and supersedes the old document's live episodes
/// (kind `document`, reason `document_superseded`) at the service-clock recording instant, or at
/// `effective_at` when that is later: the old decision stays believed and in force until it takes
/// effect. For a retroactive `effective_at` belief ends at the recording instant while the record's
/// effective date ends "in force" earlier, so as-of reads between the two see the fact believed
/// but no longer in force. `valid_at` / `invalid_at` are never written.
///
/// Every check (same document, unknown document, conflict, cycle) completes under the write lock
/// before any mutation, so a rejection leaves the graph and the WAL untouched. Recording the
/// identical relation again is a no-op reporting `already_recorded: true`. The record and the
/// episode statements are flushed as one chunk (`wal_flush_chunk`, all-or-nothing), so the WAL
/// never holds half a supersession.
async fn handle_supersede_document(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let p = &req.params;
    let group_id = extract_required_group_id(&p["group_id"])?;
    let superseding = required_string_param(p, "superseding_doc_id")?;
    let superseded = required_string_param(p, "superseded_doc_id")?;
    let effective_raw = required_string_param(p, "effective_at")?;
    let effective_us = chrono::DateTime::parse_from_rfc3339(&effective_raw)
        .map_err(|_| {
            Error::Ipc(format!(
                "effective_at must be an RFC 3339 timestamp with a timezone offset: {effective_raw}"
            ))
        })?
        .timestamp_micros();
    if superseding == superseded {
        return Err(Error::Ipc(
            "a document cannot supersede itself (superseding_doc_id == superseded_doc_id)"
                .to_string(),
        ));
    }
    let effective_at = crate::belief::format_us(effective_us);

    let db = load_db(&state)?;
    let state_c = Arc::clone(&state);
    let _guard = state.write_lock.write().await;
    let response = tokio::task::spawn_blocking(move || -> Result<Value, Error> {
        let conn = db.connect()?;
        for (label, doc) in [
            ("superseding_doc_id", &superseding),
            ("superseded_doc_id", &superseded),
        ] {
            if !conn.doc_is_known(&group_id, doc)? {
                return Err(Error::Ipc(format!(
                    "{label} '{doc}' is unknown in group '{group_id}' (no episode carries that doc_id)"
                )));
            }
        }

        // A derived/answer document may not supersede a primary/external one (issue #752,
        // FR-011). Checked before anything is written, so a refusal leaves the graph untouched.
        let superseding_origins = conn.origins_for_doc(&group_id, &superseding)?;
        let superseded_origins = conn.origins_for_doc(&group_id, &superseded)?;
        if superseding_origins.iter().any(|o| !o.is_corroborating())
            && superseded_origins.iter().any(|o| o.is_corroborating())
        {
            return Err(crate::origin::conflict(format!(
                "document '{superseding}' is derived content and cannot supersede '{superseded}', \
                 which has primary or external origin"
            )));
        }

        let existing =
            conn.get_doc_supersessions(&[(group_id.clone(), superseded.clone())])?;
        if let Some(rec) = existing.get(&(group_id.clone(), superseded.clone())) {
            if rec.superseding_doc_id == superseding && rec.effective_at_us == effective_us {
                return Ok(json!({
                    "success": true,
                    "already_recorded": true,
                    "group_id": group_id,
                    "superseding_doc_id": superseding,
                    "superseded_doc_id": superseded,
                    "effective_at": effective_at,
                    "recorded_at": crate::belief::format_us(rec.recorded_at_us),
                    "superseded_count": 0,
                    "superseded_uuids": Vec::<String>::new(),
                }));
            }
            return Err(Error::Ipc(format!(
                "document '{superseded}' is already superseded by '{}' effective {}; \
                 a different superseding document or effective date is not recorded",
                rec.superseding_doc_id,
                crate::belief::format_us(rec.effective_at_us)
            )));
        }

        // Cycle check, Rust-side (ADR-0012): the new link is superseded -> superseding, so it
        // closes a loop iff the superseding document's own chain of superseders reaches
        // `superseded`.
        let mut visited = std::collections::HashSet::new();
        let mut cur = superseding.clone();
        while visited.insert(cur.clone()) {
            let next = conn.get_doc_supersessions(&[(group_id.clone(), cur.clone())])?;
            let Some(rec) = next.get(&(group_id.clone(), cur.clone())) else {
                break;
            };
            if rec.superseding_doc_id == superseded {
                return Err(Error::Ipc(format!(
                    "recording that '{superseding}' supersedes '{superseded}' would create a cycle"
                )));
            }
            cur = rec.superseding_doc_id.clone();
        }

        let recorded_at = crate::db::ingested_at_or_now("");
        let recorded_us = crate::db::parse_timestamp_str(&recorded_at)
            .map(|d| (d.unix_timestamp_nanos() / 1_000) as i64)
            .ok_or_else(|| Error::Ipc("service clock produced an unparseable instant".into()))?;
        let superseded_at = if effective_us > recorded_us {
            effective_at.clone()
        } else {
            recorded_at.clone()
        };
        let record = crate::belief::DocSupersessionRecord {
            group_id: group_id.clone(),
            superseded_doc_id: superseded.clone(),
            superseding_doc_id: superseding.clone(),
            effective_at_us: effective_us,
            recorded_at_us: recorded_us,
        };
        conn.create_doc_supersession(&record, &effective_at, &recorded_at)?;
        let uuids = conn.live_episode_uuids_for_doc(&group_id, &superseded)?;
        conn.supersede_episodes_for_document(&uuids, &superseded_at, &superseding)?;
        let seq = wal_exec::wal_flush_chunk(&state_c, &group_id, conn.drain_mutations());
        wal_exec::advance_wal_position(&conn, &group_id, seq, &state_c);
        Ok(json!({
            "success": true,
            "already_recorded": false,
            "group_id": group_id,
            "superseding_doc_id": superseding,
            "superseded_doc_id": superseded,
            "effective_at": effective_at,
            "recorded_at": crate::belief::format_us(recorded_us),
            "superseded_count": uuids.len(),
            "superseded_uuids": uuids,
        }))
    })
    .await??;
    drop(_guard);
    Ok(response)
}

/// `knowledge_retire_document` (issue #859, ADR-0859): records that a whole document no longer
/// exists at its source and has no successor. Supersedes every live episode of `doc_id` in
/// `group_id` with reason `document_removed` — the graph stops believing what they asserted, while
/// the episodes and the edges they produced stay readable as history. Nothing is deleted and
/// `valid_at` / `invalid_at` are never written. Un-retiring is out of scope.
///
/// `effective_at` (optional, RFC 3339 with an offset) follows `knowledge_supersede_document`: the
/// episodes are superseded at `max(recorded, effective_at)`, so a future date keeps the fact
/// believed and in force until then. Unlike a document supersession there is no durable record, so
/// a past `effective_at` behaves as "removed now" rather than retroactively.
///
/// Idempotent: a document with no live episode (already retired, or superseded) is a no-op
/// reporting `superseded_count: 0` and writing nothing to the WAL. Every check runs before any
/// mutation, so a rejection (unknown document, bad `effective_at`, origin conflict) writes nothing.
/// Takes the per-document ingest lock first, then the write lock — the order
/// `knowledge_process_document` uses — so it cannot interleave with an in-flight ingest.
async fn handle_retire_document(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let p = &req.params;
    let group_id = extract_required_group_id(&p["group_id"])?;
    let doc_id = required_string_param(p, "doc_id")?;
    let effective_us = match &p["effective_at"] {
        Value::Null => None,
        Value::String(s) if !s.is_empty() => Some(
            chrono::DateTime::parse_from_rfc3339(s)
                .map_err(|_| {
                    Error::Ipc(format!(
                        "effective_at must be an RFC 3339 timestamp with a timezone offset: {s}"
                    ))
                })?
                .timestamp_micros(),
        ),
        _ => {
            return Err(Error::Ipc(
                "effective_at must be an RFC 3339 timestamp with a timezone offset".to_string(),
            ))
        }
    };
    let effective_at = effective_us.map(crate::belief::format_us);
    let acting_origin =
        crate::origin::parse_origin_param(p)?.unwrap_or(crate::origin::Origin::Primary);

    let db = load_db(&state)?;
    let state_c = Arc::clone(&state);
    let _doc_lock = crate::document::ingest::lock_document(&state, &group_id, &doc_id).await;
    // Chunk-mode calls carrying this `doc_id` do not take the document lock, so register each of
    // the document's chunks as in flight — as `knowledge_mark_chunk_removed` does — *before*
    // waiting for the write lock: a concurrent identical resubmission that arrives while this call
    // queues then sees another call in flight, skips the `unchanged` no-op and cannot be told its
    // content is believed and then have its episode retired underneath it (issue #859, ADR-0858).
    // The names are only used as in-flight keys, never to select what is retired (that read happens
    // under the write lock below), so reading them without the shared lock is safe.
    let chunk_names = {
        let (db_c, gid, did) = (Arc::clone(&db), group_id.clone(), doc_id.clone());
        tokio::task::spawn_blocking(move || db_c.connect()?.chunk_names_for_doc(&gid, &did))
            .await??
    };
    let _inflight: Vec<_> = chunk_names
        .iter()
        .map(|n| state.chunk_inflight_enter(&group_id, n).0)
        .collect();
    let _guard = state.write_lock.write().await;
    let response = tokio::task::spawn_blocking(move || -> Result<Value, Error> {
        let conn = db.connect()?;
        if !conn.doc_is_known(&group_id, &doc_id)? {
            return Err(Error::Ipc(format!(
                "doc_id '{doc_id}' is unknown in group '{group_id}' (no episode carries that doc_id)"
            )));
        }
        // A derived/answer actor may not end belief in a primary/external document (ADR-0752).
        if !acting_origin.is_corroborating() {
            let origins = conn.origins_for_doc(&group_id, &doc_id)?;
            if origins.iter().any(|o| o.is_corroborating()) {
                return Err(crate::origin::conflict(format!(
                    "document '{doc_id}' in group '{group_id}' has primary or external origin; \
                     a {:?} retirement would end belief in it and is refused",
                    acting_origin.as_str()
                )));
            }
        }
        let recorded_at = crate::db::ingested_at_or_now("");
        let recorded_us = crate::db::parse_timestamp_str(&recorded_at)
            .map(|d| (d.unix_timestamp_nanos() / 1_000) as i64)
            .ok_or_else(|| Error::Ipc("service clock produced an unparseable instant".into()))?;
        let superseded_at = match (&effective_at, effective_us) {
            (Some(eff), Some(us)) if us > recorded_us => eff.clone(),
            _ => recorded_at,
        };
        // Untouched episodes, plus those an earlier retirement scheduled for a later instant (a
        // second retire moves the date earlier, never later). Nothing else is ever overwritten.
        let uuids = conn.retirable_episode_uuids_for_doc(&group_id, &doc_id, &superseded_at)?;
        let existing_retirement_at = if uuids.is_empty() {
            conn.existing_retirement_at(&group_id, &doc_id)?
                .map(crate::belief::format_us)
        } else {
            None
        };
        if !uuids.is_empty() {
            conn.supersede_episodes_by_uuids(&uuids, &superseded_at, None, "document_removed")?;
            let seq = wal_exec::wal_flush_chunk(&state_c, &group_id, conn.drain_mutations());
            wal_exec::advance_wal_position(&conn, &group_id, seq, &state_c);
        }
        Ok(json!({
            "success": true,
            "group_id": group_id,
            "doc_id": doc_id,
            "superseded_count": uuids.len(),
            "superseded_uuids": uuids,
            "superseded_at": if uuids.is_empty() { Value::Null } else { json!(superseded_at) },
            "effective_at": effective_at,
            // On a no-op: when the document's retirement is (or was) already in effect or
            // scheduled, the instant it carries, so the caller can see why nothing changed.
            "existing_retirement_at": existing_retirement_at,
        }))
    })
    .await??;
    drop(_guard);
    Ok(response)
}

/// `knowledge_reload_ontology` (issue #627): discards one group's cached ontology resolution and
/// re-resolves it, so an edited per-group `.lcg/ontology/<group>.yaml` takes effect without a
/// service restart. Admin-scoped.
///
/// Takes the service write lock exactly like `handle_delete_by_group`, so no Phase C commit or
/// read-lock pass observes a half-swapped cache entry. It waits behind any read-lock holder
/// (reprocess, canonicalize, backfill passes). Lock-free extraction phases are not blocked: an
/// episode extracted under the old ontology may still commit afterwards (see `episode.rs`).
///
/// A group whose reload would reinterpret existing entities (identity-set guard, ADR-0616) is
/// refused as a restart would refuse it — reported in `identity_refusal` of a *successful*
/// response, with `add_episode` then failing `-32003`. If the identity check cannot run, the
/// reload changes nothing and fails `DbUnavailable`.
async fn handle_reload_ontology(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let group_id = extract_required_group_id(&req.params["group_id"])?;
    // Fail before invalidating anything when the DB is gone (the identity check needs it).
    load_db(&state)?;

    let _guard = state.write_lock.write().await;
    let state_c = Arc::clone(&state);
    let gid = group_id.clone();
    let outcome = tokio::task::spawn_blocking(move || state_c.reload_group_ontology(&gid)).await?;
    drop(_guard);

    if let Some(reason) = &outcome.identity_unchecked {
        return Err(Error::DbUnavailable(format!(
            "cannot verify identity-bearing set for group {group_id:?}: {reason}; \
             ontology reload not applied"
        )));
    }

    let identity_refusal = outcome.identity_refusal.as_ref().map(|r| {
        json!({
            "message": r.message(&group_id),
            "label": r.label,
            "count": r.count,
            "adding": r.adding,
        })
    });
    Ok(json!({
        "group_id": group_id,
        "previous_hash": outcome.previous_hash,
        "new_hash": outcome.new_hash,
        "changed": outcome.changed(),
        "drift": {
            "group_id": group_id,
            "drifted": outcome.drift.drifted,
            "drift_summary": outcome.drift.drift_summary,
        },
        "identity_refusal": identity_refusal,
    }))
}

/// `knowledge_delete_by_group` (issue #361): removes all `Entity`, `Episodic`, and same-group
/// `RelatesToNode_` data for one or more `group_ids`, leaving no orphans and never deleting a
/// `RelatesToNode_` owned by a group outside the call (FR-008). See `crate::group_purge` for
/// the full mechanism.
///
/// `group_ids` is required and validated via `extract_required_group_ids` rather than
/// `extract_optional_group_ids` (which treats an absent/empty value as "all groups") — a
/// destructive admin op must never silently default to purging everything. See that helper's
/// doc comment for the exact rejection rules (non-empty array, no malformed/empty elements).
///
/// `confirm` gates the real (mutating) call, exactly like `handle_clear_all`; `dry_run: true`
/// takes precedence and skips the gate entirely (FR-013), since it doesn't mutate anything.
///
/// This tool is `admin`-scoped (FR-007), not `write` — a read-only replica launched without
/// `write` still needs to purge as part of a per-source refresh.
async fn handle_delete_by_group(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let p = &req.params;
    let group_ids: Vec<String> = extract_required_group_ids(&p["group_ids"])?;

    let dry_run = p["dry_run"].as_bool().unwrap_or(false);
    let confirm = p["confirm"].as_bool().unwrap_or(false);
    if !dry_run && !confirm {
        return Err(Error::Ipc(
            "Must set 'confirm' to true to purge group data (or 'dry_run' to preview)".to_string(),
        ));
    }

    let db = load_db(&state)?;
    let state_c = Arc::clone(&state);
    let _guard = state.write_lock.write().await;
    let counts = tokio::task::spawn_blocking(move || -> Result<group_purge::PurgeCounts, Error> {
        let conn = db.connect()?;
        let gid_refs: Vec<&str> = group_ids.iter().map(String::as_str).collect();
        let ts = chrono::Utc::now().to_rfc3339();
        let (counts, grouped) = group_purge::purge_groups(&conn, &gid_refs, &ts, dry_run)?;
        // A purged group holds no entities any more, so its identity-bearing-set stamp
        // (issue #616) describes nothing and would only be left behind as an orphan sidecar.
        // A later flag change on the emptied group is then checked against the empty set and
        // accepted, which is correct: there is nothing to reinterpret. The cached ontology entry
        // is dropped too, so the group's next ingest re-resolves and rewrites the stamp;
        // otherwise new identity-kind entities would exist with no stamp and the next restart
        // would refuse the group though its ontology never changed.
        if !dry_run {
            if let Some(root) = state_c.workspace_root.as_deref() {
                for gid in &gid_refs {
                    crate::identity_stamp::remove_stamp(root, gid);
                    state_c.invalidate_group_ontology(gid);
                }
            }
        }
        // Each purged group's own deletions, and any forced-rebind write on a foreign "owning"
        // group's RelatesToNode_ rows (ADR-0361), are already bucketed by the group whose data
        // they actually modify (issue #385 / ADR-0385) — flush each bucket to its own group's
        // writer, never the default group's. Each iteration's wal_flush_ungrouped call is its
        // own independently best-effort, non-fatal flush (same tolerance the pre-#385 single
        // call already had, now spanning N streams instead of 1 — see ADR-0385's residual risks),
        // and advances that same group's own applied_seq (issue #383) — per-bucket attribution
        // makes this per-group by construction, with no default-group fallback to reason about.
        for (group_id, mutations) in grouped {
            let seq = wal_exec::wal_flush_ungrouped(&state_c, &group_id, mutations);
            wal_exec::advance_wal_position(&conn, &group_id, seq, &state_c);
        }
        Ok(counts)
    })
    .await??;
    drop(_guard);

    Ok(json!({
        "success": true,
        "dry_run": counts.dry_run,
        "groups": counts.groups.iter().map(|g| json!({
            "group_id": g.group_id,
            "entities": g.entities,
            "episodes": g.episodes,
            "edges": g.edges,
        })).collect::<Vec<_>>(),
        "unbound_impacts": counts.unbound_impacts.iter().map(|u| json!({
            "group_id": u.owning_group_id,
            "pointer_count": u.pointer_count,
        })).collect::<Vec<_>>(),
        "applied_seq_reset": false,
    }))
}

async fn handle_clear_all(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let confirm = req.params["confirm"].as_bool().unwrap_or(false);
    if !confirm {
        return Err(Error::Ipc(
            "Must set 'confirm' to true to clear graph".to_string(),
        ));
    }
    // When true, the application WAL (.graphiti/wal/) is preserved so that
    // knowledge_rebuild_from_wal can replay mutations after the DB is cleared.
    // Default false preserves existing behavior (WAL deleted alongside the DB).
    let preserve_wal = req.params["preserve_wal"].as_bool().unwrap_or(false);

    let db_path = state.db_path.clone();
    let wal_root = state.wal_root.clone();
    let embedding_dim = state.embedder.dim();

    let _guard = state.write_lock.write().await;

    // Drop the old handle before deleting its files, mirroring clear_db_for_rebuild's existing
    // pattern (see its own comment): otherwise the old Db stays alive, with its underlying
    // file deleted out from under it, for the whole Phase-1-delete + Phase-2-reopen window
    // below. That window grew long enough for lbug's own internal checkpoint to occasionally
    // fire against the now-deleted file (`Error renaming file ... to ....wal.checkpoint: No
    // such file or directory`) once Phase 2 started doing more work per reinit (issue #353's
    // set_wal_position(0) write below). load_db() already treats a None state.db as
    // Error::DbUnavailable, so this briefly surfaces as the existing degraded-mode error rather
    // than a file-not-found.
    state.db.store(None);

    if !preserve_wal {
        // Flush and drop every group's WalWriter before deleting the WAL root to avoid writing
        // to a path that no longer exists (issue #378: this now clears the whole per-group map,
        // not one writer). Nothing is eagerly recreated below — lazy per-group creation (FR-003)
        // means the next write to any group creates its writer and directory on demand, same as
        // a fresh install.
        state
            .wal_writers
            .lock()
            .map_err(|_| Error::Ipc("wal_writers lock poisoned".to_string()))?
            .clear();
    }

    // Phase 1: delete DB files (and optionally WAL directory) — point of no return
    let db_path_del = db_path.clone();
    let wal_root_for_reinit = wal_root.clone();
    tokio::task::spawn_blocking(move || -> Result<(), Error> {
        let path = std::path::Path::new(&db_path_del);
        if path.is_dir() {
            std::fs::remove_dir_all(path).map_err(|e| {
                Error::Ipc(format!("failed to delete DB dir '{}': {e}", db_path_del))
            })?;
        } else if path.exists() {
            std::fs::remove_file(path).map_err(|e| {
                Error::Ipc(format!("failed to delete DB file '{}': {e}", db_path_del))
            })?;
            // Remove lbug sibling files (e.g. <db>.wal) that lbug creates next to the DB file.
            // If we leave them behind, lbug will reject them on the next open because the
            // database ID in the WAL won't match the freshly created DB.
            for ext in &[".wal", ".lock"] {
                let _ = std::fs::remove_file(format!("{}{}", db_path_del, ext));
            }
        }
        if !preserve_wal {
            if let Some(root) = wal_root {
                if root.exists() {
                    std::fs::remove_dir_all(&root).map_err(|e| {
                        Error::Ipc(format!(
                            "failed to delete WAL root '{}': {e}",
                            root.display()
                        ))
                    })?;
                }
            }
        }
        Ok(())
    })
    .await??;

    // The identity-bearing-set stamps (issue #616) describe entities that no longer exist once
    // the WAL is gone too. With `preserve_wal` they are kept: a rebuild restores each entity's
    // own kind, and the stamp is what still records which set those kinds were created under.
    if !preserve_wal {
        if let Some(root) = state.workspace_root.as_deref() {
            crate::identity_stamp::remove_all_stamps(root);
            // Drop every cached ontology entry so each group re-resolves (and re-stamps) on its
            // next ingest instead of serving a stale `Resolved` entry with no stamp on disk.
            state.invalidate_all_group_ontologies();
        }
    }

    // Phase 2: create fresh DB and initialize schema
    let db_path_reinit = db_path.clone();
    let reinit_result = tokio::task::spawn_blocking(move || -> Result<Db, Error> {
        // Ensure parent directory exists (it may have been removed with the DB).
        // Skip if parent is empty (e.g. db_path is a bare filename with no directory component).
        if let Some(parent) = std::path::Path::new(&db_path_reinit).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let db = Db::open(&db_path_reinit)?;
        {
            let conn = db.connect()?;
            conn.init_schema(embedding_dim)?;
            // Reset the applied-WAL-seq position (issue #353, FR-005) for the default group:
            // this DB is freshly empty, so `0` ("known, nothing applied") is correct — not
            // `null` ("unknown"), which would otherwise trigger an unnecessary backfill scan on
            // next open. Other groups' WalPosition rows are simply absent post-clear (correct:
            // "unknown/no stream yet", not "known-empty" — issue #378 preserves FR-009 parity
            // for the default group only, matching pre-378 single-group behavior exactly).
            // The generation persisted alongside it (issue #387) is whatever is currently on
            // disk: `preserve_wal:true` leaves the WAL directory (and its generation record)
            // untouched, so that value is read fresh here; `preserve_wal:false` just deleted the
            // WAL root entirely, so there is nothing to read and this is `None`.
            let generation = if preserve_wal {
                wal_root_for_reinit
                    .as_deref()
                    .and_then(|root| crate::wal_group::group_wal_dir(root, DEFAULT_GROUP_ID).ok())
                    .and_then(|dir| crate::wal_generation::read_generation(&dir))
            } else {
                None
            };
            conn.set_wal_position(DEFAULT_GROUP_ID, 0, generation.as_deref(), None)?;
        }
        Ok(db)
    })
    .await;

    let new_db = match reinit_result {
        Ok(Ok(db)) => db,
        Ok(Err(e)) => {
            drop(_guard);
            return Err(Error::Ipc(format!(
                "Graph files deleted but reinitialization failed: {e}. \
                 Restart the service to recover."
            )));
        }
        Err(e) => {
            drop(_guard);
            return Err(Error::Ipc(format!(
                "Graph files deleted but reinitialization task panicked: {e}. \
                 Restart the service to recover."
            )));
        }
    };

    state.db.store(Some(Arc::new(new_db)));
    state
        .indices_built
        .store(false, std::sync::atomic::Ordering::Release);

    // Recreate (`preserve_wal:false`) leaves an empty graph with nothing to drift from, so the
    // on-disk drift records must describe the *current* ontology (#970, ADR-0970). They are
    // rewritten, never deleted: a missing record plus data in scope counts as drift
    // (`compute_drift_from_sidecar`, ADR-0018), so assert-only writes after the clear would
    // report drift again. With `preserve_wal:true` the replayed data really was built under the
    // old ontology, so the records are left alone. Failures are non-fatal.
    if !preserve_wal {
        if let Some(root) = state.workspace_root.as_deref() {
            // Workspace record + in-memory flag: same pattern as the ingest and replay paths.
            if let Err(e) = ontology_sidecar::write_sidecar(root, state.ontology.as_deref()) {
                eprintln!(
                    "liminis-context-graph: ontology-sidecar: clear_all write failed {:?}: {}",
                    root, e
                );
            } else if let Ok(mut guard) = state.ontology_drift.lock() {
                *guard = OntologyDriftState::default();
            }

            // Per-group records: only groups that already have one. `peek_or_load_ontology`,
            // not `resolve_ontology`, so fetching the value never computes or warns about drift
            // against the stale record (same choice as the WAL-replay path).
            for gid in ontology_sidecar::list_group_sidecar_ids(root) {
                let group_ontology = state.peek_or_load_ontology(&gid);
                if let Err(e) =
                    ontology_sidecar::write_group_sidecar(root, &gid, group_ontology.as_deref())
                {
                    eprintln!(
                        "liminis-context-graph: ontology-sidecar: clear_all group sidecar write failed for {:?}: {}",
                        gid, e
                    );
                }
            }

            // A concurrent `resolve_ontology` (it does not hold `write_lock`) may have cached a
            // `Resolved` entry carrying drift from the stale record between the first
            // invalidation above and the rewrite. `clear_group_drift` is a no-op on an absent
            // entry, so invalidate again so every group re-resolves against the fresh records.
            state.invalidate_all_group_ontologies();
        }
    }

    // No eager WAL writer re-init here (unlike the pre-378 regression fix for #100): lazy
    // per-group creation (FR-003) means the next write to any group creates its writer and
    // directory on demand, the same as a fresh install — `wal_writers` was already cleared
    // above, so there is nothing stale left pointing at a deleted directory to guard against.
    drop(_guard);

    Ok(json!({"success": true, "message": "Graph cleared and reinitialized successfully"}))
}

// ── WAL admin handlers ────────────────────────────────────────────────────────

// FR-014: callers must add knowledge_dump_wal to service_protocol.py in the liminis-app repo.
async fn handle_dump_wal(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let p = &req.params;
    let group_id = p["group_id"].as_str().map(|s| s.to_string());

    // Resolve target_dir: caller-supplied, or default to {workspace}/.lcg/wal-compacted/.
    // db_path is typically "{workspace}/.lcg/db/liminis.db", so we go up two levels to reach
    // the .lcg directory.
    let target_dir: std::path::PathBuf = if let Some(s) = p["target_dir"].as_str() {
        std::path::PathBuf::from(s)
    } else {
        std::path::Path::new(&state.db_path)
            .parent() // .lcg/db
            .and_then(|p| p.parent()) // .lcg
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("wal-compacted")
    };

    // Fast-fail pre-lock check (FR-004): refuse any non-empty target_dir so callers cannot
    // accidentally mix a dump with pre-existing files or a prior dump.
    if target_dir.exists() && is_nonempty_dir(&target_dir) {
        return Err(Error::Ipc(format!(
            "knowledge_dump_wal: target_dir '{}' already exists and is not empty; \
             supply a clean path or remove existing files first",
            target_dir.display()
        )));
    }

    // Track whether the directory was created by us so cleanup-on-failure is safe (FR-012).
    let dir_existed_before = target_dir.exists();

    let max_events = state.wal_max_events_per_file;
    // Write lock held for the entire dump to prevent concurrent mutations from interleaving
    // with the snapshot (FR-009). Load the DB under the lock so any in-flight DB swap
    // (e.g. from knowledge_clear_all) is visible to us.
    let _guard = state.write_lock.write().await;
    let db = load_db(&state)?;

    let target_dir_c = target_dir.clone();
    let group_id_c = group_id.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<crate::dump::DumpResult, Error> {
        // Authoritative FR-004 re-check under the write lock to close the TOCTOU window.
        if target_dir_c.exists() && is_nonempty_dir(&target_dir_c) {
            return Err(Error::Ipc(format!(
                "knowledge_dump_wal: target_dir '{}' already exists and is not empty; \
                 supply a clean path or remove existing files first",
                target_dir_c.display()
            )));
        }
        let mut writer = WalWriter::new(&target_dir_c, max_events, 0).map_err(|e| {
            Error::Ipc(format!(
                "knowledge_dump_wal: failed to create WalWriter: {e}"
            ))
        })?;
        let conn = db.connect()?;
        let params = crate::dump::DumpParams {
            group_id: group_id_c,
        };
        crate::dump::run_dump(&conn, &params, &mut writer)
    })
    .await;

    // On any failure: clean up partial output (FR-012).
    // If we created the directory, remove it entirely. If it pre-existed, remove only the
    // .jsonl files we wrote so we don't destroy the caller's pre-existing non-WAL files.
    let cleanup = |dir: &std::path::Path| {
        if dir_existed_before {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for e in entries.flatten() {
                    if e.path().extension().and_then(|x| x.to_str()) == Some("jsonl") {
                        let _ = std::fs::remove_file(e.path());
                    }
                }
            }
        } else {
            let _ = std::fs::remove_dir_all(dir);
        }
    };

    match result {
        Ok(Ok(dump_result)) => {
            drop(_guard);
            let files_written = count_jsonl_files_in_dir(&target_dir);
            Ok(json!({
                "success": true,
                "nodes_dumped": dump_result.nodes_dumped,
                "edges_dumped": dump_result.edges_dumped,
                "files_written": files_written,
                "target_dir": target_dir.to_string_lossy(),
            }))
        }
        Ok(Err(e)) => {
            drop(_guard);
            cleanup(&target_dir);
            Err(e)
        }
        Err(join_err) => {
            drop(_guard);
            cleanup(&target_dir);
            Err(Error::Ipc(format!(
                "knowledge_dump_wal: spawn_blocking panicked: {join_err}"
            )))
        }
    }
}

fn count_jsonl_files_in_dir(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir)
        .ok()
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("jsonl"))
                .count()
        })
        .unwrap_or(0)
}

// FR-014: callers must add knowledge_strip_wal_embeddings to service_protocol.py in the
// liminis-app repo.
//
// Filesystem-only (no DB access): degraded-mode exempt, see `exempt_in_degraded` above.
async fn handle_strip_wal_embeddings(
    req: &IpcRequest,
    state: Arc<AppState>,
) -> Result<Value, Error> {
    let p = &req.params;
    let group_id = p["group_id"].as_str().map(|s| s.to_string());
    let dry_run = p["dry_run"].as_bool().unwrap_or(false);

    let wal_root = state
        .wal_root
        .clone()
        .ok_or_else(|| Error::Ipc("No WAL directory configured (set LCG_WAL_DIR)".to_string()))?;

    // Write lock held for the whole operation (FR-008): excludes a concurrent
    // knowledge_process_chunk or a second concurrent invocation of this same tool from
    // interleaving with the in-place rewrite, matching knowledge_dump_wal/
    // knowledge_prepare_checkpoint's existing whole-WAL-directory locking discipline.
    let _guard = state.write_lock.write().await;

    let report = tokio::task::spawn_blocking(move || {
        crate::wal_strip::strip_wal_embeddings(&wal_root, group_id.as_deref(), dry_run)
    })
    .await
    .map_err(|e| {
        Error::Ipc(format!(
            "knowledge_strip_wal_embeddings: spawn_blocking panicked: {e}"
        ))
    })??;

    // Resync any live WalWriter's cached bytes_in_current_file before releasing write_lock:
    // a rewrite may have shrunk a group's currently-open file out from under its in-memory
    // counter (review finding on PR #578), which nothing above excludes it from since the
    // strip processes every .jsonl file, including one a writer in this process has open.
    // Cheap even when nothing changed (bounded by live-writer count, not WAL size), so it's
    // unconditional here rather than gated on files_rewritten > 0.
    if !report.dry_run {
        if let Ok(mut writers) = state.wal_writers.lock() {
            for writer in writers.values_mut() {
                writer.resync_current_file_bytes();
            }
        }
    }

    drop(_guard);

    Ok(json!({
        "success": true,
        "dry_run": report.dry_run,
        "files_processed": report.files_processed,
        "files_rewritten": report.files_rewritten,
        "files_unchanged": report.files_unchanged,
        "bytes_before": report.bytes_before,
        "bytes_after": report.bytes_after,
        "records_rewritten": report.records_rewritten,
        "unparseable_lines": report.unparseable_lines,
        "errors": report.errors,
    }))
}

async fn handle_prepare_checkpoint(state: Arc<AppState>) -> Result<Value, Error> {
    let wal_root = state.wal_root.clone();
    let state_c = Arc::clone(&state);

    // Serialize with in-flight writes (FR-006)
    let _write_guard = state.write_lock.write().await;

    let (files_flushed, files_total) =
        tokio::task::spawn_blocking(move || -> Result<(u32, u32), Error> {
            let mut files_flushed = 0u32;
            let mut files_total = 0u32;
            // Rotate every group with a live writer in this process (issue #378: an instance-wide
            // operation now spans N writers, not one).
            let mut seen_groups: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            {
                let mut writers = state_c
                    .wal_writers
                    .lock()
                    .map_err(|_| Error::Ipc("wal_writers lock poisoned".to_string()))?;
                for (gid, writer) in writers.iter_mut() {
                    let (r, t) = writer.rotate();
                    files_flushed += r;
                    files_total += t;
                    seen_groups.insert(gid.clone());
                }
            }
            // A group with a WAL directory on disk but no live writer in this process (e.g.
            // right after a fresh clear, or written only by another process) still counts
            // toward files_total, matching the pre-378 "no writer; count JSONL files" fallback.
            if let Some(root) = wal_root.as_deref() {
                if let Ok(dirs) = crate::wal_group::list_group_wal_dirs(root) {
                    for (gid, dir) in dirs {
                        if seen_groups.contains(&gid) {
                            continue;
                        }
                        files_total += count_jsonl_files_in_dir(&dir) as u32;
                    }
                }
            }
            Ok((files_flushed, files_total))
        })
        .await??;
    drop(_write_guard);

    Ok(json!({
        "success": true,
        "files_flushed": files_flushed,
        "files_total": files_total,
    }))
}

// ── WAL checkpoints (issue #365) ────────────────────────────────────────────────
//
// Distinct from `knowledge_prepare_checkpoint` above: that flushes/rotates the live WAL writer
// ahead of an external filesystem backup. These three operations record/list/remove a *named
// WAL position* — "this graph was known-good here" — for later bounded-replay recovery
// (FR-014). The two features share the word "checkpoint" by coincidence, not by relation.

/// Resolves `group_id`'s own WAL directory under `state.wal_root` (issue #378 FR-012),
/// replacing the pre-378 single-directory `require_wal_dir`. Fails with the same clear error
/// `knowledge_rebuild_from_wal` uses when no WAL root is configured at all.
fn resolve_group_wal_dir(state: &AppState, group_id: &str) -> Result<std::path::PathBuf, Error> {
    let root = state
        .wal_root
        .as_deref()
        .ok_or_else(|| Error::Ipc("No WAL directory configured (set LCG_WAL_DIR)".to_string()))?;
    let dir_name = wal_group::encode_group_dir_name(group_id)?;
    // Same case-insensitive-filesystem guard as `AppState::with_wal_writer` (issue #378) —
    // required here too: `knowledge_wal_mark_create` can be the very first operation ever
    // performed against a new group_id (checkpoint creation doesn't require a prior write), and
    // `checkpoint::create`'s `fs::create_dir_all` would otherwise interleave two case-colliding
    // groups' directories with no warning.
    wal_group::check_no_case_insensitive_collision(root, &dir_name)?;
    Ok(root.join(dir_name))
}

/// Reads an optional `group_id` param, defaulting to `DEFAULT_GROUP_ID` (issue #378 FR-012) —
/// preserves every pre-378 caller's zero-change single-group behavior.
pub(crate) fn group_id_param(params: &Value) -> String {
    params["group_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_GROUP_ID)
        .to_string()
}

/// `knowledge_wal_mark_create` — records a new named checkpoint at the database's current
/// `applied_seq` (FR-003), against `group_id`'s own WAL directory (default `"liminis"`, issue
/// #378 FR-012). O(1) relative to WAL size: no WAL file scan or replay occurs here, only a DB
/// read (`applied_seq`, and conditionally the FR-005 graph-emptiness check) and a single
/// exclusive file create under that group's `.checkpoints/`.
async fn handle_wal_mark_create(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let name = req.params["name"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Ipc("name is required and must be a non-empty string".to_string()))?
        .to_string();
    // Validate before touching the DB so a malformed name fails fast with a specific error
    // rather than surfacing only once checkpoint::create is reached.
    crate::checkpoint::validate_name(&name)?;

    let group_id = group_id_param(&req.params);
    let wal_dir = resolve_group_wal_dir(&state, &group_id)?;

    // Read lock only: this call never mutates the graph, but it must observe a consistent
    // applied_seq/content snapshot relative to any concurrently in-flight write.
    let _guard = state.write_lock.read().await;
    let db = load_db(&state)?;

    let gid_c = group_id.clone();
    let seq = tokio::task::spawn_blocking(move || -> Result<Option<u64>, Error> {
        let conn = db.connect()?;
        let applied_seq = conn.get_wal_position(&gid_c)?.applied_seq.ok_or_else(|| {
            Error::Ipc(
                "knowledge_wal_mark_create: applied_seq is unknown (null) — the current \
                 position cannot be determined, so no checkpoint can be recorded. Resolve the \
                 unknown position (e.g. a full knowledge_rebuild_from_wal) before checkpointing."
                    .to_string(),
            )
        })?;
        if applied_seq == 0 {
            // FR-005: applied_seq == 0 conflates "nothing applied" (a genuinely fresh/cleared
            // DB) with "WAL line 0 applied" (WalWriter's global_seq starts at 0) — disambiguate
            // via the same graph-emptiness check backfill_applied_seq_if_absent already uses.
            if crate::recovery::group_has_no_content(&conn, &gid_c)? {
                return Ok(None);
            }
            return Ok(Some(0));
        }
        Ok(Some(applied_seq))
    })
    .await??;
    drop(_guard);

    // The generation this checkpoint is taken against (issue #387, FR-007) — the on-disk
    // (source-side) value, resolved fresh at record time, mirroring `seq`'s own
    // caller-resolved contract into `checkpoint::create`.
    let generation = crate::wal_generation::read_generation(&wal_dir);

    let name_c = name.clone();
    let generation_c = generation.clone();
    tokio::task::spawn_blocking(move || {
        crate::checkpoint::create(&wal_dir, &name_c, seq, generation_c.as_deref())
    })
    .await??;

    Ok(json!({
        "success": true,
        "name": name,
        "group_id": group_id,
        "seq": seq,
        "generation": generation,
    }))
}

/// `knowledge_wal_mark_list` — lists every active checkpoint with its reachability against WAL
/// content currently on disk (FR-009), for `group_id`'s own WAL directory (default `"liminis"`).
/// Filesystem-only: does not require the database to be open (FR-011), so it is exempt from the
/// degraded-mode guard in `handle`. With no explicit `group_id`, returns only the default
/// group's checkpoints — matching pre-378 single-stream behavior exactly, never aggregating
/// across every active group (FR-012).
async fn handle_wal_mark_list(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let group_id = group_id_param(&req.params);
    let wal_dir = resolve_group_wal_dir(&state, &group_id)?;
    let checkpoints =
        tokio::task::spawn_blocking(move || crate::checkpoint::list(&wal_dir)).await??;
    Ok(json!({ "group_id": group_id, "checkpoints": checkpoints }))
}

/// `knowledge_wal_mark_delete` — tombstones an active checkpoint (FR-007/FR-008) in `group_id`'s
/// own WAL directory (default `"liminis"`). Filesystem-only: does not require the database to be
/// open (FR-011), so it is exempt from the degraded-mode guard in `handle`.
async fn handle_wal_mark_delete(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let name = req.params["name"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Ipc("name is required and must be a non-empty string".to_string()))?
        .to_string();

    let group_id = group_id_param(&req.params);
    let wal_dir = resolve_group_wal_dir(&state, &group_id)?;
    let name_c = name.clone();
    tokio::task::spawn_blocking(move || crate::checkpoint::delete(&wal_dir, &name_c)).await??;

    Ok(json!({ "success": true, "name": name, "group_id": group_id }))
}

/// Post-replay cross-group pointer repair shared by both `knowledge_rebuild_from_wal` paths
/// (streaming and background job; issue #741).
///
/// `gid` is the group that was just replayed. Two steps, in this order:
/// 1. [`crate::cross_group::demote_hopless_pointers`] — pointers on edges *owned by* `gid`
///    whose hop was never materialised (their target group was not yet replayed) are demoted
///    from a cached `Bound` to `Unbound`, so status reports them honestly and the gate below
///    cannot skip them. Local derived state; never WAL'd.
/// 2. [`crate::cross_group::rebind_pointers`] — the staleness-gated rebind of pointers
///    pointing *into* `gid` (which may live on edges owned by other groups), with each
///    rebind mutation flushed to the group that owns the touched row (issue #383 / ADR-0385).
///
/// A demotion failure is logged and the rebind still runs. Returns `None` (logged, non-fatal) if
/// the rebind errors, so `cross_group_rebind` stays null and a caller can tell the repair did
/// not complete.
fn post_rebuild_pointer_repair(
    state: &AppState,
    conn: &crate::db::Conn<'_>,
    gid: &str,
    log_ctx: &str,
) -> Option<crate::cross_group::RebindCounts> {
    // The rebind below does not depend on the demotion succeeding (it covers pointers *into*
    // `gid`, typically on edges owned by other groups), so a demotion failure is logged and the
    // rebind still runs rather than skipping the whole repair.
    if let Err(e) = crate::cross_group::demote_hopless_pointers(conn, gid) {
        eprintln!(
            "liminis-context-graph: {log_ctx}: post-rebuild hop-less pointer demotion failed (non-fatal; continuing to rebind): {e}"
        );
    }
    let ts = chrono::Utc::now().to_rfc3339();
    match crate::cross_group::rebind_pointers(conn, gid, &ts) {
        Ok((counts, grouped)) => {
            // `grouped` attributes each rebind mutation to the group whose RelatesToNode_ row it
            // actually touched (issue #385 / ADR-0385), never `gid` itself — flush each bucket
            // to its own group's writer, advancing that group's own WAL position (issue #383),
            // mirroring handle_rebind_pointers's own flush.
            for (group_id, mutations) in grouped {
                let seq = wal_exec::wal_flush_ungrouped(state, &group_id, mutations);
                wal_exec::advance_wal_position(conn, &group_id, seq, state);
            }
            Some(counts)
        }
        Err(e) => {
            eprintln!(
                "liminis-context-graph: {log_ctx}: post-rebuild cross-group rebind failed (non-fatal): {e}"
            );
            None
        }
    }
}

/// Warns (non-fatally, does not block or alter the rebuild) when a non-full (`from_seq > 0`)
/// `knowledge_rebuild_from_wal` call may have skipped a range of WAL content relative to the
/// DB's `applied_seq` before this rebuild started. `from_seq` is trusted at face value by the
/// caller of this function (per FR-004, `knowledge_rebuild_from_wal` unconditionally advances
/// `applied_seq` to the replay's `last_committed_seq` on completion) — this is a diagnostic
/// aid for operators, not a guard, since a caller may legitimately skip a known-bad or
/// already-applied-elsewhere range. `from_seq == 0` is always a full rebuild (or a resume from
/// scratch against an empty DB) and never warrants this warning.
fn warn_on_rebuild_seq_gap(
    conn: &crate::db::Conn<'_>,
    group_id: &str,
    from_seq: u64,
    context: &str,
) {
    if from_seq == 0 {
        return;
    }
    if let Ok(Some(prior)) = conn.get_wal_position(group_id).map(|p| p.applied_seq) {
        if from_seq > prior + 1 {
            eprintln!(
                "liminis-context-graph: {context}: knowledge_rebuild_from_wal called with \
                 from_seq={from_seq}, which skips seq range [{gap_start}, {gap_end}] relative \
                 to this DB's applied_seq={prior} recorded before the rebuild started — the \
                 resulting applied_seq will report the DB as caught up even though that range \
                 was never replayed into it. Expected only if the caller intentionally skipped \
                 known-bad or already-applied-elsewhere WAL content; otherwise this DB may now \
                 be missing data.",
                gap_start = prior + 1,
                gap_end = from_seq - 1,
            );
        }
    }
}

async fn handle_rebuild_from_wal(
    req: &IpcRequest,
    state: Arc<AppState>,
    progress_tx: Option<UnboundedSender<Value>>,
) -> Result<Value, Error> {
    let p = &req.params;

    let mut from_seq = validate_from_seq(&p["from_seq"])?;
    let mut to_seq = validate_to_seq(&p["to_seq"])?;
    if let Some(to_seq) = to_seq {
        if to_seq < from_seq {
            return Err(Error::Ipc(format!(
                "knowledge_rebuild_from_wal: to_seq ({to_seq}) must not be less than from_seq \
                 ({from_seq}) — bounded replay requires from_seq <= to_seq."
            )));
        }
    }
    let dry_run = p["dry_run"].as_bool().unwrap_or(false);
    let group_id = group_id_param(p);

    let wal_dir = resolve_group_wal_dir(&state, &group_id)?;

    if !wal_dir.exists() || !has_jsonl_files(&wal_dir) {
        return Err(Error::Ipc(format!(
            "No WAL files found at {}",
            wal_dir.display()
        )));
    }

    // ── Generation-mismatch detection (issue #387, FR-005) ──────────────────────────────────
    // Single insertion point ahead of every downstream replay path (streaming, non-streaming
    // dry-run, non-streaming background job) and ahead of the from_seq==0 non-empty-group guard
    // below, so a detected reset overrides whatever the caller asked for rather than tripling
    // this check into each path separately. Compares the group's recorded consumer-side
    // generation (WalPosition, #353/#378) against what's actually on disk right now — an
    // `applied_seq` from a different generation is never a valid position in the current one
    // (FR-004), regardless of whether the on-disk stream ended up longer or shorter (SC-001/002
    // both take this same path, not a separate `applied_seq > max_seq` special case).
    let recorded_position = {
        let db_for_check = load_db(&state)?;
        let gid_check = group_id.clone();
        tokio::task::spawn_blocking(move || -> Result<crate::db::WalPositionRecord, Error> {
            let conn = db_for_check.connect()?;
            conn.get_wal_position(&gid_check)
        })
        .await??
    };
    let current_generation = crate::wal_generation::read_generation(&wal_dir);

    // ── Unknown-generation guard (issue #414, FR-002) ───────────────────────────────────────
    // A group that already has a recorded position (`applied_seq.is_some()`) is a case where
    // reset detection *should* be able to run — but if the current on-disk generation is
    // unknown (missing or corrupt `.wal-generation.json`, indistinguishable per FR-005), that
    // detection cannot evaluate at all and would otherwise silently fall through as an ordinary
    // replay with no trace that the check never ran (ADR-0387's Story 5 "tolerated forever"
    // behavior, which this issue deliberately reverses for this one case — see ADR-0414).
    // Placed ahead of `position_reset_detected`/the dry-run early-return below so it applies
    // uniformly to every downstream path (dry-run preview, streaming, non-streaming, background
    // job) with no way to preview around it. Scoped to this group's own `wal_dir` only (SC-005):
    // a sibling group in the same WAL root with a known generation is unaffected. No
    // configuration flag, environment variable, or request parameter bypasses this (Out of Scope).
    if recorded_position.applied_seq.is_some() && current_generation.is_none() {
        // FR-004 (issue #431): the two situations that produce this state — a received stream
        // whose sidecar was stripped, and a workspace migrated by a pre-#431 binary before
        // migration itself learned to stamp one — are indistinguishable on disk (same directory
        // shape, same recorded position, same absent file), so the message cannot assert which
        // one applies. It presents both remedies rather than picking one.
        return Err(Error::WalGenerationUnknown(format!(
            "group {group_id:?}: {} is absent or unreadable — cannot verify this \
             stream's generation before replaying against a previously recorded position. \
             If this stream was received from a publisher, republish its full directory \
             (dot-namespace included: `cp -R`/`rsync -a` without an include-filter, or \
             `git add -A` — not a `*.jsonl` glob) so its generation travels with it; see \
             docs/operations.md's WAL stream-publish contract. If this is a local workspace \
             with no publisher (e.g. migrated from a pre-0.13.0 flat WAL by a binary older \
             than this fix), create `.wal-generation.json` in the group's WAL directory by \
             hand with any unique string value, e.g. `{{\"generation\": \"<uuid>\"}}`.",
            wal_dir
                .join(crate::wal_generation::WAL_GENERATION_FILE)
                .display()
        )));
    }

    // `position_reset_detected` (not the simpler `generation_mismatch`, which is right for an
    // immutable checkpoint record but wrong here — see its own doc comment) is row-existence-
    // aware: no row yet (`applied_seq: None`) means first encounter, nothing to compare, the
    // completion write below performs the adoption itself (FR-009). Once a row exists, though, an
    // adopted `generation: None` baseline from a stream that had no generation yet is a real
    // prior value — if the stream is later genuinely reset and gains a generation for the first
    // time, that must still be caught (Story 5, Scenario 3), not silently exempted forever.
    let reset_detected = crate::wal_generation::position_reset_detected(
        recorded_position.applied_seq,
        recorded_position.generation.as_deref(),
        current_generation.as_deref(),
    );
    let previous_generation = recorded_position.generation.clone();

    if reset_detected && dry_run {
        // Report-only, consistent with every other dry-run path in this codebase (group_purge,
        // checkpoint, this handler's own non-empty-group guard below): a caller previewing a
        // rebuild must be told a reset was detected without anything being purged or replayed.
        return Ok(json!({
            "success": true,
            "group_id": group_id,
            "dry_run": true,
            "reset_detected": true,
            "previous_generation": previous_generation,
            "generation": current_generation,
            "message": "A WAL stream generation mismatch was detected for this group: the \
                recorded position belongs to a different generation than what is currently on \
                disk. A non-dry-run call will purge this group and perform a full replay against \
                the new generation, then re-bind any cross-group pointers into it."
        }));
    }

    // A genuine mismatch always means full self-heal: purge and replay from scratch against the
    // new generation, regardless of what the caller requested (FR-005) — matching ADR-0353's
    // "a corpus reset is a case a consumer must self-heal from" precedent this issue's Assumptions
    // section builds on.
    if reset_detected {
        from_seq = 0;
        to_seq = None;
    }

    // FR-005: a `from_seq: 0` full rebuild against a group that already has data would emit
    // a native CREATE (Entity/Episodic/RelatesToNode_, see db.rs) for every existing row,
    // producing a duplicate-primary-key failure per node — a large, benign-looking failed_lines
    // count that (via FR-001's fix) still surfaces as noise, not the operator's real problem.
    // A `from_seq > 0` incremental resume intentionally targets a non-empty group (e.g.
    // resuming after a checkpoint) and must not be affected — see FR-006. Scoped to `group_id`
    // alone (issue #378 FR-006): a full rebuild of one group must not be blocked by, nor collide
    // with, another group's data.
    // A detected reset forces the same automatic-clear path a caller would otherwise have to
    // opt into with `force_clear: true` (FR-005's self-heal-by-default resolution) — the
    // dry-run case already returned above, so `reset_detected` here always means "the caller is
    // about to get a full purge-and-replay whether or not they asked for one."
    let force_clear = p["force_clear"].as_bool().unwrap_or(false) || reset_detected;
    if from_seq == 0 {
        let db_for_check = load_db(&state)?;
        let gid_check = group_id.clone();
        let non_empty = tokio::task::spawn_blocking(move || -> Result<bool, Error> {
            let conn = db_for_check.connect()?;
            // An unqueryable label (older/partially-initialised schema missing the table) is
            // treated as empty, not a hard error — this guard's only job is "is there data I
            // would collide with?", and erroring here would make the rebuild/recovery tool
            // unusable in exactly the degraded situation an operator reaches for it (mirrors
            // recovery.rs's group-scoped emptiness check precedent).
            let gids = [gid_check.as_str()];
            let entity = conn.count_entities_by_group_ids(&gids).unwrap_or(0);
            let episodic = conn.count_episodics_by_group_ids(&gids).unwrap_or(0);
            let relates = conn.count_relates_to_by_group_ids(&gids).unwrap_or(0);
            Ok(entity > 0 || episodic > 0 || relates > 0)
        })
        .await??;

        if non_empty {
            if dry_run {
                // A dry run never executes Cypher (see replay_opts), so it can't reproduce the
                // duplicate-key failure either way — but dry-run is the primary way operators
                // preview a rebuild before committing to one, so it must surface this problem
                // rather than silently preview a "clean" run that would fail for real.
                return Err(Error::Ipc(format!(
                    "knowledge_rebuild_from_wal: group {group_id:?} already contains data and \
                     from_seq: 0 is a full rebuild. A dry run cannot preview this cleanly — \
                     replaying against a populated group would fail with a duplicate-primary-key \
                     error for every existing node. Clear the group first with \
                     knowledge_delete_by_group, or re-run with force_clear: true (non-dry-run) \
                     to clear it automatically before replay."
                )));
            }
            if !force_clear {
                return Err(Error::Ipc(format!(
                    "knowledge_rebuild_from_wal: group {group_id:?} already contains data and \
                     from_seq: 0 is a full rebuild. Replaying now would fail with a \
                     duplicate-primary-key error for every existing node. Pass force_clear: true \
                     to clear the group before replaying, or clear it first with \
                     knowledge_delete_by_group."
                )));
            }
            // Refuse to destructively clear the group while a write is in flight — checking
            // only in the later streaming/non-streaming branches would let the clear happen
            // before either of those checks ever runs, since this block executes first.
            let active = state.active_writes.load(Ordering::Relaxed);
            if active > 0 {
                return Err(Error::Ipc(format!(
                    "Service is busy: {active} write operation(s) in progress — wait until they complete before rebuilding"
                )));
            }
            // Issue #352 (FR-002): clear_group_for_rebuild itself does not re-derive
            // WalWriter::global_seq. This is only safe because execution always falls through
            // into one of the two real-replay paths below in this same function call, and both
            // of those call resync_global_seq_after_rebuild on completion. If
            // clear_group_for_rebuild ever grows a second caller that doesn't fall through to a
            // replay, that caller needs its own re-derivation call.
            clear_group_for_rebuild(&state, &group_id, &wal_dir).await?;
        }
    }

    let is_streaming = progress_tx.is_some();

    if is_streaming {
        if !dry_run {
            let active = state.active_writes.load(Ordering::Relaxed);
            if active > 0 {
                return Err(Error::Ipc(format!(
                    "Service is busy: {active} write operation(s) in progress — wait until they complete before rebuilding"
                )));
            }
        }

        let db = load_db(&state)?;
        let wal_dir_c = wal_dir.clone();
        let tx = progress_tx;
        // Clone sender for the post-spawn shutdown cancel notification (R9).
        let tx_notify = tx.clone();
        // Tracks whether the cancel_fn fired specifically because of shutdown (not client
        // disconnect). Used to emit the R9 cancellation progress event only when shutdown
        // actually interrupted the replay, not when replay completed and shutdown started later.
        let shutdown_cancelled = Arc::new(AtomicBool::new(false));
        let shutdown_flag_cancel = state.cancel_token.clone();
        let shutdown_cancelled_inner = Arc::clone(&shutdown_cancelled);
        let shutdown_cancelled_repair = Arc::clone(&shutdown_cancelled);

        // Write lock held in async scope; guard released after spawn_blocking completes. A
        // dry run takes a *read* guard instead: it never mutates the DB, but it does read it,
        // and holding no lock at all would let a concurrent `force_clear: true` rebuild delete
        // the DB files mid-read (`active_writes` doesn't cover this — it only tracks episode
        // ingest writes, not rebuild reads).
        let _write_guard = if !dry_run {
            Some(state.write_lock.write().await)
        } else {
            None
        };
        let _read_guard = if dry_run {
            Some(state.write_lock.read().await)
        } else {
            None
        };

        let replay_started_at = std::time::Instant::now();
        let mut wal_files_total: u64 = 0;
        if let Ok(mut entries) = tokio::fs::read_dir(&wal_dir_c).await {
            while let Ok(Some(entry)) = entries.next_entry().await {
                if entry.path().extension().and_then(|x| x.to_str()) == Some("jsonl") {
                    wal_files_total += 1;
                }
            }
        }
        let bg_indices_built = Arc::clone(&state.indices_built);
        let state_c = Arc::clone(&state);
        let gid_c = group_id.clone();
        // Preset to false before the indexes are actually dropped below: if replay fails, is
        // cancelled, or the spawn_blocking join itself fails (panic), the early `?`/`??` returns
        // downstream must not leave a stale `true` in place after the indexes have already been
        // dropped — that would wrongly disable the search auto-heal path (FR-006).
        if !dry_run {
            bg_indices_built.store(false, Ordering::Release);
        }
        let generation_for_replay = current_generation.clone();
        let (stats, indices_built, lookup_key_backfill_ok, cross_group_rebind) =
            tokio::task::spawn_blocking(
            move || -> Result<
                (
                    crate::replay::ReplayStats,
                    bool,
                    bool,
                    Option<crate::cross_group::RebindCounts>,
                ),
                Error,
            > {
                // Issue #352 (FR-002): armed whenever this is a real (non-dry-run) attempt, so
                // an early `?` return below — e.g. `db.connect()` or `replay_opts` failing after
                // a `force_clear` already ran — still resyncs `global_seq` on the way out,
                // instead of only on the happy path. `mark_done()` below disarms it once the
                // normal call site has already resynced with the more accurate
                // `last_committed_seq`, so a clean run doesn't pay for a second directory scan.
                let mut resync_guard = (!dry_run)
                    .then(|| wal_exec::GlobalSeqResyncGuard::new(&state_c, &gid_c));
                let conn = db.connect()?;
                // Drop FTS + HNSW vector indexes before replay so inline index maintenance is
                // eliminated during bulk load, and so a stale pre-rebuild HNSW index (which
                // create_vector_indexes' "already exists" swallow won't refresh) doesn't survive
                // the rebuild. Errors suppressed — idempotent if already absent.
                if !dry_run {
                    crate::schema::drop_fts_indexes(&conn);
                    conn.drop_vector_indexes();
                }
                // Composite cancel: fire on client disconnect OR service shutdown (R9).
                let cancel_fn: Option<crate::replay::CancelFn> = tx.as_ref().map(|t| {
                    let t = t.clone();
                    let flag = shutdown_flag_cancel.clone();
                    let cancelled = shutdown_cancelled_inner;
                    let f: crate::replay::CancelFn = Box::new(move || {
                        let client_gone = t.is_closed();
                        let shutting_down = flag.is_cancelled();
                        if shutting_down {
                            cancelled.store(true, Ordering::Relaxed);
                        }
                        client_gone || shutting_down
                    });
                    f
                });
                // issue #526 FR-001/FR-002: recompute embeddings from co-located source text,
                // never bind a value stored in the WAL, and persist the resulting identity
                // alongside applied_seq below (issue #440, FR-007). `recompute_embed_fn` is
                // mandatory but harmless to build even for a dry run — `replay_opts` never
                // invokes it when `dry_run` is set.
                let embedder_ctx = crate::embedding_cache::EmbedderContext {
                    embedder: Arc::clone(&state_c.embedder),
                    model: state_c.embedding_model.clone(),
                    cache: Arc::clone(&state_c.embedding_cache),
                };
                let embedding_identity = embedder_ctx.identity();
                let stats = WalReplayer::new(&wal_dir_c).replay_opts(
                    &conn,
                    ReplayOptions {
                        from_seq,
                        to_seq,
                        dry_run,
                        cancel_fn,
                        progress_fn: build_progress_fn(tx),
                        failure_sample_cap: None,
                        batch_size: None,
                        log_interval_override: None,
                        progress_log_fn: None,
                        // #808: record embedder-failure zero-vector rows for this group.
                        group_id: Some(gid_c.clone()),
                        ..ReplayOptions::new(
                            embedder_ctx.recompute_fn_via_handle(),
                            state_c.embedder.dim(),
                        )
                    },
                )?;
                // Rebuild all indexes (FTS + HNSW vector) once over the fully-loaded data.
                // Non-fatal to the replay outcome: a build failure leaves the graph unindexed
                // (the auto-heal path will recover on the first search per ADR-0025) but the
                // real outcome is captured and returned so the caller can observe it (FR-004/006)
                // rather than have it silently swallowed.
                let mut build_ok = false;
                let mut lookup_key_backfill_ok = false;
                let mut rebind_counts = None;
                if !dry_run {
                    // A pre-#470 WAL recording's Entity CREATE never mentions summary_embedding,
                    // so replaying it verbatim leaves that column NULL — must zero-fill before
                    // build_indices_and_constraints below ever builds entity_summary_embedding_idx
                    // over the column (issue #470).
                    if let Err(e) = crate::schema::zero_fill_null_entity_summary_embeddings(
                        &conn,
                        state_c.embedder.dim(),
                    ) {
                        eprintln!("liminis-context-graph: reload: zero-fill Entity.summary_embedding failed (non-fatal): {e}");
                    }
                    // Same rationale as above, for Episodic.attributes (issue #528).
                    if let Err(e) = crate::schema::zero_fill_null_episodic_attributes(&conn) {
                        eprintln!("liminis-context-graph: reload: zero-fill Episodic.attributes failed (non-fatal): {e}");
                    }
                    // Replay bypassed insert_entity/update_entity_created_at — every replayed
                    // row's lookup_key is NULL — so backfill it before build_indices_and_constraints
                    // below ever builds entity_lookup_key_idx over the column (issue #221 FR-006).
                    // Persists the outcome to SchemaState too, not just the in-process flag.
                    crate::schema::backfill_entity_lookup_keys_and_record_status(&conn);
                    // `ingested_at` (issue #673): replay of a legacy WAL leaves it NULL. Backfill from the
                    // WAL's own creating-line timestamps, falling back to `created_at` (FR-007).
                    crate::schema::backfill_ingested_at_and_record_status(
                        &conn,
                        std::slice::from_ref(&wal_dir_c),
                    );
                    // Snapshot this rebuild's own backfill outcome now, synchronously and on the
                    // same thread, before build_indices_and_constraints (or anything else) can
                    // touch the same in-process flag (issue #491 FR-002).
                    lookup_key_backfill_ok = conn.lookup_key_migrated();
                    // issue #491 FR-001/FR-004: `build_ok`/`indices_built` is scoped to
                    // build_indices_and_constraints's own outcome only — deliberately independent
                    // of the backfill above. state.indices_built also gates the search auto-heal
                    // path (handlers.rs handle_find_entities/handle_find_relationships), which
                    // retries build_indices_once() on a missing-index search error; folding a
                    // backfill-only failure into this signal would make that path spuriously
                    // re-run an index build that can never fix a backfill problem. This rebuild's
                    // backfill outcome is reported instead via `lookup_key_backfill_ok` above/below
                    // (per-rebuild) and `knowledge_status`'s `name_index_trusted` (global).
                    match conn.build_indices_and_constraints() {
                        Ok(()) => build_ok = true,
                        Err(e) => {
                            eprintln!("liminis-context-graph: reload: end-of-reload index build failed: {e} (non-fatal)");
                        }
                    }
                    // Issue #352: a WAL directory populated after this writer was constructed
                    // (external seed, restore, distributed-WAL pull) may contain seqs the
                    // writer doesn't know about — re-derive so the next mutation doesn't
                    // collide with what was just replayed. Only disarm the safety-net guard if
                    // this resync actually succeeded; on failure, leave it armed so `Drop`'s
                    // scan-only fallback gets a second chance instead of leaving `global_seq`
                    // stale.
                    let resynced = wal_exec::resync_global_seq_after_rebuild(
                        &state_c,
                        &gid_c,
                        stats.last_committed_seq,
                    );
                    if resynced {
                        if let Some(g) = resync_guard.as_mut() {
                            g.mark_done();
                        }
                    }
                    // Persist this group's WAL position at the replay's own last_committed_seq
                    // (issue #353, FR-004; scoped per group by issue #378) and the generation
                    // that was on disk when detection ran (issue #387) — the same value the
                    // caller's response reports, so the recorded position and the reported
                    // generation can never diverge. Non-fatal: a missed write doesn't undo the
                    // rebuild that just succeeded.
                    if let Some(seq) = stats.last_committed_seq {
                        warn_on_rebuild_seq_gap(&conn, &gid_c, from_seq, "reload");
                        // issue #440 FR-006/FR-008: only claim the running embedder's identity
                        // for this group's vectors if no recompute attempt actually failed — a
                        // failed embed call left at least one stale, un-recomputed vector in
                        // place, so persisting `Some(identity)` here would make
                        // embedding_model_status silently over-claim "match".
                        let group_embedding_identity = stats
                            .embeddings_recompute_had_no_failures()
                            .then_some(&embedding_identity);
                        match conn.set_wal_position(
                            &gid_c,
                            seq,
                            generation_for_replay.as_deref(),
                            group_embedding_identity,
                        ) {
                            Ok(()) => {}
                            Err(e) => {
                                eprintln!(
                                    "liminis-context-graph: reload: failed to persist applied_seq={seq} (non-fatal): {e}"
                                );
                            }
                        }
                    }
                    // Issue #741: demote hop-less pointers on edges this group owns, then run the
                    // staleness-gated rebind of pointers into this group — after *every*
                    // successful replay (full or incremental, reset or not), so the final graph
                    // does not depend on the order groups are rebuilt in. Runs after the position
                    // write above so the gate sees this replay's applied_seq. Skipped when
                    // shutdown cancelled the replay: a partial replay must not drive repairs.
                    if !shutdown_cancelled_repair.load(Ordering::Relaxed) {
                        rebind_counts =
                            post_rebuild_pointer_repair(&state_c, &conn, &gid_c, "reload");
                    }
                }
                Ok((stats, build_ok, lookup_key_backfill_ok, rebind_counts))
            },
        )
        .await??;
        // Unconditional store of the real outcome (FR-006): a prior successful build's `true`
        // must not survive this rebuild's failed index build, and vice versa.
        if !dry_run {
            bg_indices_built.store(indices_built, Ordering::Release);
        }
        drop(_write_guard);
        drop(_read_guard);

        state.sink.emit(TelemetryEvent::WalReplayComplete {
            ts_ms: now_ms(),
            mutations_replayed: stats.lines_replayed,
            unrecognised_lines: stats.unrecognised_lines,
            failed_lines: stats.failed_lines,
            unparseable_lines: stats.unparseable_lines,
            legacy_skipped_lines: stats.legacy_skipped_lines,
            duration_ms: replay_started_at.elapsed().as_millis() as u64,
        });

        // After a successful non-dry-run WAL replay the graph is fully under the current
        // workspace ontology — clear the workspace-level drift flag as before (FR-008,
        // unchanged since #446).
        if !dry_run {
            if let Some(ref root) = state.workspace_root {
                let ontology_ref = state.ontology.as_deref();
                if let Err(e) = ontology_sidecar::write_sidecar(root, ontology_ref) {
                    eprintln!(
                        "liminis-context-graph: ontology-sidecar: WAL replay write failed {:?}: {}",
                        root, e
                    );
                } else if let Ok(mut guard) = state.ontology_drift.lock() {
                    *guard = OntologyDriftState::default();
                }

                // Per-group clear (issue #451, FR-009): scoped to the one group this rebuild
                // actually remediated, not every cached group (ADR-0451) — a sibling group's
                // legitimately-drifted state must survive this call untouched (FR-003).
                // Uses `peek_or_load_ontology`, not `resolve_ontology` — this group may never
                // have been resolved by this process before reaching here (e.g. a WAL rebuild
                // used as degraded-mode recovery, before any other use of the group), and
                // `resolve_ontology` would compute+warn drift against the pre-remediation
                // sidecar as a side effect of merely fetching this value, immediately followed
                // by this same call's own clear — a misleading false alarm.
                // Restore a missing identity-set stamp from the WAL ontology sidecar (#776,
                // ADR-0776) — before `clear_group_drift`, which on a `Resolving` slot runs the
                // D1 check and must see the restored baseline. Never overwrites a stamp.
                if crate::identity_stamp::restore_stamp_if_absent(root, &wal_dir, &group_id) {
                    eprintln!(
                        "liminis-context-graph: identity-stamp: restored stamp for group {:?} from the WAL ontology sidecar",
                        group_id
                    );
                }
                let group_ontology = state.peek_or_load_ontology(&group_id);
                if let Err(e) = ontology_sidecar::write_group_sidecar(
                    root,
                    &group_id,
                    group_ontology.as_deref(),
                ) {
                    eprintln!(
                        "liminis-context-graph: ontology-sidecar: WAL replay group sidecar write failed for {:?}: {}",
                        group_id, e
                    );
                } else {
                    state.clear_group_drift(&group_id, group_ontology);
                }
            }
        }

        // R9: emit a final progress event when shutdown interrupted the replay mid-stream.
        // Only fires when the cancel_fn actually returned true due to shutdown (not client
        // disconnect, and not when replay completed before shutdown was checked).
        if shutdown_cancelled.load(Ordering::Relaxed) {
            if let Some(ref notify_tx) = tx_notify {
                let _ = notify_tx.send(json!({
                    "type": "progress",
                    "message": "Rebuild cancelled (service shutdown)",
                    "cancelled": true,
                    "mutations_replayed_so_far": stats.lines_replayed,
                    "match_prefixed_replayed_so_far": stats.match_prefixed_replayed,
                    "files_processed_so_far": stats.files_read,
                    "files_total": wal_files_total,
                    "failed_lines_so_far": stats.failed_lines,
                    "legacy_skipped_lines_so_far": stats.legacy_skipped_lines,
                    "unrecognised_lines": stats.unrecognised_lines,
                    "failed_lines": stats.failed_lines,
                    "unparseable_lines": stats.unparseable_lines,
                    "lines_skipped": stats.lines_skipped(),
                    "failed_samples": stats.failed_samples,
                    "rolled_back_lines": stats.rolled_back_lines,
                    "last_committed_seq": stats.last_committed_seq,
                    "transactions_committed": stats.transactions_committed,
                    "transactions_rolled_back": stats.transactions_rolled_back,
                }));
            }
        }

        let mut result = json!({
            "success": true,
            "group_id": group_id,
            "from_seq": from_seq,
            "to_seq": to_seq,
            "mutations_replayed": stats.lines_replayed,
            "match_prefixed_replayed": stats.match_prefixed_replayed,
            "wal_files_processed": stats.files_read,
            "indexes_created": stats.indexes_created,
            "unrecognised_lines": stats.unrecognised_lines,
            "failed_lines": stats.failed_lines,
            "unparseable_lines": stats.unparseable_lines,
            "legacy_skipped_lines": stats.legacy_skipped_lines,
            "lines_skipped": stats.lines_skipped(),
            "failed_samples": stats.failed_samples,
            "failed_sample_categories_dropped": stats.failed_sample_categories_dropped,
            "fidelity_warning": stats.fidelity_warning,
            "rolled_back_lines": stats.rolled_back_lines,
            "last_committed_seq": stats.last_committed_seq,
            "transactions_committed": stats.transactions_committed,
            "transactions_rolled_back": stats.transactions_rolled_back,
        });
        if dry_run {
            // Dry-run never touches indices (FR-007) — omit the field rather than report
            // true/false, either of which would misleadingly imply indices were (or weren't)
            // touched "as of this rebuild".
            result["dry_run"] = json!(true);
        } else {
            result["indices_built"] = json!(indices_built);
            // issue #491 FR-002: this rebuild's own Entity.lookup_key backfill outcome, distinct
            // from and independent of `indices_built` above. Omitted on dry run for the same
            // reason `indices_built` is (edge case: dry run touches neither backfill nor build).
            result["lookup_key_backfill_ok"] = json!(lookup_key_backfill_ok);
        }
        // FR-005: MUST clearly indicate when a reset-triggered full replay occurred, so an
        // operator or automated caller can tell this apart from an ordinary incremental replay
        // rather than have the two look identical.
        result["reset_detected"] = json!(reset_detected);
        result["previous_generation"] = json!(previous_generation);
        result["generation"] = json!(current_generation);
        result["cross_group_rebind"] = json!(cross_group_rebind);
        return Ok(result);
    }

    // Non-streaming path
    if !dry_run {
        let active = state.active_writes.load(Ordering::Relaxed);
        if active > 0 {
            return Err(Error::Ipc(format!(
                "Service is busy: {active} write operation(s) in progress — wait until they complete before rebuilding"
            )));
        }
    }

    // Non-streaming dry_run: run synchronously and return stats immediately
    if dry_run {
        // A dry run never mutates the DB, but it does read it — hold a *read* guard for the
        // duration of the replay so a concurrent `force_clear: true` rebuild (which takes
        // `write_lock.write()` in `clear_db_for_rebuild`) cannot delete the DB files out from
        // under this in-flight read. `active_writes` doesn't cover this: it only tracks episode
        // ingest writes, not rebuild reads, so nothing else previously serialized these two.
        let _read_guard = state.write_lock.read().await;
        let db = load_db(&state)?;
        let wal_dir_c = wal_dir.clone();
        let replay_started_at = std::time::Instant::now();
        // `recompute_embed_fn` is mandatory but never actually invoked here — `replay_opts`
        // skips recompute entirely when `dry_run` is set (issue #526).
        let embedder_ctx = crate::embedding_cache::EmbedderContext {
            embedder: Arc::clone(&state.embedder),
            model: state.embedding_model.clone(),
            cache: Arc::clone(&state.embedding_cache),
        };
        let embedding_dim = state.embedder.dim();
        let stats =
            tokio::task::spawn_blocking(move || -> Result<crate::replay::ReplayStats, Error> {
                let conn = db.connect()?;
                WalReplayer::new(&wal_dir_c).replay_opts(
                    &conn,
                    ReplayOptions {
                        from_seq,
                        to_seq,
                        dry_run: true,
                        ..ReplayOptions::new(embedder_ctx.recompute_fn_via_handle(), embedding_dim)
                    },
                )
            })
            .await??;
        state.sink.emit(TelemetryEvent::WalReplayComplete {
            ts_ms: now_ms(),
            mutations_replayed: stats.lines_replayed,
            unrecognised_lines: stats.unrecognised_lines,
            failed_lines: stats.failed_lines,
            unparseable_lines: stats.unparseable_lines,
            legacy_skipped_lines: stats.legacy_skipped_lines,
            duration_ms: replay_started_at.elapsed().as_millis() as u64,
        });
        return Ok(json!({
            "success": true,
            "group_id": group_id,
            "from_seq": from_seq,
            "to_seq": to_seq,
            "mutations_replayed": stats.lines_replayed,
            "match_prefixed_replayed": stats.match_prefixed_replayed,
            "wal_files_processed": stats.files_read,
            "indexes_created": stats.indexes_created,
            "dry_run": true,
            "unrecognised_lines": stats.unrecognised_lines,
            "failed_lines": stats.failed_lines,
            "unparseable_lines": stats.unparseable_lines,
            "legacy_skipped_lines": stats.legacy_skipped_lines,
            "lines_skipped": stats.lines_skipped(),
            "failed_samples": stats.failed_samples,
            "failed_sample_categories_dropped": stats.failed_sample_categories_dropped,
            "fidelity_warning": stats.fidelity_warning,
            "rolled_back_lines": stats.rolled_back_lines,
            "last_committed_seq": stats.last_committed_seq,
            "transactions_committed": stats.transactions_committed,
            "transactions_rolled_back": stats.transactions_rolled_back,
            // FR-005: reported unconditionally, mirroring the streaming path's tail (above) and
            // the shared reset-detected early return — a caller previewing via the non-streaming
            // dry-run path must be able to positively confirm "no reset was detected" from this
            // response too, not just infer it from the fields' absence. `reset_detected` is
            // always `false` here: a genuine mismatch is caught by the shared early return before
            // this branch is ever reached.
            "reset_detected": false,
            "previous_generation": previous_generation,
            "generation": current_generation,
            "cross_group_rebind": Value::Null,
        }));
    }

    // Atomically check for an existing running job and register a new one (prevents FR-011 TOCTOU race)
    let job_id = {
        let mut jobs = state
            .rebuild_jobs
            .lock()
            .map_err(|_| Error::Ipc("rebuild_jobs lock poisoned".to_string()))?;
        if let Some(existing_id) = jobs
            .values()
            .find(|j| j.status == JobStatus::Running)
            .map(|j| j.job_id.clone())
        {
            return Ok(json!({
                "success": true,
                "job_id": existing_id,
                "status": "running",
            }));
        }
        let job_id = Uuid::new_v4().to_string();
        jobs.insert(job_id.clone(), RebuildJob::new(job_id.clone()));
        job_id
    };

    // Spawn background task; write lock acquired inside the task
    let db = load_db(&state)?;
    let write_lock = Arc::clone(&state.write_lock);
    let rebuild_jobs = Arc::clone(&state.rebuild_jobs);
    let rebuild_jobs_handle_store = Arc::clone(&state.rebuild_jobs);
    let job_id_task = job_id.clone();
    let job_id_handle_store = job_id.clone();
    let wal_dir_c = wal_dir.clone();
    let bg_wal_dir_for_result = wal_dir.clone();
    let bg_workspace_root = state.workspace_root.clone();
    let bg_ontology = state.ontology.clone();
    let bg_ontology_drift = Arc::clone(&state.ontology_drift);
    let bg_sink = Arc::clone(&state.sink);
    let bg_indices_built = Arc::clone(&state.indices_built);
    let bg_state = Arc::clone(&state);
    let bg_gid = group_id.clone();
    let bg_previous_generation = previous_generation.clone();
    let bg_current_generation = current_generation.clone();

    let spawn_handle = tokio::spawn(async move {
        // OwnedRwLockWriteGuard is 'static + Send — safe to hold in a spawned task
        let _write_guard = if !dry_run {
            Some(write_lock.write_owned().await)
        } else {
            None
        };

        let jobs_ref = Arc::clone(&rebuild_jobs);
        let jid = job_id_task.clone();
        let replay_started_at = std::time::Instant::now();
        let ib = Arc::clone(&bg_indices_built);
        // Preset to false before the indexes are actually dropped below: if replay fails or the
        // spawn_blocking join itself fails (panic), the flag must not be left at a stale `true`
        // after the indexes have already been dropped — that would wrongly disable the search
        // auto-heal path (FR-006).
        if !dry_run {
            ib.store(false, Ordering::Release);
        }
        // bg_gid is moved into the spawn_blocking closure below; keep a clone for the
        // post-completion job_result JSON.
        let bg_gid_for_result = bg_gid.clone();
        // bg_state is moved into the spawn_blocking closure below (via bg_gid's borrow inside
        // it); keep a clone for the post-completion per-group drift clear (issue #451, FR-009).
        let bg_state_for_result = Arc::clone(&bg_state);
        // bg_current_generation is moved into the spawn_blocking closure below (it's what gets
        // persisted alongside applied_seq); keep a clone for the post-completion job_result JSON.
        let bg_current_generation_for_replay = bg_current_generation.clone();

        let result = tokio::task::spawn_blocking(
            move || -> Result<
                (
                    crate::replay::ReplayStats,
                    bool,
                    bool,
                    Option<crate::cross_group::RebindCounts>,
                ),
                Error,
            > {
                // Issue #352 (FR-002): armed whenever this is a real (non-dry-run) attempt, so
                // an early `?` return below — e.g. `db.connect()` or `replay_opts` failing after
                // a `force_clear` already ran — still resyncs `global_seq` on the way out,
                // instead of only on the happy path. `mark_done()` below disarms it once the
                // normal call site has already resynced with the more accurate
                // `last_committed_seq`, so a clean run doesn't pay for a second directory scan.
                let mut resync_guard =
                    (!dry_run).then(|| wal_exec::GlobalSeqResyncGuard::new(&bg_state, &bg_gid));
                let conn = db.connect()?;
                // Drop FTS + HNSW vector indexes before replay so inline index maintenance is
                // eliminated during bulk load, and so a stale pre-rebuild HNSW index doesn't
                // survive the rebuild. Errors suppressed — idempotent if already absent.
                if !dry_run {
                    crate::schema::drop_fts_indexes(&conn);
                    conn.drop_vector_indexes();
                }
                let progress_fn: Box<dyn Fn(&ReplayProgress) -> bool + Send> = Box::new(move |p| {
                    if let Ok(mut guard) = jobs_ref.lock() {
                        if let Some(job) = guard.get_mut(&jid) {
                            job.mutations_replayed = p.mutations_replayed;
                            job.wal_files_processed = p.files_processed;
                            job.wal_files_total = p.files_total;
                        }
                    }
                    true
                });
                // issue #526 FR-001/FR-002: same recompute bridge + identity-to-persist
                // derivation as the streaming path above. `recompute_embed_fn` is mandatory but
                // harmless to build even for a dry run — `replay_opts` never invokes it then.
                let embedder_ctx = crate::embedding_cache::EmbedderContext {
                    embedder: Arc::clone(&bg_state.embedder),
                    model: bg_state.embedding_model.clone(),
                    cache: Arc::clone(&bg_state.embedding_cache),
                };
                let embedding_identity = embedder_ctx.identity();
                let stats = WalReplayer::new(&wal_dir_c).replay_opts(
                    &conn,
                    ReplayOptions {
                        from_seq,
                        to_seq,
                        dry_run,
                        progress_fn: Some(progress_fn),
                        cancel_fn: None,
                        failure_sample_cap: None,
                        batch_size: None,
                        log_interval_override: None,
                        progress_log_fn: None,
                        // #808: record embedder-failure zero-vector rows for this group.
                        group_id: Some(bg_gid.clone()),
                        ..ReplayOptions::new(
                            embedder_ctx.recompute_fn_via_handle(),
                            bg_state.embedder.dim(),
                        )
                    },
                )?;
                // Rebuild all indexes (FTS + HNSW vector) once over the fully-loaded data.
                // Non-fatal to the replay outcome; the real outcome is captured and returned
                // (FR-004/006) instead of being silently swallowed.
                let mut build_ok = false;
                let mut lookup_key_backfill_ok = false;
                let mut rebind_counts = None;
                if !dry_run {
                    // A pre-#470 WAL recording's Entity CREATE never mentions summary_embedding,
                    // so replaying it verbatim leaves that column NULL — must zero-fill before
                    // build_indices_and_constraints below ever builds entity_summary_embedding_idx
                    // over the column (issue #470).
                    if let Err(e) = crate::schema::zero_fill_null_entity_summary_embeddings(
                        &conn,
                        bg_state.embedder.dim(),
                    ) {
                        eprintln!("liminis-context-graph: reload(bg): zero-fill Entity.summary_embedding failed (non-fatal): {e}");
                    }
                    // Same rationale as above, for Episodic.attributes (issue #528).
                    if let Err(e) = crate::schema::zero_fill_null_episodic_attributes(&conn) {
                        eprintln!("liminis-context-graph: reload(bg): zero-fill Episodic.attributes failed (non-fatal): {e}");
                    }
                    // Replay bypassed insert_entity/update_entity_created_at — every replayed
                    // row's lookup_key is NULL — so backfill it before build_indices_and_constraints
                    // below ever builds entity_lookup_key_idx over the column (issue #221 FR-006).
                    // Persists the outcome to SchemaState too, not just the in-process flag.
                    crate::schema::backfill_entity_lookup_keys_and_record_status(&conn);
                    // `ingested_at` (issue #673): replay of a legacy WAL leaves it NULL. Backfill from the
                    // WAL's own creating-line timestamps, falling back to `created_at` (FR-007).
                    crate::schema::backfill_ingested_at_and_record_status(
                        &conn,
                        std::slice::from_ref(&wal_dir_c),
                    );
                    // Snapshot this rebuild's own backfill outcome now, synchronously and on the
                    // same thread, before build_indices_and_constraints (or anything else) can
                    // touch the same in-process flag (issue #491 FR-002).
                    lookup_key_backfill_ok = conn.lookup_key_migrated();
                    // issue #491 FR-001/FR-004: `build_ok`/`indices_built` is scoped to
                    // build_indices_and_constraints's own outcome only — deliberately independent
                    // of the backfill above. state.indices_built also gates the search auto-heal
                    // path (handlers.rs handle_find_entities/handle_find_relationships), which
                    // retries build_indices_once() on a missing-index search error; folding a
                    // backfill-only failure into this signal would make that path spuriously
                    // re-run an index build that can never fix a backfill problem. This rebuild's
                    // backfill outcome is reported instead via `lookup_key_backfill_ok` above/below
                    // (per-rebuild) and `knowledge_status`'s `name_index_trusted` (global).
                    match conn.build_indices_and_constraints() {
                        Ok(()) => build_ok = true,
                        Err(e) => {
                            eprintln!("liminis-context-graph: reload(bg): end-of-reload index build failed: {e} (non-fatal)");
                        }
                    }
                    // Issue #352: a WAL directory populated after this writer was constructed
                    // (external seed, restore, distributed-WAL pull) may contain seqs the
                    // writer doesn't know about — re-derive so the next mutation doesn't
                    // collide with what was just replayed. Only disarm the safety-net guard if
                    // this resync actually succeeded; on failure, leave it armed so `Drop`'s
                    // scan-only fallback gets a second chance instead of leaving `global_seq`
                    // stale.
                    let resynced = wal_exec::resync_global_seq_after_rebuild(
                        &bg_state,
                        &bg_gid,
                        stats.last_committed_seq,
                    );
                    if resynced {
                        if let Some(g) = resync_guard.as_mut() {
                            g.mark_done();
                        }
                    }
                    // Persist this group's WAL position at the replay's own last_committed_seq
                    // (issue #353, FR-004; scoped per group by issue #378) and the generation
                    // that was on disk when detection ran (issue #387). Non-fatal: a missed
                    // write doesn't undo the rebuild that just succeeded.
                    if let Some(seq) = stats.last_committed_seq {
                        warn_on_rebuild_seq_gap(&conn, &bg_gid, from_seq, "reload(bg)");
                        // issue #440 FR-006/FR-008: same "only claim match if no recompute
                        // attempt failed" gate as the streaming path above.
                        let group_embedding_identity = stats
                            .embeddings_recompute_had_no_failures()
                            .then_some(&embedding_identity);
                        match conn.set_wal_position(
                            &bg_gid,
                            seq,
                            bg_current_generation_for_replay.as_deref(),
                            group_embedding_identity,
                        ) {
                            Ok(()) => {}
                            Err(e) => {
                                eprintln!(
                                    "liminis-context-graph: reload(bg): failed to persist applied_seq={seq} (non-fatal): {e}"
                                );
                            }
                        }
                    }
                    // Issue #741: same post-replay pointer repair as the streaming path (the
                    // background job has no cancel hook, so no cancel gate).
                    rebind_counts =
                        post_rebuild_pointer_repair(&bg_state, &conn, &bg_gid, "reload(bg)");
                }
                Ok((stats, build_ok, lookup_key_backfill_ok, rebind_counts))
            },
        )
        .await;

        // Unconditional store of the real outcome (FR-006), mirroring the streaming path. Stored
        // while the write lock is still held so a concurrent search never observes a stale value
        // in the gap between the build outcome landing and the lock being released.
        if let Ok(Ok((_, build_ok, _, _))) = &result {
            if !dry_run {
                ib.store(*build_ok, Ordering::Release);
            }
        }

        drop(_write_guard);

        if let Ok(mut jobs) = rebuild_jobs.lock() {
            if let Some(job) = jobs.get_mut(&job_id_task) {
                match result {
                    Ok(Ok((stats, indices_built, lookup_key_backfill_ok, cross_group_rebind))) => {
                        job.status = JobStatus::Completed;
                        job.mutations_replayed = stats.lines_replayed;
                        job.wal_files_processed = stats.files_read;
                        bg_sink.emit(TelemetryEvent::WalReplayComplete {
                            ts_ms: now_ms(),
                            mutations_replayed: stats.lines_replayed,
                            unrecognised_lines: stats.unrecognised_lines,
                            failed_lines: stats.failed_lines,
                            unparseable_lines: stats.unparseable_lines,
                            legacy_skipped_lines: stats.legacy_skipped_lines,
                            duration_ms: replay_started_at.elapsed().as_millis() as u64,
                        });
                        let mut job_result = json!({
                            "group_id": bg_gid_for_result,
                            "from_seq": from_seq,
                            "to_seq": to_seq,
                            "mutations_replayed": stats.lines_replayed,
                            "match_prefixed_replayed": stats.match_prefixed_replayed,
                            "wal_files_processed": stats.files_read,
                            "indexes_created": stats.indexes_created,
                            "dry_run": dry_run,
                            "unrecognised_lines": stats.unrecognised_lines,
                            "failed_lines": stats.failed_lines,
                            "unparseable_lines": stats.unparseable_lines,
                            "legacy_skipped_lines": stats.legacy_skipped_lines,
                            "lines_skipped": stats.lines_skipped(),
                            "failed_samples": stats.failed_samples,
                            "failed_sample_categories_dropped": stats.failed_sample_categories_dropped,
                            "fidelity_warning": stats.fidelity_warning,
                            "rolled_back_lines": stats.rolled_back_lines,
                            "last_committed_seq": stats.last_committed_seq,
                            "transactions_committed": stats.transactions_committed,
                            "transactions_rolled_back": stats.transactions_rolled_back,
                        });
                        // Dry-run never touches indices (FR-007) — omit the field.
                        if !dry_run {
                            job_result["indices_built"] = json!(indices_built);
                            // issue #491 FR-002: mirrors the streaming path's field — this
                            // rebuild's own Entity.lookup_key backfill outcome, distinct from and
                            // independent of `indices_built` above, omitted on dry run for the
                            // same reason.
                            job_result["lookup_key_backfill_ok"] = json!(lookup_key_backfill_ok);
                        }
                        // FR-005: MUST clearly indicate when a reset-triggered full replay
                        // occurred, mirroring the streaming path's response shape.
                        job_result["reset_detected"] = json!(reset_detected);
                        job_result["previous_generation"] = json!(bg_previous_generation);
                        job_result["generation"] = json!(bg_current_generation);
                        job_result["cross_group_rebind"] = json!(cross_group_rebind);
                        job.result = Some(job_result);
                        // Update the sidecar so drift clears after a successful WAL rebuild
                        // (workspace-level, unchanged since #446 — FR-008).
                        if !dry_run {
                            if let Some(ref root) = bg_workspace_root {
                                let ontology_ref = bg_ontology.as_deref();
                                if let Err(e) = ontology_sidecar::write_sidecar(root, ontology_ref)
                                {
                                    eprintln!(
                                        "liminis-context-graph: ontology-sidecar: bg WAL replay write failed {:?}: {}",
                                        root, e
                                    );
                                } else if let Ok(mut guard) = bg_ontology_drift.lock() {
                                    *guard = OntologyDriftState::default();
                                }

                                // Per-group clear (issue #451, FR-009): scoped to the group this
                                // background rebuild actually remediated (ADR-0451), mirroring the
                                // streaming path above. Uses `peek_or_load_ontology`, not
                                // `resolve_ontology`, for the same false-alarm-avoidance reason
                                // documented at the streaming path's call site.
                                // Restore a missing identity-set stamp (#776) — before the
                                // drift clear below, mirroring the streaming path.
                                if crate::identity_stamp::restore_stamp_if_absent(
                                    root,
                                    &bg_wal_dir_for_result,
                                    &bg_gid_for_result,
                                ) {
                                    eprintln!(
                                        "liminis-context-graph: identity-stamp: restored stamp for group {:?} from the WAL ontology sidecar",
                                        bg_gid_for_result
                                    );
                                }
                                let group_ontology =
                                    bg_state_for_result.peek_or_load_ontology(&bg_gid_for_result);
                                if let Err(e) = ontology_sidecar::write_group_sidecar(
                                    root,
                                    &bg_gid_for_result,
                                    group_ontology.as_deref(),
                                ) {
                                    eprintln!(
                                        "liminis-context-graph: ontology-sidecar: bg WAL replay group sidecar write failed for {:?}: {}",
                                        bg_gid_for_result, e
                                    );
                                } else {
                                    bg_state_for_result
                                        .clear_group_drift(&bg_gid_for_result, group_ontology);
                                }
                            }
                        }
                    }
                    Ok(Err(e)) => {
                        job.status = JobStatus::Failed;
                        job.error = Some(e.to_string());
                    }
                    Err(e) => {
                        job.status = JobStatus::Failed;
                        job.error = Some(format!("Task panicked: {e}"));
                    }
                }
            }
        }
    });

    // Store the JoinHandle in the job record so shutdown can abort and await it.
    if let Ok(mut jobs) = rebuild_jobs_handle_store.lock() {
        if let Some(job) = jobs.get_mut(&job_id_handle_store) {
            job.spawn_handle = Some(spawn_handle);
        }
    }

    Ok(json!({
        "success": true,
        "job_id": job_id,
        "status": "running",
    }))
}

/// Clears the lbug database (never the WAL directory — the caller is about to replay it) so a
/// `from_seq: 0` `knowledge_rebuild_from_wal` call can proceed without duplicate-primary-key
/// collisions (FR-005). Mirrors `recover_rebuild_from_workspace_wal`'s DB-file-delete + reopen +
/// `state.db` ArcSwap hot-swap pattern (ADR-0003), scoped identically: only the lbug DB file/dir
/// and its `.wal`/`.lock` sidecars are removed.
/// Clears `group_id`'s own graph data (never any other group's, and never the WAL directory —
/// the caller is about to replay it) so a `from_seq: 0` `knowledge_rebuild_from_wal` call can
/// proceed without duplicate-primary-key collisions for that group (FR-005, scoped per group by
/// issue #378 FR-006). Unlike the pre-378 whole-DB-file delete + reopen, this purges via
/// `group_purge::purge_groups` against the already-open DB — group_purge already handles the
/// forced rebind of any foreign pointer into the cleared group within the same transaction, so
/// no `state.db` swap or file deletion is needed here.
async fn clear_group_for_rebuild(
    state: &Arc<AppState>,
    group_id: &str,
    wal_dir: &std::path::Path,
) -> Result<(), Error> {
    let _guard = state.write_lock.write().await;
    let db = load_db(state)?;
    let state_c = Arc::clone(state);
    let gid = group_id.to_string();
    // Read fresh, immediately before the purge: this is the generation the group's post-clear
    // position (below) is scoped to, and the one the caller's subsequent full replay will
    // confirm/overwrite via its own last_committed_seq write (issue #387).
    let generation = crate::wal_generation::read_generation(wal_dir);
    tokio::task::spawn_blocking(move || -> Result<(), Error> {
        let conn = db.connect()?;
        // Mark the indexes unbuilt *before* dropping them, so that if the purge below fails the
        // flag still matches reality and search auto-heal (`build_indices_once`) recreates them
        // (the trailing store only runs on success).
        state_c.indices_built.store(false, Ordering::Release);
        // Drop the FTS indexes *before* purging (issue #649, ADR-0649). The purge deletes rows
        // inside an explicit transaction; deleting through a live FTS index built by an older
        // lbug fails on any non-ASCII term (`FTS index ... is inconsistent`) and the statement-
        // level backstop cannot repair inside a transaction. The replay's own drop (and
        // `indices_built = false` below) still recreate them afterwards; the drop is idempotent
        // and its entries are never flushed (this conn's `executed_mutations` is discarded).
        crate::schema::drop_fts_indexes(&conn);
        let ts = chrono::Utc::now().to_rfc3339();
        let (_, mut grouped) = group_purge::purge_groups(&conn, &[gid.as_str()], &ts, false)?;
        // gid's own bucket (its own deletions, and any forced-rebind write that happened to
        // land back on gid's own edges) is deliberately dropped, never flushed — this purge
        // exists solely to clear room for the from_seq: 0 replay that immediately follows in
        // the same knowledge_rebuild_from_wal call (below, in the caller), and that replay
        // re-derives gid's entire state from gid's own WAL directory. Flushing these mutations
        // into that same directory would inject them into the very history about to be
        // replayed — turning a "recreate then re-delete" sequence into gid's own stream and
        // silently discarding whatever the replay was supposed to reconstruct. Any mutation
        // attributed to a *foreign* owning group is real, independent history for that group
        // and is unaffected by gid's own replay — it must still be flushed to its own stream
        // (issue #385 / ADR-0385).
        grouped.remove(gid.as_str());
        // Every remaining bucket belongs to a foreign group, so each one advances its own
        // group's WAL position (issue #383; generation-scoped by issue #387). Dropping gid's
        // own bucket above also removes the pre-#385 ordering hazard: no flush here can credit
        // gid, so the unconditional "this group is now empty" reset below is never racing an
        // advance of its own position.
        for (group_id, mutations) in grouped {
            let seq = wal_exec::wal_flush_ungrouped(&state_c, &group_id, mutations);
            wal_exec::advance_wal_position(&conn, &group_id, seq, &state_c);
        }
        // Reset this group's WAL position (issue #353 FR-005, scoped per group by issue #378;
        // generation-scoped by issue #387) — its data is freshly empty. The from_seq: 0 rebuild
        // this function exists to enable will overwrite this with the replay's precise
        // last_committed_seq (and its own freshly-read generation) once it completes.
        conn.set_wal_position(&gid, 0, generation.as_deref(), None)?;
        Ok(())
    })
    .await??;

    state.indices_built.store(false, Ordering::Release);
    Ok(())
}

async fn handle_rebuild_status(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let job_id = req.params["job_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Ipc("job_id is required and must be non-empty".to_string()))?
        .to_string();

    let jobs = state
        .rebuild_jobs
        .lock()
        .map_err(|_| Error::Ipc("rebuild_jobs lock poisoned".to_string()))?;

    let Some(job) = jobs.get(&job_id) else {
        return Ok(json!({"status": "not_found"}));
    };

    Ok(json!({
        "job_id": job.job_id,
        "status": job.status.as_str(),
        "mutations_replayed": job.mutations_replayed,
        "wal_files_processed": job.wal_files_processed,
        "wal_files_total": job.wal_files_total,
        "start_time": job.start_time.to_rfc3339(),
        "elapsed_seconds": job.elapsed_seconds(),
        "error": job.error,
        "result": job.result,
    }))
}

// ── Corrections handlers ──────────────────────────────────────────────────────

async fn handle_validate_corrections(state: Arc<AppState>) -> Result<Value, Error> {
    let workspace_root = state.workspace_root.clone().ok_or_else(|| {
        Error::Ipc("LIMINIS_WORKSPACE_ROOT not set; corrections unavailable".to_string())
    })?;

    let db = load_db(&state)?;
    let _guard = state.write_lock.read().await;
    let result = tokio::task::spawn_blocking(move || {
        let conn = db.connect().map_err(|e| Error::Ipc(format!("db: {e}")))?;
        Ok::<_, Error>(corrections::validate_corrections_file(
            &conn,
            &workspace_root,
        ))
    })
    .await??;
    drop(_guard);

    Ok(json!({
        "valid": result.valid,
        "message": result.message,
        "total_corrections": result.total_corrections,
        "unapplied_corrections": result.unapplied_corrections,
        "issues": result.issues,
        "warnings": result.warnings,
    }))
}

async fn handle_apply_corrections(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let workspace_root = state.workspace_root.clone().ok_or_else(|| {
        Error::Ipc("LIMINIS_WORKSPACE_ROOT not set; corrections unavailable".to_string())
    })?;

    let dry_run = req.params["dry_run"].as_bool().unwrap_or(false);

    let db = load_db(&state)?;
    let state_c = Arc::clone(&state);
    let _guard = state.write_lock.write().await;
    let result = tokio::task::spawn_blocking(move || {
        let conn = db.connect().map_err(|e| Error::Ipc(format!("db: {e}")))?;
        let apply_result = corrections::apply_corrections_file(&conn, &workspace_root, dry_run);
        if !dry_run {
            // A corrections file can address entities across several groups in one call, with
            // no single group_id in scope here (FR-004). Routes through the default group's
            // writer, the same documented limitation as handle_delete_by_group.
            let seq =
                wal_exec::wal_flush_ungrouped(&state_c, DEFAULT_GROUP_ID, conn.drain_mutations());
            wal_exec::advance_wal_position(&conn, DEFAULT_GROUP_ID, seq, &state_c);
        }
        Ok::<_, Error>(apply_result)
    })
    .await??;
    drop(_guard);

    let mut resp = json!({
        "success": result.success,
        "applied": result.applied,
        "skipped": result.skipped,
        "errors": result.errors,
        "details": result.details,
    });
    if let Some(msg) = result.message {
        resp["message"] = json!(msg);
    }
    Ok(resp)
}

async fn handle_merge_entities(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let p = &req.params;
    let dry_run = p["dry_run"].as_bool().unwrap_or(false);

    let params = corrections::MergeEntitiesParams {
        canonical_uuid: p["canonical_uuid"].as_str().map(|s| s.to_string()),
        canonical_name: p["canonical_name"].as_str().map(|s| s.to_string()),
        alias_uuids: p["alias_uuids"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default(),
        alias_names: p["alias_names"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default(),
        merge_all_by_name: p["merge_all_by_name"].as_bool().unwrap_or(false),
        kind: if p["kind"].is_null() {
            None
        } else {
            Some(crate::types::normalize_kind(Some(
                p["kind"].as_str().unwrap_or(""),
            ))?)
        },
        group_id: p["group_id"]
            .as_str()
            .unwrap_or(DEFAULT_GROUP_ID)
            .to_string(),
        dry_run,
    };

    let db = load_db(&state)?;
    let state_c = Arc::clone(&state);
    let gid_c = params.group_id.clone();
    let _guard = state.write_lock.write().await;
    let result = tokio::task::spawn_blocking(move || {
        let conn = db.connect().map_err(|e| Error::Ipc(format!("db: {e}")))?;
        let ts = chrono::Utc::now().to_rfc3339();
        let merge_result = corrections::merge_entities(&conn, &params, &ts);
        if !dry_run {
            // Since #371, merge_entities_inner never writes into a group other than the one
            // owning the merge — this call's mutations all belong to gid_c, so (unlike the
            // FR-004-exempt sites) per-operation attribution names it directly.
            let seq = wal_exec::wal_flush_ungrouped(&state_c, &gid_c, conn.drain_mutations());
            wal_exec::advance_wal_position(&conn, &gid_c, seq, &state_c);
        }
        Ok::<_, Error>(merge_result)
    })
    .await??;
    drop(_guard);

    let mut resp = json!({
        "success": result.success,
        "canonical_uuid": result.canonical_uuid,
        "merged_count": result.merged_count,
        "skipped": result.skipped,
        "edges_rewritten": result.edges_rewritten,
        "edges_deduplicated": result.edges_deduplicated,
        "foreign_edges_skipped": result.foreign_edges_skipped,
        "errors": result.errors,
    });

    if let Some(plan) = result.plan {
        let aliases: Vec<Value> = plan
            .aliases
            .into_iter()
            .map(|a| {
                json!({
                    "uuid": a.uuid,
                    "name": a.name,
                    "active_edges": a.active_edges,
                    "duplicate_edges": a.duplicate_edges,
                    "foreign_edges_skipped": a.foreign_edges_skipped,
                })
            })
            .collect();
        resp["plan"] = json!({
            "aliases": aliases,
            "total_edges_rewritten": plan.total_edges_rewritten,
            "total_edges_collapsed": plan.total_edges_collapsed,
            "total_foreign_edges_skipped": plan.total_foreign_edges_skipped,
        });
    }

    Ok(resp)
}

/// Parses one `EndpointSpec` from its JSON wire shape: `{"uuid": "..."}` for an endpoint
/// already known to live in the edge's own `group_id`, or `{"source_group_id": "...",
/// "endpoint_name": "..."}` for a foreign endpoint to be resolved (issue #369 FR-002).
///
/// `kind` is the top-level `source_kind`/`target_kind` (issue #615, D4): an optional kind
/// assertion that applies to foreign endpoints only — supplying one for a `{uuid}` endpoint is a
/// validation error (a uuid already identifies one entity, so a kind would assert nothing).
fn parse_endpoint_spec(v: &Value, kind: Option<String>) -> Result<EndpointSpec, Error> {
    let uuid = v["uuid"].as_str();
    let source_group_id = v["source_group_id"].as_str();
    let endpoint_name = v["endpoint_name"].as_str();
    match (uuid, source_group_id, endpoint_name) {
        (Some(_), None, None) if kind.is_some() => Err(Error::Ipc(
            "source_kind/target_kind apply only to a foreign endpoint \
             ({source_group_id, endpoint_name}), not a {uuid} endpoint"
                .to_string(),
        )),
        (Some(uuid), None, None) => Ok(EndpointSpec::Uuid(uuid.to_string())),
        (None, Some(source_group_id), Some(endpoint_name)) => Ok(EndpointSpec::Foreign {
            source_group_id: source_group_id.to_string(),
            endpoint_name: endpoint_name.to_string(),
            kind,
        }),
        // A request mixing 'uuid' with 'source_group_id'/'endpoint_name' is rejected rather
        // than silently preferring 'uuid' and discarding the foreign pointer fields — an
        // ambiguous request must not be interpreted as if it were a clean intra-group one
        // (FR-002/SC-005: "rejected loudly", not silently downgraded).
        _ => Err(Error::Ipc(
            "endpoint must have either 'uuid' alone, or both 'source_group_id' and \
             'endpoint_name' alone — not a mix, and not a partial foreign pair"
                .to_string(),
        )),
    }
}

fn pointer_to_json(p: &pointer::CrossGroupPointer) -> Value {
    serde_json::to_value(p).unwrap_or(Value::Null)
}

async fn handle_add_cross_group_edge(
    req: &IpcRequest,
    state: Arc<AppState>,
) -> Result<Value, Error> {
    let p = &req.params;
    let name = p["name"].as_str().unwrap_or("").to_string();
    let group_id = p["group_id"]
        .as_str()
        .unwrap_or(DEFAULT_GROUP_ID)
        .to_string();
    let fact = p["fact"].as_str().unwrap_or("").to_string();
    let valid_at = p["valid_at"].as_str().map(|s| s.to_string());
    let relation_type = p["relation_type"].as_str().map(|s| s.to_string());
    let opt_kind = |key: &str| -> Result<Option<String>, Error> {
        if p[key].is_null() {
            return Ok(None);
        }
        crate::types::normalize_kind(Some(p[key].as_str().unwrap_or(""))).map(Some)
    };
    let source = parse_endpoint_spec(&p["source"], opt_kind("source_kind")?)?;
    let target = parse_endpoint_spec(&p["target"], opt_kind("target_kind")?)?;

    let fact_embedding = state.embedder.embed(&fact, EmbedRole::Document).await?;

    let db = load_db(&state)?;
    let state_c = Arc::clone(&state);
    let gid_c = group_id.clone();
    let _guard = state.write_lock.write().await;
    let edge = tokio::task::spawn_blocking(move || {
        let conn = db.connect().map_err(|e| Error::Ipc(format!("db: {e}")))?;
        let ts = chrono::Utc::now().to_rfc3339();
        let edge = cross_group::create_cross_group_edge(
            &conn,
            CreateCrossGroupEdgeParams {
                name,
                source,
                target,
                group_id,
                fact,
                fact_embedding,
                valid_at,
                relation_type,
            },
            &ts,
        )?;
        // The new RelatesToNode_ edge is owned by gid_c alone — its two endpoints may point into
        // other groups, but the mutation itself belongs to exactly one group (FR-004).
        let seq = wal_exec::wal_flush_ungrouped(&state_c, &gid_c, conn.drain_mutations());
        wal_exec::advance_wal_position(&conn, &gid_c, seq, &state_c);
        Ok::<_, Error>(edge)
    })
    .await??;
    drop(_guard);

    let pointers = pointer::read_pointers(&edge.attributes);
    Ok(json!({
        "uuid": edge.uuid,
        "name": edge.name,
        "group_id": edge.group_id,
        "source_node_uuid": edge.source_node_uuid,
        "target_node_uuid": edge.target_node_uuid,
        "fact": edge.fact,
        "cross_group_pointers": {
            "src": pointers.get(EndpointSide::Src).map(pointer_to_json),
            "dst": pointers.get(EndpointSide::Dst).map(pointer_to_json),
        }
    }))
}

async fn handle_rebind_pointers(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let source_group_id = req.params["source_group_id"]
        .as_str()
        .ok_or_else(|| Error::Ipc("source_group_id is required".to_string()))?
        .to_string();

    let db = load_db(&state)?;
    let state_c = Arc::clone(&state);
    let _guard = state.write_lock.write().await;
    let counts = tokio::task::spawn_blocking(move || {
        let conn = db.connect().map_err(|e| Error::Ipc(format!("db: {e}")))?;
        let ts = chrono::Utc::now().to_rfc3339();
        let (counts, grouped) = cross_group::rebind_pointers(&conn, &source_group_id, &ts)?;
        // Rebinds every pointer whose source_group_id matches, regardless of which group owns
        // the RelatesToNode_ row carrying it — `grouped` already attributes each mutation to
        // that owning group (issue #385 / ADR-0385), never source_group_id itself and never the
        // default group. Flush each bucket to its own group's writer, advancing that same
        // group's applied_seq (issue #383).
        for (group_id, mutations) in grouped {
            let seq = wal_exec::wal_flush_ungrouped(&state_c, &group_id, mutations);
            wal_exec::advance_wal_position(&conn, &group_id, seq, &state_c);
        }
        Ok::<_, Error>(counts)
    })
    .await??;
    drop(_guard);

    Ok(json!({
        "checked": counts.checked,
        "bound": counts.bound,
        "unbound": counts.unbound,
        "ambiguous": counts.ambiguous,
        "invalidated_self_loop": counts.invalidated_self_loop,
        "invalidated_duplicate": counts.invalidated_duplicate,
        "staleness_skipped": counts.staleness_skipped,
    }))
}

/// Extracts a JSON object param as its serialized string form, defaulting to `"{}"` when
/// absent or not an object — the shared `attributes` convention both assert tools use (issue
/// #379 FR-005/FR-020), matching the existing `attributes: String` field on entity/edge rows.
fn attributes_param_to_string(p: &Value) -> String {
    match p {
        Value::Object(_) => p.to_string(),
        _ => "{}".to_string(),
    }
}

/// Resolves the target entity for `knowledge_assert_entity` and, if found, updates it in place
/// (rename-collision guard + `update_entity_core` + WAL flush). Shared verbatim by both the
/// pre-embed and post-embed resolution passes (issue #543 FR-003/FR-004/FR-008) so the
/// rename-collision guard and `Merged`-forwarding walk can never drift apart between the two
/// call sites. Returns `Some(uuid)` when an existing entity was resolved (and updated);
/// `None` when no matching entity exists and the caller must create one.
///
/// `entity_uuid` is only ever `Some` on the first (pre-embed) pass — `resolve_entity_by_uuid`
/// either finds the row or hard-errors, so a uuid-addressed call never reaches the "not found,
/// go create one" branch and therefore never needs a second, post-embed pass.
#[allow(clippy::too_many_arguments)]
fn resolve_and_update_entity(
    conn: &db::Conn<'_>,
    state: &AppState,
    group_id: &str,
    gid_wal: &str,
    entity_uuid: Option<&str>,
    name: &str,
    kind: &str,
    kind_explicit: bool,
    labels: &[String],
    summary: &str,
    attributes: &str,
    aliases: &[String],
) -> Result<Option<String>, Error> {
    let resolved = if let Some(eu) = entity_uuid {
        let e = assert::resolve_entity_by_uuid(conn, group_id, eu)?;
        // Kind is immutable (issue #615): an explicitly supplied `kind` must match the entity
        // `entity_uuid` resolved. An omitted kind on a uuid-addressed call asserts nothing.
        if kind_explicit && e.kind != kind {
            return Err(Error::Ipc(format!(
                "entity_uuid '{eu}' is kind '{}', but kind '{kind}' was supplied: an entity's \
                 kind is immutable — assert a new entity of kind '{kind}' instead",
                e.kind
            )));
        }
        Some(e)
    } else {
        // Writes are kind-scoped (issue #615 D2): a name-only assert means the default kind and
        // can never reach into another kind's node.
        match assert::resolve_entity_by_name(conn, group_id, name, assert::KindScope::Exact(kind))?
        {
            assert::Resolved::Existing(existing) => Some(*existing),
            assert::Resolved::NotFound => None,
        }
    };

    let Some(existing) = resolved else {
        return Ok(None);
    };

    // Resolution (by uuid, or by name forwarded through a Merged tombstone) can land
    // `existing` on an entity whose current name differs from the caller-supplied `name` — an
    // implicit rename. Guard against that rename silently colliding with a *different active*
    // entity already holding the target name in this group: `get_entity_by_name_ci`/
    // `_with_scan_fallback` return one deterministic winner regardless of `Merged` status, so an
    // unguarded rename could make one of two same-named active entities unreachable by future
    // by-name resolution (including `knowledge_assert_relationship`'s endpoint resolution),
    // undermining FR-011's "(name, group_id)" idempotency key. `count_active_entities_by_name_ci`
    // excludes `Merged` tombstones (matching `cross_group::resolve_endpoint`'s own
    // ambiguity-detection convention), so reusing a still-Merged tombstone's old name — as the
    // by-name Merged-forwarding path routinely does — is correctly not treated as a collision.
    // On the post-embed pass, this check runs against whatever exists *now*, so a collision that
    // only came into being during the dropped-lock window (issue #543 edge case) is still caught.
    if existing.name.trim().to_lowercase() != name.trim().to_lowercase()
        && conn.count_active_entities_by_name_ci(name, group_id, Some(&existing.kind))? > 0
    {
        // Kind-scoped (issue #615): a rename collides only with an active entity of the same
        // kind; an equal name under another kind is a different identity.
        return Err(Error::Ipc(format!(
            "cannot rename entity '{}' to '{name}': an active entity of kind '{}' in group \
             '{group_id}' already uses that name",
            existing.uuid, existing.kind
        )));
    }
    conn.update_entity_core(&existing, name, labels, summary, attributes)?;
    // Host-supplied aliases (#959) are added to the stored set — unlike `summary`/`attributes`/
    // `labels` they never replace it — read fresh under this lock and logged as the final list,
    // in a statement of their own. Omitted, null and `[]` leave the entity untouched.
    if !aliases.is_empty() {
        let stored = conn
            .get_entity_alias_state(&existing.uuid)?
            .map(|(_, a)| a)
            .unwrap_or_default();
        let merged = crate::aliases::union_aliases(&stored, aliases, name);
        if merged != stored {
            conn.update_entity_aliases(&existing.uuid, &merged)?;
        }
    }
    let seq = wal_exec::wal_flush_ungrouped(state, gid_wal, conn.drain_mutations());
    wal_exec::advance_wal_position(conn, gid_wal, seq, state);
    Ok(Some(existing.uuid))
}

/// `knowledge_assert_entity` (issue #379): creates or updates a single entity identified by
/// `name` (or, if `entity_uuid` is supplied, by that strict group-scoped UUID lookup — FR-007)
/// within `group_id`. Resolution (including forward-through-`Merged` per FR-008/FR-009) is
/// delegated to `assert::resolve_entity_by_name`/`resolve_entity_by_uuid`; this handler owns
/// param parsing, the create-vs-update branch (FR-010/FR-011), and the embed-with-fallback step
/// (FR-012/FR-026). Existence is resolved *before* any embedding is computed (issue #444): the
/// embedder is only ever called on the branch that creates a new row, since
/// `update_entity_core` never persists an embedding — see its doc comment. `summary` always
/// fully replaces the prior value — a re-assert that omits it clears it, matching
/// `attributes`/`labels`.
///
/// The create branch runs in two separately-guarded passes (issue #543): `write_lock` is held
/// only for the pre-embed resolution and, symmetrically, only for the post-embed
/// resolve-and-insert — never across the intervening `state.embedder.embed(...).await` calls.
/// `write_lock` is the only thing preventing two concurrent creates of the same not-yet-existing
/// `(name, group_id)` from both inserting, so the post-embed pass re-runs the exact same
/// resolution (`resolve_and_update_entity`) under a freshly-acquired guard immediately before
/// the insert: if a concurrent writer created or altered this entity while this call's lock was
/// dropped for the embed, this call takes the update path against that row instead of inserting
/// a duplicate (FR-003/FR-004/FR-006), and the just-computed embedding is simply discarded
/// (FR-005 — the loser's response must be indistinguishable from an ordinary update).
async fn handle_assert_entity(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let p = &req.params;
    let name = p["name"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| Error::Ipc("name is required".to_string()))?
        .to_string();
    let entity_uuid = p["entity_uuid"].as_str().map(|s| s.to_string());
    let group_id = p["group_id"]
        .as_str()
        .unwrap_or(DEFAULT_GROUP_ID)
        .to_string();
    let labels: Vec<String> = p["labels"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| vec!["Entity".to_string()]);
    let summary = p["summary"].as_str().unwrap_or("").to_string();
    let attributes = attributes_param_to_string(&p["attributes"]);
    // `aliases` (#959): optional array of alternative names; omitted or null means none. Entries
    // are normalised and de-duplicated downstream by `aliases::union_aliases`, which also drops
    // blank entries and any equal to the entity's own name.
    let aliases: Vec<String> = match &p["aliases"] {
        Value::Null => Vec::new(),
        Value::Array(arr) => arr
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| Error::Ipc("aliases must be an array of strings".to_string()))
            })
            .collect::<Result<_, _>>()?,
        _ => {
            return Err(Error::Ipc(
                "aliases must be an array of strings".to_string(),
            ))
        }
    };
    // `kind` (issue #615, FR-003/FR-012): omitted ⇒ the default kind `Entity` — a write only ever
    // acts on one kind (D2). A supplied kind is validated and, if absent from `labels`, appended
    // by `labels_with_kind` (after `Entity`) on both the create and the update path.
    let kind_explicit = !p["kind"].is_null();
    let kind = crate::types::normalize_kind(p["kind"].as_str().or(if kind_explicit {
        Some("")
    } else {
        None
    }))?;

    let db = load_db(&state)?;
    let gid_wal = group_id.clone();

    // Pass 1: acquire the lock, resolve, and — if the entity already exists — update it in
    // place and flush, all within this one guard's scope. The guard drops at the end of this
    // block regardless of which branch `resolve_and_update_entity` took.
    let pass1_uuid = {
        let _guard = state.write_lock.write().await;
        let db1 = Arc::clone(&db);
        let state1 = Arc::clone(&state);
        let gid1 = gid_wal.clone();
        let group_id1 = group_id.clone();
        let name1 = name.clone();
        let kind1 = kind.clone();
        let labels1 = labels.clone();
        let summary1 = summary.clone();
        let attributes1 = attributes.clone();
        let aliases1 = aliases.clone();
        let entity_uuid1 = entity_uuid.clone();
        tokio::task::spawn_blocking(move || {
            let conn = db1.connect().map_err(|e| Error::Ipc(format!("db: {e}")))?;
            resolve_and_update_entity(
                &conn,
                &state1,
                &group_id1,
                &gid1,
                entity_uuid1.as_deref(),
                &name1,
                &kind1,
                kind_explicit,
                &labels1,
                &summary1,
                &attributes1,
                &aliases1,
            )
        })
        .await??
    };

    let (entity_uuid_out, created, name_embed_err, summary_embed_err) = match pass1_uuid {
        Some(uuid) => (uuid, false, None, None),
        None => {
            // Not found on Pass 1 — compute the embedding(s) with no lock held (FR-001).
            let (name_embedding, name_embed_err) =
                match state.embedder.embed(&name, EmbedRole::Document).await {
                    Ok(v) => (v, None),
                    // `Entity.name_embedding` is a fixed-size `FLOAT[N]` column (Kuzu ARRAY, not a
                    // variable-length LIST) — a literal zero-length vector fails to bind with a
                    // Conversion exception ("Unsupported casting LIST with incorrect list entry to
                    // ARRAY"). A same-dimension zero vector is the only physically valid stand-in
                    // for "no embedding" this schema can store on create.
                    Err(e) => (vec![0.0f32; state.embedder.dim()], Some(e.to_string())),
                };

            // `summary_embedding` (issue #470), mirroring `name_embedding`'s embed-with-fallback
            // shape exactly. Per ADR-0314, an empty `summary` is a legitimate, common state, not
            // an error: it's never sent to the embedder, and gets the same zero-vector sentinel
            // a genuine embedder failure would produce.
            let (summary_embedding, summary_embed_err) = if summary.trim().is_empty() {
                (vec![0.0f32; state.embedder.dim()], None)
            } else {
                match state.embedder.embed(&summary, EmbedRole::Document).await {
                    Ok(v) => (v, None),
                    Err(e) => (vec![0.0f32; state.embedder.dim()], Some(e.to_string())),
                }
            };

            // Pass 2: re-acquire the lock and re-resolve from scratch (FR-003) — a concurrent
            // writer may have created or altered this exact `(name, group_id)` while the lock
            // was dropped for the embed above. `entity_uuid` is never re-supplied here: Pass 1
            // only reaches this branch via the by-name resolution path (see
            // `resolve_and_update_entity`'s doc comment).
            let _guard = state.write_lock.write().await;
            let db2 = Arc::clone(&db);
            let state2 = Arc::clone(&state);
            let gid2 = gid_wal.clone();
            let group_id2 = group_id.clone();
            let name2 = name.clone();
            let kind2 = kind.clone();
            let labels2 = labels.clone();
            let summary2 = summary.clone();
            let attributes2 = attributes.clone();
            let aliases2 = aliases.clone();
            let (uuid, race_created) = tokio::task::spawn_blocking(move || {
                let conn = db2.connect().map_err(|e| Error::Ipc(format!("db: {e}")))?;
                if let Some(uuid) = resolve_and_update_entity(
                    &conn,
                    &state2,
                    &group_id2,
                    &gid2,
                    None,
                    &name2,
                    &kind2,
                    kind_explicit,
                    &labels2,
                    &summary2,
                    &attributes2,
                    &aliases2,
                )? {
                    // Lost the race: a concurrent writer created or altered this entity while
                    // this call's lock was dropped for the embed. Take the update path against
                    // it (FR-004/FR-006) — the just-computed embedding above is discarded.
                    return Ok::<_, Error>((uuid, false));
                }
                let ts = chrono::Utc::now().to_rfc3339();
                let row_aliases = crate::aliases::union_aliases(&[], &aliases2, &name2);
                let row = EntityRow {
                    ingested_at: String::new(),
                    uuid: Uuid::new_v4().to_string(),
                    name: name2,
                    group_id: group_id2,
                    labels: labels2,
                    kind: kind2,
                    created_at: ts,
                    name_embedding,
                    summary: summary2,
                    attributes: attributes2,
                    episode_uuids: vec![],
                    source_descriptions: vec![],
                    summary_embedding,
                    aliases: row_aliases,
                };
                conn.insert_entity(&row)?;
                let seq = wal_exec::wal_flush_ungrouped(&state2, &gid2, conn.drain_mutations());
                wal_exec::advance_wal_position(&conn, &gid2, seq, &state2);
                Ok::<_, Error>((row.uuid, true))
            })
            .await??;
            drop(_guard);

            if race_created {
                (uuid, true, name_embed_err, summary_embed_err)
            } else {
                // FR-005: the loser's response must be indistinguishable from an ordinary
                // update, so the (possibly failed) embed from above is not surfaced as a
                // warning.
                (uuid, false, None, None)
            }
        }
    };

    // The embedder is only ever called on the create branch above, so an embed error can only
    // ever coincide with `created == true` — there is no "left unchanged" case to report.
    let mut warnings: Vec<String> = Vec::new();
    if let Some(e) = name_embed_err {
        warnings.push(format!(
            "embedder unavailable; stored a zero-vector name_embedding: {e}"
        ));
    }
    if let Some(e) = summary_embed_err {
        warnings.push(format!(
            "embedder unavailable; stored a zero-vector summary_embedding: {e}"
        ));
    }
    let embedding_warning = (!warnings.is_empty()).then(|| warnings.join("; "));

    Ok(json!({
        "entity_uuid": entity_uuid_out,
        "created": created,
        "embedding_warning": embedding_warning,
    }))
}

/// Resolves the target edge for `knowledge_assert_relationship` by its endpoint UUIDs and, if
/// found, updates it in place (`update_relates_to_core` + WAL flush). Shared verbatim by both
/// the pre-embed and post-embed resolution passes (issue #543 FR-003/FR-004) so the two call
/// sites can never drift apart.
///
/// Before checking for an existing edge, re-resolves `source_uuid`/`target_uuid` through
/// `assert::resolve_entity_by_uuid` — a no-op unless an endpoint has since been merged into
/// another entity (`knowledge_merge_entities`, which also takes `write_lock`), in which case it
/// forwards through the `Merged` chain to the current canonical uuid, exactly like every other
/// by-name/by-uuid resolution path in this codebase. This matters specifically on the post-embed
/// pass: pre-#543, `write_lock` was held continuously from endpoint resolution through the
/// insert, so a concurrent merge of an endpoint was structurally impossible (`merge_entities`
/// itself needs the same lock). Narrowing the critical section opened a real window — the width
/// of the embedder round trip — in which a merge can tombstone an endpoint (add the `Merged`
/// label; the row and its uuid are not deleted) before this pass re-acquires the lock.
/// `insert_relates_to_edge`'s `MATCH (src:Entity {uuid: $src})` does not filter out `Merged`
/// nodes, so without this re-resolution step a newly created edge could silently attach to a
/// stale, tombstoned endpoint instead of the canonical entity a caller resolving the same name
/// fresh would land on (review finding on the initial version of this PR).
///
/// Returns `(existing_edge_uuid, canonical_source_uuid, canonical_target_uuid)` — `Some(uuid)`
/// when an active matching edge was resolved (and updated) against the *canonical* endpoints;
/// `None` when no matching edge exists and the caller must create one, using the returned
/// canonical uuids rather than the ones originally passed in.
#[allow(clippy::too_many_arguments)]
fn resolve_and_update_edge(
    conn: &db::Conn<'_>,
    state: &AppState,
    group_id: &str,
    gid_wal: &str,
    source_uuid: &str,
    target_uuid: &str,
    predicate: &str,
    fact: &str,
    valid_at: Option<&str>,
    relation_type: Option<&str>,
    attributes: &str,
) -> Result<(Option<String>, String, String), Error> {
    let source_uuid = assert::resolve_entity_by_uuid(conn, group_id, source_uuid)?.uuid;
    let target_uuid = assert::resolve_entity_by_uuid(conn, group_id, target_uuid)?.uuid;
    let Some(uuid) =
        conn.find_active_relates_to_uuid(&source_uuid, &target_uuid, predicate, group_id)?
    else {
        return Ok((None, source_uuid, target_uuid));
    };
    // FR-010 (issue #705, resolves #405): an assertion never overwrites an extracted edge's
    // content. An edge with a producing episode records what that episode said; rewriting its
    // `fact` in place would make the episode no longer back it. Treat it as "no match" so the
    // caller creates a separate, `assertion`-warranted edge. Today the extracted `"A → B"` naming
    // keeps this from matching by accident; this makes it structural.
    if conn
        .get_edge_belief_rows(std::slice::from_ref(&uuid))?
        .get(&uuid)
        .is_some_and(|r| !r.episodes.is_empty())
    {
        return Ok((None, source_uuid, target_uuid));
    }
    conn.update_relates_to_core(&uuid, fact, valid_at, relation_type, attributes)?;
    let seq = wal_exec::wal_flush_ungrouped(state, gid_wal, conn.drain_mutations());
    wal_exec::advance_wal_position(conn, gid_wal, seq, state);
    Ok((Some(uuid), source_uuid, target_uuid))
}

/// `knowledge_assert_relationship` (issue #379): creates or updates a single directed edge
/// between two entities resolved by name — strictly within the call's own `group_id`
/// (FR-013/FR-014), never falling back to a cross-group search — naming
/// `knowledge_add_cross_group_edge` in the error when a name doesn't resolve (FR-015). The
/// upsert match is `(source_node_uuid, predicate, target_node_uuid, group_id)` via
/// `find_active_relates_to_uuid` (FR-016/FR-017): `predicate` is bound to `RelatesToEdge.name`,
/// the same field `has_directed_edge`/`knowledge_add_cross_group_edge` already treat as an
/// edge's identity label, not a free-text description. `valid_at`, when supplied, is validated
/// and normalized before any write (FR-022). Existence is resolved *before* any embedding is
/// computed (issue #444): the embedder is only ever called on the branch that creates a new
/// edge, since `update_relates_to_core` never persists an embedding — see its doc comment.
///
/// The create branch runs in two separately-guarded passes (issue #543), mirroring
/// `handle_assert_entity`: `write_lock` is held only for the pre-embed endpoint
/// resolution/edge-lookup and, symmetrically, only for the post-embed resolve-and-insert —
/// never across the intervening `state.embedder.embed(&fact, EmbedRole::Document).await` call. The post-embed pass
/// re-runs `resolve_and_update_edge` under a freshly-acquired guard immediately before the
/// insert, using the endpoint UUIDs resolved in Pass 1 as a starting point but re-canonicalizing
/// them (see that function's doc comment) in case either endpoint was merged into another entity
/// while the lock was dropped: if a concurrent writer created this exact edge (against the
/// canonical endpoints) while this call's lock was dropped for the embed, this call takes the
/// update path against that row instead of inserting a duplicate (FR-003/FR-004/FR-006),
/// discarding the just-computed embedding (FR-005).
async fn handle_assert_relationship(
    req: &IpcRequest,
    state: Arc<AppState>,
) -> Result<Value, Error> {
    let p = &req.params;
    let source_name = p["source_name"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| Error::Ipc("source_name is required".to_string()))?
        .to_string();
    let target_name = p["target_name"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| Error::Ipc("target_name is required".to_string()))?
        .to_string();
    let predicate = p["predicate"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| Error::Ipc("predicate is required".to_string()))?
        .to_string();
    let group_id = p["group_id"]
        .as_str()
        .unwrap_or(DEFAULT_GROUP_ID)
        .to_string();
    let fact = p["fact"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("{source_name} {predicate} {target_name}"));
    let attributes = attributes_param_to_string(&p["attributes"]);
    let relation_type = p["relation_type"].as_str().map(|s| s.to_string());
    let valid_at = match p["valid_at"].as_str() {
        Some(raw) => Some(db::validate_and_normalize_valid_at(raw)?),
        None => None,
    };
    // Endpoint kinds (issue #615, FR-004). Endpoints are always *existing* entities here
    // (`assert_relationship` never creates one), so this is D2's read rule: a supplied kind
    // resolves exactly; an omitted kind spans all kinds and a multi-kind match is an ambiguity
    // error, never a silent pick.
    let parse_kind = |key: &str| -> Result<Option<String>, Error> {
        if p[key].is_null() {
            return Ok(None);
        }
        crate::types::normalize_kind(Some(p[key].as_str().unwrap_or(""))).map(Some)
    };
    let source_kind = parse_kind("source_kind")?;
    let target_kind = parse_kind("target_kind")?;

    let db = load_db(&state)?;
    let gid_wal = group_id.clone();

    /// Fields carried from Pass 1 to Pass 2 when no active edge was found — everything needed
    /// to re-check and, if the check still comes up empty, build the new edge.
    struct ToCreate {
        source_uuid: String,
        target_uuid: String,
        predicate: String,
        group_id: String,
        fact: String,
        valid_at: Option<String>,
        relation_type: Option<String>,
        attributes: String,
    }

    // Pass 1: acquire the lock, resolve both endpoints and the edge, and — if an active
    // matching edge already exists — update it in place and flush, all within this one guard's
    // scope. The guard drops at the end of this block regardless of which branch was taken.
    let pass1 = {
        let _guard = state.write_lock.write().await;
        let db1 = Arc::clone(&db);
        let state1 = Arc::clone(&state);
        let gid1 = gid_wal.clone();
        let group_id1 = group_id.clone();
        let source_name1 = source_name.clone();
        let target_name1 = target_name.clone();
        let source_kind1 = source_kind.clone();
        let target_kind1 = target_kind.clone();
        let predicate1 = predicate.clone();
        let fact1 = fact.clone();
        let valid_at1 = valid_at.clone();
        let relation_type1 = relation_type.clone();
        let attributes1 = attributes.clone();
        tokio::task::spawn_blocking(move || {
            let conn = db1.connect().map_err(|e| Error::Ipc(format!("db: {e}")))?;

            let resolve_or_err = |n: &str, kind: &Option<String>| -> Result<EntityRow, Error> {
                match assert::resolve_entity_by_name(
                    &conn,
                    &group_id1,
                    n,
                    assert::KindScope::for_read(kind.as_deref()),
                )? {
                    assert::Resolved::Existing(existing) => Ok(*existing),
                    assert::Resolved::NotFound => Err(Error::Ipc(format!(
                        "'{n}' does not exist in group '{group_id1}' — \
                         knowledge_assert_relationship only resolves endpoints within its own \
                         group_id and never falls back to a cross-group search; use \
                         knowledge_add_cross_group_edge to connect entities across groups"
                    ))),
                }
            };
            let source = resolve_or_err(&source_name1, &source_kind1)?;
            let target = resolve_or_err(&target_name1, &target_kind1)?;

            let (existing, source_uuid, target_uuid) = resolve_and_update_edge(
                &conn,
                &state1,
                &group_id1,
                &gid1,
                &source.uuid,
                &target.uuid,
                &predicate1,
                &fact1,
                valid_at1.as_deref(),
                relation_type1.as_deref(),
                &attributes1,
            )?;
            if let Some(uuid) = existing {
                return Ok::<_, Error>(Ok(uuid));
            }
            // Nothing was mutated on this branch, so there is nothing to flush — the embedder
            // (async) runs next, then a second, freshly-guarded pass re-checks and inserts.
            Ok(Err(ToCreate {
                source_uuid,
                target_uuid,
                predicate: predicate1,
                group_id: group_id1,
                fact: fact1,
                valid_at: valid_at1,
                relation_type: relation_type1,
                attributes: attributes1,
            }))
        })
        .await??
    };

    let (edge_uuid, created, embed_err) = match pass1 {
        Ok(uuid) => (uuid, false, None),
        Err(ToCreate {
            source_uuid,
            target_uuid,
            predicate,
            group_id,
            fact,
            valid_at,
            relation_type,
            attributes,
        }) => {
            // Not found on Pass 1 — compute the embedding with no lock held (FR-002).
            let (fact_embedding, embed_err) =
                match state.embedder.embed(&fact, EmbedRole::Document).await {
                    Ok(v) => (v, None),
                    // RelatesToNode_.fact_embedding is a fixed-size FLOAT[N] column, so a
                    // same-dimension zero vector — not a literal empty Vec — is the only physically
                    // valid "no embedding" stand-in on create.
                    Err(e) => (vec![0.0f32; state.embedder.dim()], Some(e.to_string())),
                };

            // Pass 2: re-acquire the lock and re-check the edge identity tuple (FR-003) using
            // the endpoint UUIDs resolved in Pass 1 — a concurrent writer may have created this
            // exact edge, or merged one of its endpoints into another entity, while the lock was
            // dropped for the embed above. `resolve_and_update_edge` re-canonicalizes both
            // endpoints before checking, so a mid-race merge is forwarded correctly rather than
            // silently attaching the new edge to a tombstoned entity.
            let _guard = state.write_lock.write().await;
            let db2 = Arc::clone(&db);
            let state2 = Arc::clone(&state);
            let gid2 = gid_wal.clone();
            let group_id2 = group_id.clone();
            let predicate2 = predicate.clone();
            let fact2 = fact.clone();
            let valid_at2 = valid_at.clone();
            let relation_type2 = relation_type.clone();
            let attributes2 = attributes.clone();
            let source_uuid2 = source_uuid.clone();
            let target_uuid2 = target_uuid.clone();
            let (uuid, race_created) = tokio::task::spawn_blocking(move || {
                let conn = db2.connect().map_err(|e| Error::Ipc(format!("db: {e}")))?;
                let (existing, source_uuid2, target_uuid2) = resolve_and_update_edge(
                    &conn,
                    &state2,
                    &group_id2,
                    &gid2,
                    &source_uuid2,
                    &target_uuid2,
                    &predicate2,
                    &fact2,
                    valid_at2.as_deref(),
                    relation_type2.as_deref(),
                    &attributes2,
                )?;
                if let Some(uuid) = existing {
                    // Lost the race: a concurrent writer created this edge (against the
                    // canonical endpoints) while this call's lock was dropped for the embed.
                    // Take the update path against it (FR-004/FR-006) — the just-computed
                    // embedding above is discarded.
                    return Ok::<_, Error>((uuid, false));
                }
                let ts = chrono::Utc::now().to_rfc3339();
                let edge = RelatesToEdge {
                    ingested_at: String::new(),
                    uuid: Uuid::new_v4().to_string(),
                    name: predicate2,
                    source_node_uuid: source_uuid2,
                    target_node_uuid: target_uuid2,
                    group_id: group_id2,
                    fact: fact2,
                    fact_embedding,
                    created_at: ts,
                    valid_at: valid_at2,
                    invalid_at: None,
                    attributes: attributes2,
                    relation_type: relation_type2,
                    episode_uuids: vec![],
                    source_descriptions: vec![],
                    episodes: vec![],
                    warrant: Some("assertion".to_string()),
                    valid_at_source: None,
                };
                conn.insert_relates_to_edge(&edge)?;
                let seq = wal_exec::wal_flush_ungrouped(&state2, &gid2, conn.drain_mutations());
                wal_exec::advance_wal_position(&conn, &gid2, seq, &state2);
                Ok::<_, Error>((edge.uuid, true))
            })
            .await??;
            drop(_guard);

            if race_created {
                (uuid, true, embed_err)
            } else {
                // FR-005: the loser's response must be indistinguishable from an ordinary
                // update, so the (possibly failed) embed from above is not surfaced as a
                // warning.
                (uuid, false, None)
            }
        }
    };

    // The embedder is only ever called on the create branch above, so an embed error can only
    // ever coincide with `created == true` — there is no "left unchanged" case to report.
    let embedding_warning = embed_err
        .map(|e| format!("embedder unavailable; stored a zero-vector fact_embedding: {e}"));

    Ok(json!({
        "edge_uuid": edge_uuid,
        "created": created,
        "embedding_warning": embedding_warning,
    }))
}

async fn handle_reprocess_entity_types(
    req: &IpcRequest,
    state: Arc<AppState>,
    progress_tx: Option<UnboundedSender<Value>>,
) -> Result<Value, Error> {
    state.workspace_root.as_ref().ok_or_else(|| {
        Error::Ipc("LIMINIS_WORKSPACE_ROOT not set; corrections unavailable".to_string())
    })?;

    let group_id = req.params["group_id"]
        .as_str()
        .unwrap_or(DEFAULT_GROUP_ID)
        .to_string();

    // Parse scope (default: untyped preserves pre-#177 behavior).
    let scope = match req.params["scope"].as_str().unwrap_or("untyped") {
        "untyped" => corrections::ReprocessScope::Untyped,
        "off_ontology" => corrections::ReprocessScope::OffOntology,
        "all" => corrections::ReprocessScope::All,
        other => {
            return Ok(json!({
                "success": false,
                "error": format!(
                    "unknown scope '{other}'; valid values: untyped, off_ontology, all"
                ),
            }));
        }
    };
    let dry_run = req.params["dry_run"].as_bool().unwrap_or(false);

    // issue #446 FR-005: resolve this group's own ontology (falling back to the workspace-wide
    // one) rather than reading state.ontology directly, so reprocessing only ever constrains
    // classification to this group's own vocabulary.
    let resolved_ontology = state.resolve_ontology(&group_id);

    // Scopes that constrain classification to the ontology require an ontology to be loaded.
    let requires_ontology = matches!(
        scope,
        corrections::ReprocessScope::OffOntology | corrections::ReprocessScope::All
    );
    if requires_ontology && resolved_ontology.is_none() {
        return Ok(json!({
            "success": false,
            "error": format!(
                "scope '{scope_str}' requires an ontology to be configured",
                scope_str = if matches!(scope, corrections::ReprocessScope::OffOntology) {
                    "off_ontology"
                } else {
                    "all"
                }
            ),
        }));
    }

    // Pre-extract ancestor_map and allowed type names before async/spawn_blocking boundaries.
    let ancestor_map: HashMap<String, Vec<String>> = resolved_ontology
        .as_deref()
        .map(|o| o.ancestor_map.clone())
        .unwrap_or_default();
    let ontology_type_names: Option<std::collections::HashSet<String>> = if requires_ontology {
        let names = resolved_ontology.as_deref().unwrap().entity_type_names();
        if names.is_empty() {
            return Ok(json!({
                "success": false,
                "error": "the configured ontology declares no entity types; scope requires at \
                          least one declared entity type to constrain classification",
            }));
        }
        // `extract: false` types (#637) stay in the declared set above (so an asserted entity of
        // such a type is not an off-ontology candidate) but are never offered as a target.
        if resolved_ontology
            .as_deref()
            .unwrap()
            .extractable_entity_types()
            .next()
            .is_none()
        {
            return Ok(json!({
                "success": false,
                "error": "every declared entity type is `extract: false`; reprocessing has no \
                          extractable type to classify into",
            }));
        }
        Some(names)
    } else {
        None
    };

    // Phase A (read lock): collect candidate entities based on scope.
    let db = load_db(&state)?;
    let group_id_a = group_id.clone();
    let ontology_type_names_a = ontology_type_names.clone();
    let _read_guard = state.write_lock.read().await;
    let entities = tokio::task::spawn_blocking(move || {
        let conn = db.connect().map_err(|e| Error::Ipc(format!("db: {e}")))?;
        corrections::list_entities_for_scope(
            &conn,
            &group_id_a,
            scope,
            ontology_type_names_a.as_ref(),
        )
    })
    .await??;
    drop(_read_guard);

    if entities.is_empty() {
        if dry_run {
            return Ok(json!({
                "would_reclassify_count": 0,
                "plan": [],
                "failed_count": 0,
                "failed_batches": 0,
            }));
        }
        return Ok(json!({
            "success": true,
            "reclassified_count": 0,
            "unchanged_count": 0,
            "failed_count": 0,
            "failed_batches": 0,
            "group_id": group_id,
        }));
    }

    // Build the allowed_types list for constrained scopes (sorted for deterministic prompts).
    // The menu is the extractable subset only (#637): reprocessing never retypes into an
    // `extract: false` type.
    let allowed_types: Option<Vec<String>> = if ontology_type_names.is_some() {
        resolved_ontology.as_deref().map(|o| {
            let mut v: Vec<String> = o.extractable_entity_type_names().into_iter().collect();
            v.sort_unstable();
            v
        })
    } else {
        None
    };

    // Phase B (no lock): classify entities via LLM in batches.
    let pairs: Vec<(String, String)> = entities
        .iter()
        .map(|e| (e.name.clone(), e.summary.clone()))
        .collect();

    let total = entities.len();
    if let Some(ref tx) = progress_tx {
        let _ = tx.send(json!({
            "type": "progress",
            "phase": "classifying",
            "processed": 0,
            "total": total,
        }));
    }
    // One slot per entity. `None` marks an item whose batch failed (#936): it is left exactly as it
    // was and counted in `failed_count`, never in `unchanged_count`. `Some("")` is the classifier's
    // own "no assignment" (#177 FR-010).
    let mut types: Vec<Option<String>> = Vec::with_capacity(total);
    let mut failed_batches: usize = 0;
    let mut failed_count: usize = 0;
    let mut total_batches: usize = 0;
    let mut last_batch_error: Option<String> = None;
    for (i, chunk) in pairs.chunks(corrections::REPROCESS_BATCH_SIZE).enumerate() {
        total_batches += 1;
        let processed = i * corrections::REPROCESS_BATCH_SIZE;
        if processed > 0 && processed.is_multiple_of(REPROCESS_PROGRESS_EVERY) {
            if let Some(ref tx) = progress_tx {
                let _ = tx.send(json!({
                    "type": "progress",
                    "processed": processed,
                    "total": total,
                    "phase": "classifying",
                }));
            }
        }
        let refs: Vec<(&str, &str)> = chunk
            .iter()
            .map(|(n, s)| (n.as_str(), s.as_str()))
            .collect();
        match state
            .extractor
            .classify_entities(&refs, allowed_types.as_deref())
            .await
        {
            Ok(mut batch) => {
                batch.resize(chunk.len(), String::new());
                types.extend(batch.into_iter().map(Some));
            }
            Err(e) => {
                // Fail this batch only (#936): earlier batches' assignments are kept, later
                // batches still run, and this batch's entities are left unchanged.
                eprintln!(
                    "liminis-context-graph: reprocess_entity_types: classification batch {i} \
                     ({} entities) failed: {e}; leaving them unchanged",
                    chunk.len()
                );
                failed_batches += 1;
                failed_count += chunk.len();
                last_batch_error = Some(e.to_string());
                types.extend(std::iter::repeat_n(None, chunk.len()));
            }
        }
    }

    if failed_batches == total_batches {
        return Ok(json!({
            "success": false,
            "group_id": group_id,
            "error": format!(
                "Failed to reprocess entity types: all {total_batches} classification batches \
                 failed (last error: {})",
                last_batch_error.unwrap_or_default()
            ),
            "failed_count": failed_count,
            "failed_batches": failed_batches,
        }));
    }

    // Build plan + updates, applying idempotency and low-confidence skips.
    let mut plan: Vec<serde_json::Value> = Vec::new();
    let mut updates: Vec<(String, String)> = Vec::new();
    let mut unchanged_count: usize = 0;
    // Entities whose fresh classification disagrees with their identity-bearing kind (issue #616,
    // D3). Report-only: kind is immutable, so a merge-or-split decision is left to a person.
    let mut kind_disagreements: Vec<serde_json::Value> = Vec::new();
    for (entity, assigned) in entities.iter().zip(types.iter()) {
        // Failed batch (#936): leave unchanged; counted in `failed_count`, not `unchanged_count`.
        let Some(assigned_type) = assigned else {
            continue;
        };
        if assigned_type.is_empty() {
            // LLM returned no assignment (FR-010): leave unchanged.
            unchanged_count += 1;
            continue;
        }
        // Defensive (#637): the menu excludes `extract: false` types, but never trust the
        // classifier's output to honour it.
        if resolved_ontology
            .as_deref()
            .is_some_and(|o| o.is_extract_false_entity(assigned_type))
        {
            unchanged_count += 1;
            continue;
        }
        if entity.kind != crate::types::DEFAULT_KIND && assigned_type.as_str() != entity.kind {
            kind_disagreements.push(json!({
                "entity_id": entity.uuid,
                "entity_name": entity.name,
                "kind": entity.kind,
                "classified_type": assigned_type,
            }));
        }
        let current_leaf =
            corrections::find_leaf_type_with_kind(&entity.labels, &ancestor_map, &entity.kind);
        if current_leaf.as_deref() == Some(assigned_type.as_str()) {
            // Already has the correct type (FR-009): no write needed.
            unchanged_count += 1;
            continue;
        }
        plan.push(json!({
            "entity_id": entity.uuid,
            "entity_name": entity.name,
            "old_type": current_leaf,
            "new_type": assigned_type,
        }));
        updates.push((entity.uuid.clone(), assigned_type.clone()));
    }

    if dry_run {
        return Ok(json!({
            "would_reclassify_count": plan.len(),
            "plan": plan,
            "kind_disagreements": kind_disagreements,
            "failed_count": failed_count,
            "failed_batches": failed_batches,
        }));
    }

    // Phase C (batched write lock per ADR-0030): apply label mutations in batches.
    if let Some(ref tx) = progress_tx {
        let _ = tx.send(json!({
            "type": "progress",
            "phase": "writing",
            "total_mutations": updates.len(),
        }));
    }

    let mut reclassified = 0usize;
    for (batch_idx, batch) in updates
        .chunks(corrections::REPROCESS_BATCH_SIZE)
        .enumerate()
    {
        let batch = batch.to_vec();
        let db = load_db(&state)?;
        let state_c = Arc::clone(&state);
        let gid_c = group_id.clone();
        let ancestor_map_c = ancestor_map.clone();
        let _write_guard = state.write_lock.write().await;

        let processed = batch_idx * corrections::REPROCESS_BATCH_SIZE;
        if processed > 0 && processed.is_multiple_of(REPROCESS_PROGRESS_EVERY) {
            if let Some(ref tx) = progress_tx {
                let _ = tx.send(json!({
                    "type": "progress",
                    "processed": processed,
                    "total": updates.len(),
                    "phase": "writing",
                }));
            }
        }

        let count = tokio::task::spawn_blocking(move || -> Result<usize, Error> {
            let conn = db.connect().map_err(|e| Error::Ipc(format!("db: {e}")))?;
            let count = corrections::apply_entity_type_labels(&conn, &batch, &ancestor_map_c)?;
            let seq = wal_exec::wal_flush_ungrouped(&state_c, &gid_c, conn.drain_mutations());
            wal_exec::advance_wal_position(&conn, &gid_c, seq, &state_c);
            Ok(count)
        })
        .await??;
        reclassified += count;
        drop(_write_guard);
    }

    // Phase D (write lock): re-stamp typed entities that are missing ancestor labels.
    // Skip if no ontology is loaded or no hierarchy is declared.
    // `ancestor_map` has an entry per type (even with empty ancestor lists for flat types),
    // so we check whether any type actually has declared ancestors rather than map emptiness.
    let restamped = if ancestor_map.values().any(|v| !v.is_empty()) {
        if let Some(ref tx) = progress_tx {
            let _ = tx.send(json!({
                "type": "progress",
                "phase": "restamping",
            }));
        }

        let db = load_db(&state)?;
        let state_d = Arc::clone(&state);
        let group_id_d = group_id.clone();
        let ancestor_map_d = ancestor_map.clone();
        let progress_tx_d = progress_tx.clone();
        let _write_guard_d = state.write_lock.write().await;
        tokio::task::spawn_blocking(move || -> Result<usize, Error> {
            let conn = db.connect().map_err(|e| Error::Ipc(format!("db: {e}")))?;
            let typed = corrections::list_all_typed_entities(&conn, &group_id_d)?;
            let total_typed = typed.len();
            let mut restamped_count = 0usize;
            for (idx, entity) in typed.iter().enumerate() {
                if idx > 0 && idx.is_multiple_of(REPROCESS_PROGRESS_EVERY) {
                    if let Some(ref tx) = progress_tx_d {
                        let _ = tx.send(json!({
                            "type": "progress",
                            "processed": idx,
                            "total": total_typed,
                            "phase": "restamping",
                        }));
                    }
                }
                // Collect non-Entity labels ("specific" labels).
                let specific: Vec<&str> = entity
                    .labels
                    .iter()
                    .filter(|l| l.as_str() != "Entity")
                    .map(|l| l.as_str())
                    .collect();
                // Find the leaf type: a declared type that is not an ancestor of any other
                // specific label on this entity. Minted types (not in ancestor_map_d) are skipped.
                let leaf_types: Vec<&str> = specific
                    .iter()
                    .copied()
                    .filter(|&t| {
                        ancestor_map_d.contains_key(t)
                            && !specific.iter().any(|&other| {
                                t != other
                                    && ancestor_map_d
                                        .get(other)
                                        .is_some_and(|anc| anc.iter().any(|a| a.as_str() == t))
                            })
                    })
                    .collect();
                // The kind label is immutable (issue #616): beside a reclassification it makes
                // two independent leaves. Set it (and its ancestors) aside and judge the rest.
                let without_kind: Vec<String>;
                let leaf_types: Vec<&str> =
                    if leaf_types.len() != 1 && entity.kind != crate::types::DEFAULT_KIND {
                        without_kind = corrections::labels_without_kind(
                            &entity.labels,
                            &ancestor_map_d,
                            &entity.kind,
                        );
                        let specific: Vec<&str> = without_kind
                            .iter()
                            .map(String::as_str)
                            .filter(|l| *l != "Entity")
                            .collect();
                        specific
                            .iter()
                            .copied()
                            .filter(|&t| {
                                ancestor_map_d.contains_key(t)
                                    && !specific.iter().any(|&other| {
                                        t != other
                                            && ancestor_map_d.get(other).is_some_and(|anc| {
                                                anc.iter().any(|a| a.as_str() == t)
                                            })
                                    })
                            })
                            .collect()
                    } else {
                        leaf_types
                    };
                if leaf_types.len() != 1 {
                    continue;
                }
                let entity_type = leaf_types[0];
                let mut expected = vec!["Entity".to_string()];
                if let Some(ancestors) = ancestor_map_d.get(entity_type) {
                    expected.extend(ancestors.iter().cloned());
                }
                expected.push(entity_type.to_string());
                // Preserve the entity's kind (issue #615, FR-001) — it may not be an ontology type.
                let expected = db::labels_with_kind(&expected, &entity.kind);
                let mut current = entity.labels.clone();
                current.sort_unstable();
                let mut exp_sorted = expected.clone();
                exp_sorted.sort_unstable();
                if current != exp_sorted {
                    conn.update_entity_labels(&entity.uuid, &expected)?;
                    restamped_count += 1;
                }
            }
            let seq = wal_exec::wal_flush_ungrouped(&state_d, &group_id_d, conn.drain_mutations());
            wal_exec::advance_wal_position(&conn, &group_id_d, seq, &state_d);
            Ok(restamped_count)
        })
        .await??
    } else {
        0
    };

    Ok(json!({
        "success": true,
        "reclassified_count": reclassified,
        "unchanged_count": unchanged_count,
        "restamped_count": restamped,
        "kind_disagreements": kind_disagreements,
        "failed_count": failed_count,
        "failed_batches": failed_batches,
        "group_id": group_id,
    }))
}

// ── Relation canonicalization handler ────────────────────────────────────────

/// Runs the relation canonicalization pass over one group's edges in the workspace graph.
///
/// Parameters (from req.params):
/// - `group_id: String` (required) — restricts candidate selection and WAL attribution to this
///   group only (#447). Omitted, null, or empty is rejected rather than falling back to
///   database-wide or the default group.
/// - `dry_run: bool` (default false) — report coverage without mutating the graph or WAL.
/// - `embedding_threshold: f32` (default 0.7) — cosine similarity threshold for embedding fallback.
///
/// Callers must add `knowledge_canonicalize_relations` to `service_protocol.py` in the
/// liminis-app repo (spec #163).
async fn handle_canonicalize_relations(
    req: &IpcRequest,
    state: Arc<AppState>,
    progress_tx: Option<UnboundedSender<Value>>,
) -> Result<Value, Error> {
    // #447: validate group_id before any other work, including the ontology check below.
    let group_id = extract_required_group_id(&req.params["group_id"])?;

    // FR-013 / issue #446 FR-005: resolve this group's own ontology (falling back to the
    // workspace-wide one) rather than reading state.ontology directly, so canonicalization only
    // ever applies this group's vocabulary to this group's edges.
    let ontology = state.resolve_ontology(&group_id).ok_or_else(|| {
        Error::Ipc(
            "knowledge_canonicalize_relations requires a resolved ontology with relation_types \
             defined — either a per-group .lcg/ontology/<group_id>.yaml (percent-encoded if \
             group_id needs it — see docs/ontology.md) or a workspace-wide .lcg/ontology.yaml"
                .to_string(),
        )
    })?;
    if !ontology.has_relation_types() {
        return Err(Error::Ipc(
            "knowledge_canonicalize_relations requires at least one relation_type in the ontology"
                .to_string(),
        ));
    }

    let dry_run = req.params["dry_run"].as_bool().unwrap_or(false);
    let embedding_threshold = req.params["embedding_threshold"].as_f64().map(|v| v as f32);

    let params = canonicalize::CanonicalizeParams {
        group_id,
        dry_run,
        embedding_threshold,
    };

    canonicalize::canonicalize_relations(state, params, progress_tx, ontology).await
}

/// Parameters (from req.params):
/// - `group_id: String` (required) — restricts candidate selection and WAL attribution to this
///   group only (#447). Omitted, null, or empty is rejected rather than falling back to
///   database-wide or the default group.
/// - `dry_run: bool` (default false) — report coverage without mutating the graph or WAL.
async fn handle_backfill_relation_types(
    req: &IpcRequest,
    state: Arc<AppState>,
    progress_tx: Option<UnboundedSender<Value>>,
) -> Result<Value, Error> {
    let group_id = extract_required_group_id(&req.params["group_id"])?;
    let dry_run = req.params["dry_run"].as_bool().unwrap_or(false);
    let params = backfill::BackfillParams { group_id, dry_run };
    backfill::backfill_relation_types(state, params, progress_tx).await
}

/// `knowledge_backfill_summary_embeddings` (issue #470, FR-005): computes `summary_embedding`
/// for existing `Entity` rows in `group_id`, so entities created before this feature existed
/// become semantically retrievable by summary paraphrase. See
/// `backfill_summary_embeddings::backfill_summary_embeddings`'s module doc for why this exists
/// as its own operation (drop/rebuild of `entity_summary_embedding_idx` around a held write
/// lock) rather than a per-row `SET` on the live index.
///
/// Parameters (from req.params):
/// - `group_id: String` (required) — restricts candidate selection and WAL attribution to this
///   group only, matching `knowledge_backfill_relation_types`'s convention.
/// - `dry_run: bool` (default false) — report candidate count without embedding or mutating.
async fn handle_backfill_summary_embeddings(
    req: &IpcRequest,
    state: Arc<AppState>,
    progress_tx: Option<UnboundedSender<Value>>,
) -> Result<Value, Error> {
    let group_id = extract_required_group_id(&req.params["group_id"])?;
    let dry_run = req.params["dry_run"].as_bool().unwrap_or(false);
    let params = backfill_summary_embeddings::BackfillParams { group_id, dry_run };
    backfill_summary_embeddings::backfill_summary_embeddings(state, params, progress_tx).await
}

/// `knowledge_reembed_missing` (issue #809): re-embeds exactly the rows recorded as stored with a
/// zero-vector embedding for `group_id` (the #808 record), for any of the four embedding kinds. See
/// `reembed_missing`'s module doc for the phase order and why the index is down only for the writes.
///
/// Parameters (from req.params):
/// - `group_id: String` (required).
/// - `kinds: [String]` (optional, default all) — any non-empty subset of `name`, `fact`,
///   `summary`, `content`.
/// - `dry_run: bool` (default false) — report per-kind candidate counts without embedding,
///   writing, or touching an index.
async fn handle_reembed_missing(
    req: &IpcRequest,
    state: Arc<AppState>,
    progress_tx: Option<UnboundedSender<Value>>,
) -> Result<Value, Error> {
    let group_id = extract_required_group_id(&req.params["group_id"])?;
    let kinds = reembed_missing::parse_kinds(&req.params["kinds"])?;
    // Strict: a present-but-non-boolean `dry_run` (e.g. the string "true") must not silently
    // turn a requested preview into the real, index-dropping repair.
    let dry_run = match &req.params["dry_run"] {
        Value::Null => false,
        Value::Bool(b) => *b,
        other => {
            return Err(Error::Ipc(format!(
                "dry_run must be a boolean, got {other}"
            )))
        }
    };
    let params = reembed_missing::ReembedParams {
        group_id,
        kinds,
        dry_run,
        retry_policy: None,
    };
    reembed_missing::reembed_missing(state, params, progress_tx).await
}

// ── Relation reprocessing handler (issue #210) ───────────────────────────────

/// Fact-based LLM relation classification: the relation-side twin of
/// `handle_reprocess_entity_types`. Unlike that handler, every scope value requires a declared
/// ontology relation-type menu (FR-002/A1) — there is no open-ended fallback.
async fn handle_reprocess_relation_types(
    req: &IpcRequest,
    state: Arc<AppState>,
    progress_tx: Option<UnboundedSender<Value>>,
) -> Result<Value, Error> {
    let group_id = req.params["group_id"]
        .as_str()
        .unwrap_or(DEFAULT_GROUP_ID)
        .to_string();

    let scope = match req.params["scope"].as_str().unwrap_or("untyped") {
        "untyped" => reprocess_relations::RelationReprocessScope::Untyped,
        "off_ontology" => reprocess_relations::RelationReprocessScope::OffOntology,
        "all" => reprocess_relations::RelationReprocessScope::All,
        other => {
            return Ok(json!({
                "success": false,
                "error": format!(
                    "unknown scope '{other}'; valid values: untyped, off_ontology, all"
                ),
            }));
        }
    };
    let dry_run = req.params["dry_run"].as_bool().unwrap_or(false);

    // FR-002: every scope requires a declared ontology relation-type menu — relation
    // classification has no open-ended/unconstrained mode (A1).
    // issue #446 FR-005: resolve this group's own ontology (falling back to the workspace-wide
    // one) rather than reading state.ontology directly.
    let ontology = match state.resolve_ontology(&group_id) {
        Some(o) if o.has_relation_types() => o,
        Some(_) => {
            return Ok(json!({
                "success": false,
                "error": "the configured ontology declares no relation types; \
                          knowledge_reprocess_relation_types requires at least one",
            }));
        }
        None => {
            return Ok(json!({
                "success": false,
                "error": "knowledge_reprocess_relation_types requires a resolved ontology with \
                          relation_types defined — either a per-group \
                          .lcg/ontology/<group_id>.yaml (percent-encoded if group_id needs it \
                          — see docs/ontology.md) or a workspace-wide .lcg/ontology.yaml",
            }));
        }
    };

    let params = reprocess_relations::ReprocessRelationsParams {
        group_id,
        scope,
        dry_run,
    };

    reprocess_relations::reprocess_relation_types(state, params, progress_tx, ontology).await
}

// ── Recovery handler ─────────────────────────────────────────────────────────

struct RecoverOutcome {
    db: Option<Db>,
    restart_required: bool,
}

/// True when `state.degraded_reason` is specifically `EMBEDDER_UNREACHABLE_DEGRADED_REASON`
/// (issue #499) — the case where no `knowledge_recover` strategy can run because no embedding
/// dimension was ever established. Both recovery handlers guard on this before reading
/// `state.embedder.dim()`.
fn is_embedder_unreachable_degraded(state: &AppState) -> bool {
    state
        .degraded_reason
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .as_deref()
        == Some(EMBEDDER_UNREACHABLE_DEGRADED_REASON)
}

async fn handle_knowledge_recover(req: &IpcRequest, state: Arc<AppState>) -> Result<Value, Error> {
    let strategy = req.params["strategy"].as_str().unwrap_or("").to_string();
    if strategy.is_empty() {
        return Err(Error::Ipc("strategy is required".to_string()));
    }

    // Serialize recovery via write_lock (try_write for concurrent callers)
    let _write_guard = state
        .write_lock
        .try_write()
        .map_err(|_| Error::Ipc("Recovery already in progress".to_string()))?;

    // #499: no strategy can run while degraded because the embedder was unreachable at
    // startup — every strategy below reads state.embedder.dim() to (re)commit an embedding
    // dimension, and none was ever probed in this state. rebuild_from_workspace_wal in
    // particular has no "must already have valid data" precondition, so letting it run here
    // would silently commit a fabricated placeholder dimension over a possibly-good workspace.
    // The only way out is restarting the process once the embedder is reachable.
    if is_embedder_unreachable_degraded(&state) {
        return Err(Error::Ipc(
            "recovery is unavailable: the embedder was unreachable at startup, so no embedding \
             dimension was ever established. Start the embedder and restart the process."
                .to_string(),
        ));
    }

    let db_path = state.db_path.clone();
    // "rebuild_from_workspace_wal" wipes and replays the *entire* embedded DB (every group's
    // data), so it needs the WAL root, not one group's own subdirectory — every group found
    // under it is replayed back in (issue #378: FR-009's single-group-parity guarantee must not
    // become "every non-default group's data silently vanishes" the moment a second group
    // exists).
    let wal_root = state.wal_root.clone();
    let embedding_dim = state.embedder.dim();

    let result = match strategy.as_str() {
        "drop_lbug_wal" => recover_drop_lbug_wal(&db_path, embedding_dim, wal_root.clone()).await,
        "rebuild_from_workspace_wal" => {
            let wal_root =
                wal_root.ok_or_else(|| Error::Ipc("No WAL dir configured".to_string()))?;
            // Preset to false before attempting the rebuild: this strategy actively drops and
            // rebuilds the indices, and build_indices_and_constraints() below is fatal via `?`,
            // so there is no later success-path hook to store `false` from on failure. Scoped to
            // this arm only — drop_lbug_wal/restore_from_backup never touch indices, so a failed
            // call there must leave indices_built at its prior value, not force it to false.
            state.indices_built.store(false, Ordering::Release);
            let embedder_ctx = crate::embedding_cache::EmbedderContext {
                embedder: Arc::clone(&state.embedder),
                model: state.embedding_model.clone(),
                cache: Arc::clone(&state.embedding_cache),
            };
            recover_rebuild_from_workspace_wal(
                &db_path,
                &wal_root,
                embedding_dim,
                Arc::clone(&state.sink),
                embedder_ctx,
            )
            .await
        }
        "restore_from_backup" => {
            recover_restore_from_backup(&db_path, embedding_dim, wal_root.clone()).await
        }
        other => return Err(Error::Ipc(format!("Unknown strategy: {other}"))),
    };

    // Hold write guard through the db.store() call — see ADR-0002.
    // _write_guard drops at end of match arm (end of function scope).
    match result {
        Ok(RecoverOutcome {
            db: Some(new_db),
            restart_required: false,
        }) => {
            state.db.store(Some(Arc::new(new_db)));
            // Indices are known-good here for all three strategies: drop_lbug_wal/
            // restore_from_backup reopen an existing, already-indexed checkpoint or backup
            // (trust assumption, issue #297); rebuild_from_workspace_wal only reaches this arm
            // because its internal build_indices_and_constraints()? already succeeded.
            state.indices_built.store(true, Ordering::Release);
            // Clear degraded reason
            if let Ok(mut g) = state.degraded_reason.lock() {
                *g = None;
            }
            // Emit healthy telemetry
            state.sink.emit(TelemetryEvent::ServiceState {
                ts_ms: now_ms(),
                state: "healthy".to_string(),
                reason: None,
                detail: None,
            });
            Ok(json!({"strategy": strategy, "success": true, "restart_required": false}))
        }
        Ok(RecoverOutcome {
            restart_required: true,
            ..
        }) => {
            let resp = json!({"strategy": strategy, "success": true, "restart_required": true});
            // Exit after brief delay so the response can be sent first
            tokio::spawn(async {
                tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
                std::process::exit(0);
            });
            Ok(resp)
        }
        Ok(RecoverOutcome {
            db: None,
            restart_required: false,
        }) => Ok(json!({
            "strategy": strategy,
            "success": false,
            "error": "Recovery operation succeeded but DB did not reopen",
            "restart_required": false,
        })),
        Err(e) => Ok(json!({
            "strategy": strategy,
            "success": false,
            "error": e.to_string(),
            "restart_required": false,
        })),
    }
}

/// Single-call full recovery: checkpoint-drop → episode-cursor → resume-replay → reindex.
/// Idempotent: if the engine is already healthy, returns a no-op response (FR-007).
/// Exempt from the degraded-mode guard so it can be called when DB is None.
async fn handle_knowledge_recover_full(
    _req: &IpcRequest,
    state: Arc<AppState>,
) -> Result<Value, Error> {
    // Idempotency gate: if DB is healthy, return no-op.
    if let Some(arc_db) = state.db.load_full() {
        let conn = arc_db.connect()?;
        let episodes = conn.count_nodes("Episodic").unwrap_or(0);
        return Ok(json!({
            "success": true,
            "recovery_needed": false,
            "episodes_before": episodes,
            "mutations_replayed": 0,
            "episodes_after": episodes,
            "indexes_rebuilt": false,
        }));
    }

    // Serialize recovery via write_lock (try_write for concurrent callers).
    let _write_guard = state
        .write_lock
        .try_write()
        .map_err(|_| Error::Ipc("Recovery already in progress".to_string()))?;

    // #499: see the identical guard in handle_knowledge_recover — no embedding dimension was
    // ever established while the embedder was unreachable at startup, so this sequence (which
    // also reads state.embedder.dim() to rebuild schema) cannot safely run either.
    if is_embedder_unreachable_degraded(&state) {
        return Err(Error::Ipc(
            "recovery is unavailable: the embedder was unreachable at startup, so no embedding \
             dimension was ever established. Start the embedder and restart the process."
                .to_string(),
        ));
    }

    let db_path = state.db_path.clone();
    // The default group's own WAL directory is run_full_recovery_sequence's target for its
    // non-destructive checkpoint-drop path (issue #378, matching the startup backfill's scope,
    // FR-009 single-group parity) — but its fallback (used when checkpoint-drop itself fails)
    // wipes the *entire* embedded DB, every group's data, not just the default group's. Pass the
    // WAL root, not just the default group's subdirectory, so that fallback can replay every
    // group back in rather than silently losing every non-default group's data.
    let wal_root = state
        .wal_root
        .clone()
        .ok_or_else(|| Error::Ipc("No WAL dir configured".to_string()))?;
    let embedding_dim = state.embedder.dim();
    let sink = Arc::clone(&state.sink);
    let embedder_ctx = crate::embedding_cache::EmbedderContext {
        embedder: Arc::clone(&state.embedder),
        model: state.embedding_model.clone(),
        cache: Arc::clone(&state.embedding_cache),
    };

    // Preset to false before attempting the sequence: run_full_recovery_sequence rebuilds
    // indices via a fatal `build_indices_and_constraints()?`, so there is no later success-path
    // hook to store `false` from if it fails partway through.
    state.indices_built.store(false, Ordering::Release);

    let result = tokio::task::spawn_blocking(move || {
        crate::recovery::run_full_recovery_sequence(
            &db_path,
            DEFAULT_GROUP_ID,
            &wal_root,
            embedding_dim,
            sink,
            embedder_ctx,
        )
    })
    .await?;

    // Hold write guard through db.store() — see ADR-0002.
    match result {
        Ok((new_db, report)) => {
            state.db.store(Some(Arc::new(new_db)));
            // report.indexes_rebuilt is always true when Ok is reached (the function only
            // constructs RecoveryReport post-success), but storing the field rather than a bare
            // `true` keeps this coupled to that invariant if the build ever becomes non-fatal.
            state
                .indices_built
                .store(report.indexes_rebuilt, Ordering::Release);
            if let Ok(mut g) = state.degraded_reason.lock() {
                *g = None;
            }
            state.sink.emit(TelemetryEvent::ServiceState {
                ts_ms: now_ms(),
                state: "healthy".to_string(),
                reason: None,
                detail: None,
            });
            Ok(json!({
                "success": true,
                "recovery_needed": true,
                "episodes_before": report.episodes_before,
                "mutations_replayed": report.mutations_replayed,
                "episodes_after": report.episodes_after,
                "indexes_rebuilt": report.indexes_rebuilt,
            }))
        }
        Err(e) => Ok(json!({
            "success": false,
            "error": e.to_string(),
        })),
    }
}

async fn recover_drop_lbug_wal(
    db_path: &str,
    embedding_dim: usize,
    wal_root: Option<std::path::PathBuf>,
) -> Result<RecoverOutcome, Error> {
    let db_path = db_path.to_string();
    tokio::task::spawn_blocking(move || -> Result<RecoverOutcome, Error> {
        let wal_path = format!("{}.wal", db_path);
        let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
        let corrupt_path = format!("{}.wal.corrupt-{}", db_path, ts);

        if std::path::Path::new(&wal_path).exists() {
            match std::fs::rename(&wal_path, &corrupt_path) {
                Ok(_) => {}
                Err(_) => {
                    // Can't rename (file locked?); must restart
                    return Ok(RecoverOutcome {
                        db: None,
                        restart_required: true,
                    });
                }
            }
        }

        // drop_lbug_wal's entire premise is reopening an existing, already-indexed checkpoint
        // (issue #297's trust assumption) — but Db::open has open-or-create semantics (see
        // Db::open_or_rebuild's doc comment), so if the checkpoint file itself is missing, it
        // would silently create a fresh, unindexed DB rather than fail, and init_schema() below
        // never calls build_indices_and_constraints(). handle_knowledge_recover's shared success
        // arm would then report indices_built: true for a DB with no indices at all. Fail fast
        // instead: no checkpoint to reopen means this strategy doesn't apply.
        if !std::path::Path::new(&db_path).is_file() {
            return Err(Error::Ipc(format!(
                "drop_lbug_wal requires an existing checkpoint file; none found at {db_path}"
            )));
        }

        let db = Db::open(&db_path)?;
        {
            let conn = db.connect()?;
            conn.init_schema(embedding_dim)?;
            // The reopened DB (checkpoint-only, WAL dropped) may already contain entities —
            // init_schema's migrate() already backfilled lookup_key for any pre-existing row
            // missing it, but a row written since then via raw Cypher could still be NULL, so
            // backfill again as a safety net (issue #221; cheap no-op when nothing is NULL).
            // Non-fatal, matching every other backfill call site added by this issue: the
            // checkpoint/backup DB file itself is perfectly valid, so a transient backfill
            // query error here shouldn't fail an otherwise-successful recovery. Persists the
            // outcome to SchemaState too, not just the in-process flag.
            crate::schema::backfill_entity_lookup_keys_and_record_status(&conn);
            // `ingested_at` (issue #673): a checkpoint that predates the column is backfilled
            // from the WAL tree's creating-line timestamps; a no-op once marked complete.
            if let Some(root) = wal_root.as_deref() {
                crate::schema::ensure_ingested_at_backfill(&conn, &crate::schema::group_wal_dirs(root));
            }
            // This strategy's whole premise is reopening an already-indexed checkpoint (see
            // the file-existence guard above), which holds for HNSW/FTS on any checkpoint that
            // has ever completed a normal startup — but a checkpoint predating issue #221 has
            // never had entity_lookup_key_idx built at all. Idempotent, so safe to call
            // unconditionally rather than trying to detect "is this a pre-#221 checkpoint".
            if let Err(e) = conn.create_entity_lookup_key_index() {
                eprintln!(
                    "liminis-context-graph: recover_drop_lbug_wal: entity_lookup_key_idx build failed (non-fatal): {e}"
                );
            }
            // Same for the Episodic.name / Episodic.doc_id ART indexes (issue #291): a checkpoint
            // predating them has none. Idempotent and non-fatal.
            if let Err(e) = conn.create_episodic_lookup_indexes() {
                eprintln!(
                    "liminis-context-graph: recover_drop_lbug_wal: episodic lookup index build failed (non-fatal): {e}"
                );
            }
        }
        Ok(RecoverOutcome {
            db: Some(db),
            restart_required: false,
        })
    })
    .await?
}

/// Wipes and rebuilds the entire embedded DB from `wal_root`'s WAL content. `wal_root` is the
/// WAL **root**, not one group's own subdirectory (issue #378): the DB this function deletes and
/// reopens holds every group's data, so it must replay **every** group directory found under
/// `wal_root`, not only the default group's — otherwise every non-default group's data would
/// vanish from the live graph the moment this strategy runs on a multi-group instance, even
/// though its own WAL files were never touched (silently unavailable, not deleted, but a
/// correctness bug either way; FR-009's "additive, not a replacement" guarantee extends here).
async fn recover_rebuild_from_workspace_wal(
    db_path: &str,
    wal_root: &std::path::Path,
    embedding_dim: usize,
    sink: std::sync::Arc<dyn crate::telemetry::TelemetrySink>,
    embedder_ctx: crate::embedding_cache::EmbedderContext,
) -> Result<RecoverOutcome, Error> {
    let db_path = db_path.to_string();
    let wal_root = wal_root.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<RecoverOutcome, Error> {
        // Remove existing DB and siblings
        let path = std::path::Path::new(&db_path);
        if path.is_dir() {
            std::fs::remove_dir_all(path)?;
        } else if path.exists() {
            std::fs::remove_file(path)?;
        }
        for ext in &[".wal", ".lock"] {
            let _ = std::fs::remove_file(format!("{}{}", db_path, ext));
        }
        // Ensure parent dir exists
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let db = Db::open(&db_path)?;
        {
            let conn = db.connect()?;
            conn.init_schema(embedding_dim)?;
            let replay_started_at = std::time::Instant::now();
            // TODO(follow-up): recover_rebuild_from_workspace_wal does not yet surface
            // fidelity_warning in RecoverOutcome — a high failure rate here is still silent.
            // See #128 for context; address in a follow-up issue.
            let (mut lines_replayed, mut unrecognised_lines) = (0u64, 0u64);
            let (mut failed_lines, mut unparseable_lines, mut legacy_skipped_lines) =
                (0u64, 0u64, 0u64);
            let embedding_identity = embedder_ctx.identity();
            for (gid, dir) in wal_group::list_group_wal_dirs(&wal_root)? {
                // issue #526 FR-001/FR-002: this strategy wipes and replays the *entire* embedded
                // DB from WAL — exactly the "graph rebuilt from WAL" scenario the issue exists to
                // fix — so it must recompute embeddings from source text, never bind a vector
                // value stored in the WAL, the same way every other replay call site does.
                let stats = crate::replay::WalReplayer::new(&dir).replay_opts(
                    &conn,
                    crate::replay::ReplayOptions {
                        // #808: the DB was just recreated, so the record starts empty and holds
                        // only this recovery's own failures.
                        group_id: Some(gid.clone()),
                        ..crate::replay::ReplayOptions::new(
                            embedder_ctx.recompute_fn_via_handle(),
                            embedding_dim,
                        )
                    },
                )?;
                if let Some(seq) = stats.last_committed_seq {
                    let generation = crate::wal_generation::read_generation(&dir);
                    // issue #440 FR-006/FR-008: only claim the running embedder's identity for
                    // this group if no recompute attempt actually failed — see
                    // `ReplayStats::embeddings_recompute_had_no_failures`'s doc comment.
                    let group_embedding_identity = stats
                        .embeddings_recompute_had_no_failures()
                        .then_some(&embedding_identity);
                    if let Err(e) = conn.set_wal_position(
                        &gid,
                        seq,
                        generation.as_deref(),
                        group_embedding_identity,
                    ) {
                        eprintln!(
                            "liminis-context-graph: rebuild_from_workspace_wal: failed to persist applied_seq={seq} for group {gid:?} (non-fatal): {e}"
                        );
                    }
                }
                lines_replayed += stats.lines_replayed;
                unrecognised_lines += stats.unrecognised_lines;
                failed_lines += stats.failed_lines;
                unparseable_lines += stats.unparseable_lines;
                legacy_skipped_lines += stats.legacy_skipped_lines;
            }
            sink.emit(TelemetryEvent::WalReplayComplete {
                ts_ms: now_ms(),
                mutations_replayed: lines_replayed,
                unrecognised_lines,
                failed_lines,
                unparseable_lines,
                legacy_skipped_lines,
                duration_ms: replay_started_at.elapsed().as_millis() as u64,
            });
            // A pre-#470 WAL recording's Entity CREATE never mentions summary_embedding, so
            // replay leaves it NULL — must zero-fill before build_indices_and_constraints below
            // ever builds entity_summary_embedding_idx over the column (issue #470).
            if let Err(e) =
                crate::schema::zero_fill_null_entity_summary_embeddings(&conn, embedding_dim)
            {
                eprintln!("liminis-context-graph: rebuild_from_workspace_wal: zero-fill Entity.summary_embedding failed (non-fatal): {e}");
            }
            // Same rationale as above, for Episodic.attributes (issue #528).
            if let Err(e) = crate::schema::zero_fill_null_episodic_attributes(&conn) {
                eprintln!("liminis-context-graph: rebuild_from_workspace_wal: zero-fill Episodic.attributes failed (non-fatal): {e}");
            }
            // WAL replay above bypassed insert_entity/update_entity_created_at — every
            // replayed row's lookup_key is NULL — so backfill it before
            // build_indices_and_constraints below ever builds entity_lookup_key_idx over the
            // column (issue #221 FR-006). Persists the outcome to SchemaState too, not just the
            // in-process flag.
            crate::schema::backfill_entity_lookup_keys_and_record_status(&conn);
            // `ingested_at` (issue #673): every replayed legacy row has it NULL.
            crate::schema::backfill_ingested_at_and_record_status(
                &conn,
                &crate::schema::group_wal_dirs(&wal_root),
            );
            conn.build_indices_and_constraints()?;
        }
        Ok(RecoverOutcome {
            db: Some(db),
            restart_required: false,
        })
    })
    .await?
}

async fn recover_restore_from_backup(
    db_path: &str,
    embedding_dim: usize,
    wal_root: Option<std::path::PathBuf>,
) -> Result<RecoverOutcome, Error> {
    let db_path = db_path.to_string();
    tokio::task::spawn_blocking(move || -> Result<RecoverOutcome, Error> {
        // Scan for backup files
        let db_dir = std::path::Path::new(&db_path)
            .parent()
            .ok_or_else(|| Error::Ipc("Cannot determine DB directory".to_string()))?;

        let mut best: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
        if let Ok(rd) = std::fs::read_dir(db_dir) {
            for entry in rd.flatten() {
                let fname = entry.file_name();
                let fname_str = fname.to_string_lossy();
                if fname_str.contains(".pre-") && fname_str.ends_with("-backup") {
                    if let Ok(meta) = entry.metadata() {
                        if let Ok(mtime) = meta.modified() {
                            let is_better = best.as_ref().map(|(t, _)| mtime > *t).unwrap_or(true);
                            if is_better {
                                best = Some((mtime, entry.path()));
                            }
                        }
                    }
                }
            }
        }

        let backup_path = best
            .ok_or_else(|| Error::Ipc("No backup file found".to_string()))?
            .1;
        // Remove stale WAL/lock files before overwriting the DB file.
        // If a corrupt WAL is left in place lbug will attempt to replay it against
        // the restored checkpoint, causing immediate re-corruption on open.
        for ext in &[".wal", ".lock"] {
            let _ = std::fs::remove_file(format!("{}{}", db_path, ext));
        }
        std::fs::copy(&backup_path, &db_path)
            .map_err(|e| Error::Ipc(format!("Failed to restore backup: {e}")))?;

        let db = Db::open(&db_path)?;
        {
            let conn = db.connect()?;
            conn.init_schema(embedding_dim)?;
            // The restored backup file may already contain entities — init_schema's migrate()
            // already backfilled lookup_key for any pre-existing row missing it, but back
            // fill again as a safety net for any row written since (issue #221; cheap no-op
            // when nothing is NULL). Non-fatal, matching every other backfill call site added
            // by this issue: the restored backup file itself is perfectly valid, so a
            // transient backfill query error here shouldn't fail an otherwise-successful
            // recovery. Persists the outcome to SchemaState too, not just the in-process flag.
            crate::schema::backfill_entity_lookup_keys_and_record_status(&conn);
            // `ingested_at` (issue #673): a backup that predates the column is backfilled from
            // the WAL tree's creating-line timestamps; a no-op once marked complete.
            if let Some(root) = wal_root.as_deref() {
                crate::schema::ensure_ingested_at_backfill(&conn, &crate::schema::group_wal_dirs(root));
            }
            // See recover_drop_lbug_wal's identical comment: a backup predating issue #221
            // never had entity_lookup_key_idx built, and this call is idempotent.
            if let Err(e) = conn.create_entity_lookup_key_index() {
                eprintln!(
                    "liminis-context-graph: recover_restore_from_backup: entity_lookup_key_idx build failed (non-fatal): {e}"
                );
            }
            // Same for the Episodic.name / Episodic.doc_id ART indexes (issue #291): a checkpoint
            // predating them has none. Idempotent and non-fatal.
            if let Err(e) = conn.create_episodic_lookup_indexes() {
                eprintln!(
                    "liminis-context-graph: recover_restore_from_backup: episodic lookup index build failed (non-fatal): {e}"
                );
            }
        }
        Ok(RecoverOutcome {
            db: Some(db),
            restart_required: false,
        })
    })
    .await?
}

// ── helpers ───────────────────────────────────────────────────────────────────

fn validate_from_seq(v: &Value) -> Result<u64, Error> {
    match v {
        Value::Null => Ok(0),
        Value::Bool(_) => Err(Error::Ipc(
            "from_seq must be a non-negative integer, not a boolean".to_string(),
        )),
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                Ok(u)
            } else if let Some(i) = n.as_i64() {
                Err(Error::Ipc(format!(
                    "from_seq must be non-negative, got {i}"
                )))
            } else {
                Err(Error::Ipc(
                    "from_seq must be a non-negative integer".to_string(),
                ))
            }
        }
        _ => Err(Error::Ipc(
            "from_seq must be a non-negative integer".to_string(),
        )),
    }
}

/// Unlike `validate_from_seq`, absence (`Value::Null`) maps to `None` (unbounded), not `Some(0)`
/// — `to_seq`'s absence is semantically distinct from a bound of `0` (FR-001).
fn validate_to_seq(v: &Value) -> Result<Option<u64>, Error> {
    match v {
        Value::Null => Ok(None),
        Value::Bool(_) => Err(Error::Ipc(
            "to_seq must be a non-negative integer, not a boolean".to_string(),
        )),
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                Ok(Some(u))
            } else if let Some(i) = n.as_i64() {
                Err(Error::Ipc(format!("to_seq must be non-negative, got {i}")))
            } else {
                Err(Error::Ipc(
                    "to_seq must be a non-negative integer".to_string(),
                ))
            }
        }
        _ => Err(Error::Ipc(
            "to_seq must be a non-negative integer".to_string(),
        )),
    }
}

fn has_jsonl_files(dir: &std::path::Path) -> bool {
    std::fs::read_dir(dir)
        .ok()
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .any(|e| e.path().extension().and_then(|x| x.to_str()) == Some("jsonl"))
        })
        .unwrap_or(false)
}

fn is_nonempty_dir(dir: &std::path::Path) -> bool {
    std::fs::read_dir(dir)
        .ok()
        .map(|mut rd| rd.next().is_some())
        .unwrap_or(false)
}

fn build_progress_fn(tx: Option<UnboundedSender<Value>>) -> Option<ProgressFn> {
    tx.map(|tx| {
        let f: ProgressFn = Box::new(move |p| {
            let val = json!({
                "type": "progress",
                "message": p.message,
                "mutations_replayed_so_far": p.mutations_replayed,
                "files_processed_so_far": p.files_processed,
                "files_total": p.files_total,
                "failed_lines_so_far": p.failed_lines_so_far,
                "legacy_skipped_lines_so_far": p.legacy_skipped_lines_so_far,
            });
            tx.send(val).is_ok()
        });
        f
    })
}

/// Returns None when group_ids is absent, null, or false — meaning "all groups".
/// Returns Some(vec) for an array or single string — meaning "these groups only". An explicit
/// empty array collapses to None (all groups) here, which is the pre-existing, out-of-scope-for-
/// #413 behavior of this helper's own call sites (`handle_search_passages`, `handle_list_entities`,
/// etc.) — see `extract_optional_group_ids_preserve_empty` for the four handlers that must NOT
/// collapse an explicit empty array this way.
/// Used by read/search handlers, where absent = all groups, not the default "liminis" group.
fn extract_optional_group_ids(v: &Value) -> Option<Vec<String>> {
    match v {
        Value::Array(arr) => {
            let gids: Vec<String> = arr
                .iter()
                .filter_map(|e| e.as_str().map(str::to_string))
                .collect();
            if gids.is_empty() {
                None
            } else {
                Some(gids)
            }
        }
        Value::String(s) => Some(vec![s.clone()]),
        _ => None,
    }
}

/// Returns None when group_ids is absent, null, or false — meaning "all groups". Returns
/// Some(vec) for an array (including an explicit empty array) or single string — meaning "exactly
/// these groups", so `group_ids: []` resolves to zero rows, not all groups.
///
/// Used by `handle_find_entities`/`handle_find_relationships`/`handle_get_nodes_by_group`/
/// `handle_get_edges_by_group` (issue #413, FR-009): before #413 these four handlers used
/// `extract_group_ids`, which turned an explicit empty array into an empty (non-None) filter that
/// matched nothing. `extract_optional_group_ids` cannot be reused here because it collapses an
/// explicit empty array into `None` ("all groups"), which would silently change these four
/// handlers' explicit-empty-array behavior as a side effect of fixing their omitted-value default
/// — a regression FR-009 explicitly forbids.
fn extract_optional_group_ids_preserve_empty(v: &Value) -> Option<Vec<String>> {
    match v {
        Value::Array(arr) => Some(
            arr.iter()
                .filter_map(|e| e.as_str().map(str::to_string))
                .collect(),
        ),
        Value::String(s) => Some(vec![s.clone()]),
        _ => None,
    }
}

/// Returns a non-empty `group_id` string, or an actionable error naming `group_id` when the
/// value is absent, null, or an empty string.
///
/// Singular sibling of [`extract_required_group_ids`] (plural, array-based) — used by operations
/// scoped to exactly one group (`knowledge_canonicalize_relations`,
/// `knowledge_backfill_relation_types`) rather than a set. Per #447, an omitted `group_id` must
/// never be interpreted as "every group in the workspace."
pub(crate) fn extract_required_group_id(v: &Value) -> Result<String, Error> {
    v.as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            Error::Ipc("group_id is required and must be a non-empty string".to_string())
        })
}

/// Returns a deduplicated (first-seen order preserved), non-empty list of group_ids, or an
/// actionable error naming `group_ids` when the value is absent, null, an empty array, or
/// contains any non-string / empty-string element.
///
/// Used by destructive, explicitly group-scoped operations (`knowledge_delete_by_group`,
/// `knowledge_delete_chunk_episode`, `knowledge_delete_by_source`) where a missing scope must
/// never be interpreted as "all groups" (issue #406) — unlike `extract_optional_group_ids`,
/// there is no "absent" case that resolves to anything but an error.
pub(crate) fn extract_required_group_ids(v: &Value) -> Result<Vec<String>, Error> {
    v.as_array()
        .filter(|arr| {
            !arr.is_empty()
                && arr
                    .iter()
                    .all(|v| v.as_str().is_some_and(|s| !s.is_empty()))
        })
        .map(|arr| {
            // Dedup while preserving first-seen order: a repeated group_id would otherwise
            // produce duplicate per-group entries in a response and redundant (harmless but
            // misleading) work downstream.
            let mut seen = std::collections::HashSet::new();
            arr.iter()
                .map(|v| v.as_str().unwrap_or_default().to_string())
                .filter(|s| seen.insert(s.clone()))
                .collect::<Vec<_>>()
        })
        .ok_or_else(|| {
            Error::Ipc(
                "group_ids is required and must be a non-empty array of non-empty strings"
                    .to_string(),
            )
        })
}

/// Returns a deduplicated list of entity UUIDs from edge source and target endpoints.
fn edge_endpoint_uuids(edges: &[crate::types::RelatesToEdge]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut uuids = Vec::new();
    for edge in edges {
        for uuid in [&edge.source_node_uuid, &edge.target_node_uuid] {
            if seen.insert(uuid.clone()) {
                uuids.push(uuid.clone());
            }
        }
    }
    uuids
}

/// Enriches an edge with episode info derived from its source and target entity UUIDs.
///
/// Uses either-endpoint semantics: any episode that mentions the source OR target entity
/// is attributed to the edge. Episodes appearing via both endpoints are deduplicated.
fn enrich_edge_from_entity_ep_info(
    edge: &mut crate::types::RelatesToEdge,
    ep_info: &HashMap<String, (Vec<String>, Vec<String>)>,
) {
    let mut seen_ep_uuids = std::collections::HashSet::new();
    let mut ep_uuids = Vec::new();
    let mut src_descs = Vec::new();
    for endpoint_uuid in [&edge.source_node_uuid, &edge.target_node_uuid] {
        if let Some((uuids, descs)) = ep_info.get(endpoint_uuid) {
            for (ep_uuid, src_desc) in uuids.iter().zip(descs.iter()) {
                if seen_ep_uuids.insert(ep_uuid.clone()) {
                    ep_uuids.push(ep_uuid.clone());
                    src_descs.push(src_desc.clone());
                }
            }
        }
    }
    edge.episode_uuids = ep_uuids;
    edge.source_descriptions = src_descs;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn min_similarity_param_parsing() {
        assert_eq!(optional_min_similarity_param(&Value::Null).unwrap(), None);
        assert_eq!(
            optional_min_similarity_param(&json!(0.5)).unwrap(),
            Some(0.5)
        );
        assert_eq!(optional_min_similarity_param(&json!(0)).unwrap(), Some(0.0));
        assert_eq!(optional_min_similarity_param(&json!(7)).unwrap(), Some(1.0));
        assert_eq!(
            optional_min_similarity_param(&json!(-3.5)).unwrap(),
            Some(0.0)
        );
        for bad in [json!("0.5"), json!(true), json!({}), json!([0.5])] {
            assert!(optional_min_similarity_param(&bad).is_err(), "{bad}");
        }
    }

    // #407: a single test function, not five, because `cargo test` runs tests within a binary
    // in parallel by default — separate tests toggling the same process-global env var would
    // race each other. No other test in this file sets LCG_CHUNK_TEXT_ADVISORY_MAX_CHARS
    // (though the handler itself reads it, same as every call to resolve_chunk_text_advisory_
    // max_chars below), so bundling into one function keeps the override window to a single,
    // short-lived block instead of five concurrent ones.
    #[test]
    fn resolve_chunk_text_advisory_max_chars_parse_cases() {
        std::env::remove_var("LCG_CHUNK_TEXT_ADVISORY_MAX_CHARS");
        assert_eq!(
            resolve_chunk_text_advisory_max_chars(),
            CHUNK_TEXT_ADVISORY_MAX_CHARS_DEFAULT,
            "unset falls back to default"
        );

        std::env::set_var("LCG_CHUNK_TEXT_ADVISORY_MAX_CHARS", "12345");
        assert_eq!(
            resolve_chunk_text_advisory_max_chars(),
            12345,
            "valid override is used"
        );

        std::env::set_var("LCG_CHUNK_TEXT_ADVISORY_MAX_CHARS", "not-a-number");
        assert_eq!(
            resolve_chunk_text_advisory_max_chars(),
            CHUNK_TEXT_ADVISORY_MAX_CHARS_DEFAULT,
            "non-numeric falls back to default"
        );

        std::env::set_var("LCG_CHUNK_TEXT_ADVISORY_MAX_CHARS", "0");
        assert_eq!(
            resolve_chunk_text_advisory_max_chars(),
            CHUNK_TEXT_ADVISORY_MAX_CHARS_DEFAULT,
            "zero falls back to default"
        );

        std::env::set_var("LCG_CHUNK_TEXT_ADVISORY_MAX_CHARS", "-1");
        assert_eq!(
            resolve_chunk_text_advisory_max_chars(),
            CHUNK_TEXT_ADVISORY_MAX_CHARS_DEFAULT,
            "negative falls back to default"
        );

        std::env::remove_var("LCG_CHUNK_TEXT_ADVISORY_MAX_CHARS");
    }

    // issue #414 FR-001: the three states a caller must be able to distinguish.
    #[test]
    fn wal_generation_status_not_applicable_for_never_hydrated() {
        assert_eq!(wal_generation_status(None, None), "not_applicable");
    }

    #[test]
    fn wal_generation_status_unknown_for_content_with_no_generation() {
        // The reproduction's case: *.jsonl content exists, but no readable
        // .wal-generation.json (missing or corrupt — both collapse to None upstream).
        assert_eq!(wal_generation_status(Some(42), None), "unknown");
    }

    #[test]
    fn wal_generation_status_known_when_generation_is_recorded() {
        assert_eq!(wal_generation_status(Some(42), Some("gen-a")), "known");
    }

    #[test]
    fn wal_generation_status_known_for_freshly_minted_still_empty_stream() {
        // A stream just created by WalWriter::new mints a generation immediately even though
        // it has no content yet (max_seq: None) — this must report "known", not
        // "not_applicable", since a generation genuinely is recorded.
        assert_eq!(wal_generation_status(None, Some("gen-a")), "known");
    }

    // issue #456 FR-001: the three hydration states a caller must be able to distinguish.
    #[test]
    fn wal_hydration_status_not_applicable_when_no_wal_content() {
        assert_eq!(wal_hydration_status(None, None), "not_applicable");
        assert_eq!(wal_hydration_status(Some(0), None), "not_applicable");
        assert_eq!(wal_hydration_status(None, Some(0)), "not_applicable");
        assert_eq!(wal_hydration_status(Some(5), Some(0)), "not_applicable");
    }

    #[test]
    fn wal_hydration_status_wal_ahead_when_applied_never_backfilled() {
        assert_eq!(wal_hydration_status(None, Some(5)), "wal_ahead");
    }

    #[test]
    fn wal_hydration_status_wal_ahead_when_applied_lags_max() {
        assert_eq!(wal_hydration_status(Some(2), Some(5)), "wal_ahead");
    }

    #[test]
    fn wal_hydration_status_hydrated_when_applied_matches_max() {
        assert_eq!(wal_hydration_status(Some(5), Some(5)), "hydrated");
    }

    #[test]
    fn wal_hydration_status_hydrated_when_applied_exceeds_max() {
        // applied_seq > max_seq (e.g. following a generation reset elsewhere) is treated as
        // "hydrated", not a distinct anomaly state — see the issue's Assumptions.
        assert_eq!(wal_hydration_status(Some(9), Some(5)), "hydrated");
    }

    #[test]
    fn wal_hydration_status_not_applicable_for_single_entry_wal_is_a_known_limitation() {
        // A group whose entire WAL history is exactly one entry has max_seq == Some(0) (seq is
        // 0-indexed), which is indistinguishable via max_seq alone from "no content at all" —
        // and a genuinely fresh group's backfilled applied_seq is also Some(0), the same value a
        // genuinely-caught-up group would have. Neither "not_applicable" nor "hydrated" is
        // correct for the colliding case; this asserts the deliberate, documented choice (see
        // wal_hydration_status's doc comment) rather than leaving it as an unverified gap.
        assert_eq!(wal_hydration_status(Some(0), Some(0)), "not_applicable");
        assert_eq!(wal_hydration_status(None, Some(0)), "not_applicable");
    }

    // issue #440 FR-007/FR-008: the four states a caller must be able to distinguish.
    #[test]
    fn embedding_model_status_not_applicable_when_nothing_ever_applied() {
        assert_eq!(
            embedding_model_status(None, None, None, ("bge-base-en-v1.5", 768, "")),
            "not_applicable"
        );
        // Even a recorded identity can't apply if applied_seq itself is None — that combination
        // shouldn't arise in practice (set_wal_position always writes both together), but the
        // classification must still be governed by applied_seq, not by whether identity is Some.
        assert_eq!(
            embedding_model_status(
                None,
                Some(("bge-base-en-v1.5", 768)),
                None,
                ("bge-base-en-v1.5", 768, "")
            ),
            "not_applicable"
        );
    }

    #[test]
    fn embedding_model_status_unknown_when_position_recorded_without_identity() {
        // A pre-#440 write, or one with recompute disabled: a position exists but no embedding
        // identity was ever recorded alongside it.
        assert_eq!(
            embedding_model_status(Some(42), None, None, ("bge-base-en-v1.5", 768, "")),
            "unknown"
        );
    }

    #[test]
    fn embedding_model_status_match_when_identity_equals_running() {
        assert_eq!(
            embedding_model_status(
                Some(42),
                Some(("bge-base-en-v1.5", 768)),
                None,
                ("bge-base-en-v1.5", 768, "")
            ),
            "match"
        );
    }

    #[test]
    fn embedding_model_status_mismatch_on_model_name_difference() {
        assert_eq!(
            embedding_model_status(
                Some(42),
                Some(("bge-base-en-v1.5", 768)),
                None,
                ("other-model", 768, "")
            ),
            "mismatch"
        );
    }

    #[test]
    fn embedding_model_status_mismatch_on_dimension_difference_alone() {
        // Edge Cases: a dimension override under the same model name still counts as a
        // model-identity mismatch, not just a model-name mismatch.
        assert_eq!(
            embedding_model_status(
                Some(42),
                Some(("bge-base-en-v1.5", 768)),
                None,
                ("bge-base-en-v1.5", 1024, "")
            ),
            "mismatch"
        );
    }

    // issue #790 FR-008/FR-009/FR-011: the document prefix is part of identity.
    #[test]
    fn embedding_model_status_pre_790_null_prefix_matches_profile_none() {
        // A pre-feature row (no recorded prefix) under profile `none` must not force a re-embed.
        assert_eq!(
            embedding_model_status(
                Some(42),
                Some(("bge-base-en-v1.5", 768)),
                None,
                ("bge-base-en-v1.5", 768, "")
            ),
            "match"
        );
        assert_eq!(
            embedding_model_status(
                Some(42),
                Some(("bge-base-en-v1.5", 768)),
                Some(""),
                ("bge-base-en-v1.5", 768, "")
            ),
            "match"
        );
    }

    #[test]
    fn embedding_model_status_mismatch_on_document_prefix_difference() {
        // none -> nomic-v1.5: stored vectors were computed without the document prefix.
        assert_eq!(
            embedding_model_status(
                Some(42),
                Some(("nomic-embed-text", 768)),
                None,
                ("nomic-embed-text", 768, "search_document: ")
            ),
            "mismatch"
        );
        // ...and the reverse direction.
        assert_eq!(
            embedding_model_status(
                Some(42),
                Some(("nomic-embed-text", 768)),
                Some("search_document: "),
                ("nomic-embed-text", 768, "")
            ),
            "mismatch"
        );
        assert_eq!(
            embedding_model_status(
                Some(42),
                Some(("nomic-embed-text", 768)),
                Some("search_document: "),
                ("nomic-embed-text", 768, "search_document: ")
            ),
            "match"
        );
    }
}
