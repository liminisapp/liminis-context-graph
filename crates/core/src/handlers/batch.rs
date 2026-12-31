//! `knowledge_process_batch` (issue #1006, ADR-1006): an ordered list of document and chunk
//! ingests whose extractions run up to N at a time and whose commits follow list order, so the
//! graph equals the one the same list builds serially.

use std::sync::Mutex;

use futures::future::BoxFuture;

use super::chunk_ingest::ChunkIngest;
use super::*;
use crate::ingest_job::BatchCounts;
use crate::ordered::{
    self, Extracted, ItemOutcome, JobKeys, JobPlan, OrderedJob, MAX_EXTRACTION_CONCURRENCY,
};

/// Most items one call accepts: the whole list is held in memory.
pub(super) const MAX_BATCH_ITEMS: usize = 1000;

// ── Chunk item ──────────────────────────────────────────────────────────────

struct ChunkPlanned {
    /// ADR-0858 in-flight registration, held until the job ends (its `Arc` is dropped).
    _inflight: crate::app_state::ChunkInflightGuard,
    body: Option<Value>,
}

struct ChunkJob {
    state: Arc<AppState>,
    ing: ChunkIngest,
    cancel: tokio_util::sync::CancellationToken,
    /// `LCG_CONSOLIDATION_CONCURRENCY`, resolved once per batch (issue #1012).
    consolidation_concurrency: usize,
    /// Set when the engine plans the item, so `duration_seconds` measures the item's own work
    /// rather than the time it spent queued behind earlier items.
    started: std::sync::OnceLock<Instant>,
    planned: Mutex<Option<ChunkPlanned>>,
}

impl ChunkJob {
    fn elapsed_seconds(&self) -> f64 {
        self.started
            .get()
            .map_or(0.0, |s| s.elapsed().as_secs_f64())
    }
}

impl OrderedJob for ChunkJob {
    fn keys(&self) -> JobKeys {
        JobKeys {
            chunk: Some((self.ing.group_id.clone(), self.ing.chunk_id.clone())),
            chunk_doc: self
                .ing
                .doc_id
                .clone()
                .map(|d| (self.ing.group_id.clone(), d)),
            ..Default::default()
        }
    }

    fn plan(self: Arc<Self>) -> BoxFuture<'static, Result<JobPlan, Error>> {
        Box::pin(async move {
            let _ = self.started.set(Instant::now());
            // Registered as in flight for its chunk like `knowledge_process_chunk` (ADR-0858).
            // The batch does not take part in `chunk_join_inflight` (ADR-0914): its items are distinct
            // requests and same-chunk ones are serialised by the engine.
            let (guard, alone) = self
                .state
                .chunk_inflight_enter(&self.ing.group_id, &self.ing.chunk_id);
            *self.planned.lock().unwrap_or_else(|p| p.into_inner()) = Some(ChunkPlanned {
                _inflight: guard,
                body: None,
            });
            if self.ing.noop_eligible() && alone {
                if let Some(mut body) = self.ing.check_unchanged(&self.state).await? {
                    body["duration_seconds"] = json!(self.elapsed_seconds());
                    return Ok(JobPlan {
                        units: Vec::new(),
                        immediate: Some(body),
                    });
                }
            }
            Ok(JobPlan {
                units: vec![true],
                immediate: None,
            })
        })
    }

    fn extract(
        self: Arc<Self>,
        _unit: usize,
        idle: bool,
        cancel: tokio_util::sync::CancellationToken,
    ) -> BoxFuture<'static, Result<Extracted, Error>> {
        Box::pin(async move {
            let input = episode::ExtractInput {
                name: self.ing.chunk_id.clone(),
                body: self.ing.chunk_text.clone(),
                group_id: self.ing.group_id.clone(),
                source_type: self.ing.source_type,
                custom_instructions: None,
                reference_time: self.ing.ref_time.clone(),
                document_context: None,
                fingerprint_base: String::new(),
                guard: idle.then(|| episode::GuardArgs {
                    origin: self.ing.origin.unwrap_or(crate::origin::Origin::Primary),
                    doc_id: self.ing.doc_id.clone(),
                    guard_chunk_collision: true,
                }),
            };
            episode::extract_episode(Arc::clone(&self.state), input, cancel, None, None)
                .await
                .map(|x| Box::new(x) as Extracted)
        })
    }

    fn commit(
        self: Arc<Self>,
        _unit: usize,
        extracted: Option<Extracted>,
    ) -> BoxFuture<'static, Result<(), Error>> {
        Box::pin(async move {
            let extracted = extracted
                .and_then(|x| x.downcast::<episode::ExtractedEpisode>().ok())
                .ok_or_else(|| Error::Ipc("chunk item: missing extraction".to_string()))?;
            let result = episode::resolve_and_commit_episode(
                Arc::clone(&self.state),
                &self.ing.chunk_id,
                &self.ing.chunk_text,
                "text",
                &self.ing.source_desc,
                &self.ing.ref_time,
                &self.ing.group_id,
                self.ing.source_type,
                None,
                &self.ing.attributes,
                episode::EpisodeOpts {
                    consolidation_concurrency: Some(self.consolidation_concurrency),
                    ..self.ing.episode_opts(self.cancel.clone(), None, None)
                },
                *extracted,
            )
            .await?;
            let mut body = self.ing.result_body(&self.state, &result);
            body["duration_seconds"] = json!(self.elapsed_seconds());
            if let Some(w) = oversize_warning(self.ing.chunk_text_chars, self.ing.threshold_chars) {
                body["warning"] = w;
            }
            if let Some(p) = self
                .planned
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_mut()
            {
                p.body = Some(body);
            }
            Ok(())
        })
    }

    fn finish_is_read_only(&self) -> bool {
        // The unit commit is the chunk's whole write; `finish` only hands back its stored body.
        true
    }

    fn finish(self: Arc<Self>) -> BoxFuture<'static, Result<Value, Error>> {
        Box::pin(async move {
            self.planned
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_mut()
                .and_then(|p| p.body.take())
                .ok_or_else(|| Error::Ipc("chunk item finished without a result".to_string()))
        })
    }
}

// ── An item that failed validation ──────────────────────────────────────────

/// Fails at its plan step with the validation error, but keeps its (leniently read) keys so later
/// items for the same document or chunk are blocked behind it instead of committing out of order.
struct FailedJob {
    keys: JobKeys,
    err: Mutex<Option<Error>>,
}

impl OrderedJob for FailedJob {
    fn keys(&self) -> JobKeys {
        self.keys.clone()
    }
    fn plan(self: Arc<Self>) -> BoxFuture<'static, Result<JobPlan, Error>> {
        Box::pin(async move {
            Err(self
                .err
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take()
                .unwrap_or_else(|| Error::Ipc("invalid item".to_string())))
        })
    }
    fn extract(
        self: Arc<Self>,
        _: usize,
        _: bool,
        _: tokio_util::sync::CancellationToken,
    ) -> BoxFuture<'static, Result<Extracted, Error>> {
        Box::pin(async { Err(Error::Cancelled) })
    }
    fn commit(
        self: Arc<Self>,
        _: usize,
        _: Option<Extracted>,
    ) -> BoxFuture<'static, Result<(), Error>> {
        Box::pin(async { Ok(()) })
    }
    fn finish(self: Arc<Self>) -> BoxFuture<'static, Result<Value, Error>> {
        Box::pin(async { Ok(Value::Null) })
    }
}

fn lenient_keys(kind: &str, p: &Value) -> JobKeys {
    let group = p["group_id"]
        .as_str()
        .unwrap_or(DEFAULT_GROUP_ID)
        .to_string();
    match kind {
        "document" => JobKeys {
            document: p["doc_id"].as_str().map(|d| (group.clone(), d.to_string())),
            ..Default::default()
        },
        "chunk" => JobKeys {
            chunk: p["chunk_id"]
                .as_str()
                .map(|c| (group.clone(), c.to_string())),
            chunk_doc: p["doc_id"].as_str().map(|d| (group.clone(), d.to_string())),
            ..Default::default()
        },
        _ => JobKeys::default(),
    }
}

fn build_job(
    item: &Value,
    state: &Arc<AppState>,
    token: &tokio_util::sync::CancellationToken,
    consolidation_concurrency: usize,
) -> (String, Arc<dyn OrderedJob>) {
    let kind = item["kind"].as_str().unwrap_or("").to_string();
    let p = &item["params"];
    let built = (|| -> Result<Arc<dyn OrderedJob>, Error> {
        if !item.is_object() {
            return Err(Error::Ipc("each item must be an object".to_string()));
        }
        if !p.is_object() {
            return Err(Error::Ipc("item.params must be an object".to_string()));
        }
        for key in ["deadline_ms", "extraction_concurrency"] {
            if !p[key].is_null() {
                return Err(Error::Ipc(format!(
                    "{key} is set per batch, not per item: pass it at the top level of \
                     knowledge_process_batch"
                )));
            }
        }
        match kind.as_str() {
            "document" => {
                let req = document_request_from_params(p, None, None)?;
                Ok(crate::document::ingest::document_job(
                    Arc::clone(state),
                    req,
                    None,
                    token.clone(),
                    consolidation_concurrency,
                ) as Arc<dyn OrderedJob>)
            }
            "chunk" => Ok(Arc::new(ChunkJob {
                state: Arc::clone(state),
                ing: ChunkIngest::parse(p)?,
                cancel: token.clone(),
                consolidation_concurrency,
                started: std::sync::OnceLock::new(),
                planned: Mutex::new(None),
            }) as Arc<dyn OrderedJob>),
            other => Err(Error::Ipc(format!(
                "item.kind must be \"document\" or \"chunk\", got {other:?}"
            ))),
        }
    })();
    match built {
        Ok(job) => (kind, job),
        Err(e) => (
            kind.clone(),
            Arc::new(FailedJob {
                keys: lenient_keys(&kind, p),
                err: Mutex::new(Some(e)),
            }),
        ),
    }
}

/// A failed item's error: exactly the code, message and structured `data` its own method would
/// have returned (`ipc_error_for`, which the dispatcher uses too).
fn error_json(e: &Error) -> Value {
    serde_json::to_value(ipc_error_for(e, crate::write_policy::current()))
        .unwrap_or_else(|_| json!({"code": -32000, "message": e.to_string()}))
}

/// A validated `knowledge_process_batch` request: everything both the connected and the detached
/// (issue #1039, ADR-1039) paths need, checked before anything is started or registered.
///
/// The items are borrowed from the request for a connected run (the request outlives it, so no
/// second copy of up to 1000 documents is held for the hours it can take) and copied once, by
/// [`BatchRequest::into_owned`], for a detached run, whose `'static` task outlives the request.
pub(super) struct BatchRequest<'a> {
    deadline_ms: Option<u64>,
    concurrency: usize,
    items: std::borrow::Cow<'a, [Value]>,
}

impl<'a> BatchRequest<'a> {
    fn into_owned(self) -> BatchRequest<'static> {
        BatchRequest {
            deadline_ms: self.deadline_ms,
            concurrency: self.concurrency,
            items: std::borrow::Cow::Owned(self.items.into_owned()),
        }
    }

    pub(super) fn total(&self) -> usize {
        self.items.len()
    }

    pub(super) fn extraction_concurrency(&self) -> usize {
        self.concurrency.min(MAX_EXTRACTION_CONCURRENCY)
    }
}

/// Validates the request-level params of `knowledge_process_batch`. Item-level problems are not
/// request errors: they become per-item outcomes (see [`build_job`]).
pub(super) fn parse_batch_request(p: &Value) -> Result<BatchRequest<'_>, Error> {
    let deadline_ms = crate::deadline::parse_deadline_ms(p)?;
    let concurrency = ordered::resolve_concurrency(parse_extraction_concurrency_param(
        &p["extraction_concurrency"],
    )?);
    let items = match &p["items"] {
        Value::Array(a) if !a.is_empty() => std::borrow::Cow::Borrowed(a.as_slice()),
        Value::Array(_) => return Err(Error::Ipc("items must not be empty".to_string())),
        _ => {
            return Err(Error::Ipc(
                "items is required and must be an array".to_string(),
            ))
        }
    };
    if items.len() > MAX_BATCH_ITEMS {
        return Err(Error::Ipc(format!(
            "items has {} entries, over the limit of {MAX_BATCH_ITEMS} per call",
            items.len()
        )));
    }
    Ok(BatchRequest {
        deadline_ms,
        concurrency,
        items,
    })
}

/// The optional `detach` param: absent/null is `false`; anything but a boolean is a validation
/// error (issue #1039).
pub(super) fn parse_detach(p: &Value) -> Result<bool, Error> {
    match &p["detach"] {
        Value::Null => Ok(false),
        Value::Bool(b) => Ok(*b),
        _ => Err(Error::Ipc("detach must be a boolean".to_string())),
    }
}

/// One item's entry in the batch result, built the same way whether the run is connected or
/// detached. An item the batch deadline interrupted sees `Cancelled`; it is reported with the
/// code its own method would use (`-32006`), as the result schema promises. A commit in progress
/// is never cancelled, so the item was still extracting or waiting for its ordered turn.
fn entry_json(
    i: usize,
    kind: &str,
    outcome: &ItemOutcome,
    deadline: &crate::deadline::RequestDeadline,
) -> Value {
    match outcome {
        ItemOutcome::Ok(v) => json!({"index": i, "kind": kind, "status": "ok", "result": v}),
        ItemOutcome::Err(e) => {
            let error = match e {
                Error::Cancelled => error_json(&deadline.classify(
                    Error::Cancelled,
                    "extracting",
                    kind == "document",
                )),
                other => error_json(other),
            };
            json!({"index": i, "kind": kind, "status": "error", "error": error})
        }
        ItemOutcome::Blocked { by } => json!({
            "index": i, "kind": kind, "status": "blocked", "blocked_by_item": by,
            "error": {"code": -32000, "message": format!(
                "not committed: item {by}, which targets the same document or chunk_id, failed"
            )},
        }),
        ItemOutcome::NotRun => json!({"index": i, "kind": kind, "status": "not_run"}),
    }
}

/// Runs a validated batch to its end and returns the result body. Shared by the connected path
/// and the detached job (issue #1039), so both build the same entries and the same body.
/// `on_entry(entry, stopped)` is called once per item, in list order, as soon as items `0..=i`
/// all have an outcome (an item can reach its outcome before an earlier one does: a later item
/// that fails validation, or is blocked, never waits for a commit). `stopped` is true when the run
/// was cut short for that item (it never started, or a cancel interrupted it), taken from the
/// item's outcome rather than from the entry's text.
pub(super) async fn run_batch(
    req: &BatchRequest<'_>,
    state: Arc<AppState>,
    parent: tokio_util::sync::CancellationToken,
    mut on_entry: impl FnMut(&Value, bool),
) -> Value {
    let started = Instant::now();
    let deadline = crate::deadline::RequestDeadline::start(parent, req.deadline_ms);
    let token = deadline.token();
    // Tracks a write in flight for the whole run so `rebuild_from_wal` gates on it.
    let _active = episode::active_write_guard(&state);
    // Read once per request (issue #1012), so a long batch neither re-reads it per item nor warns
    // once per item about an unparseable value.
    let consolidation_concurrency = crate::summary_merge::resolve_consolidation_concurrency(None);

    let built: Vec<(String, Arc<dyn OrderedJob>)> = req
        .items
        .iter()
        .map(|item| build_job(item, &state, &token, consolidation_concurrency))
        .collect();
    let kinds: Vec<String> = built.iter().map(|(k, _)| k.clone()).collect();
    let jobs: Vec<Arc<dyn OrderedJob>> = built.into_iter().map(|(_, j)| j).collect();
    let total = jobs.len();
    let mut released: Vec<Option<Value>> = vec![None; total];
    let mut ready: Vec<Option<(Value, bool)>> = vec![None; total];
    let mut next = 0usize;
    let outcomes = ordered::run(jobs, req.concurrency, token.clone(), |i, o| {
        let stopped = matches!(o, ItemOutcome::NotRun | ItemOutcome::Err(Error::Cancelled));
        ready[i] = Some((entry_json(i, &kinds[i], o, &deadline), stopped));
        // Moved, not copied, from `ready` to `released`: each entry is held once.
        while let Some((entry, stopped)) = ready.get_mut(next).and_then(Option::take) {
            on_entry(&entry, stopped);
            released[next] = Some(entry);
            next += 1;
        }
    })
    .await;

    // Every outcome normally went through the callback; anything it did not deliver is built
    // here from the returned list.
    let mut counts = BatchCounts {
        total,
        ..Default::default()
    };
    let results: Vec<Value> = outcomes
        .into_iter()
        .enumerate()
        .map(|(i, o)| {
            let entry = released[i]
                .take()
                .unwrap_or_else(|| entry_json(i, &kinds[i], &o, &deadline));
            counts.add(&entry);
            entry
        })
        .collect();
    let mut body = json!({
        "success": counts.success(),
        "extraction_concurrency": req.extraction_concurrency(),
        "items": results,
        "counts": counts.to_json(),
        "duration_seconds": started.elapsed().as_secs_f64(),
    });
    if deadline.exceeded() {
        body["deadline_exceeded"] = json!(true);
    }
    body
}

/// `knowledge_process_batch`: see the module docs.
pub(super) async fn handle_knowledge_process_batch(
    req: &IpcRequest,
    state: Arc<AppState>,
    progress_tx: Option<UnboundedSender<Value>>,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<Value, Error> {
    let batch = parse_batch_request(&req.params)?;
    let detach = parse_detach(&req.params)?;
    let total = batch.total();
    if detach {
        // A detached call does not stream: it returns once the job is registered, so a
        // `_progress_token` is ignored. Group policy and every validation above have already run
        // (`handle`, `parse_batch_request`), so no `job_id` exists for a refused request.
        let _ = progress_tx;
        return start_detached(batch.into_owned(), state);
    }
    Ok(run_batch(&batch, state, cancel, |entry, _stopped| {
        if let Some(tx) = &progress_tx {
            let index = entry["index"].as_u64().unwrap_or(0) as usize;
            let _ = tx.send(json!({
                "type": "progress",
                "phase": "item",
                "index": index,
                "kind": entry["kind"],
                "status": entry["status"],
                "done": index + 1,
                "total": total,
            }));
        }
    })
    .await)
}

/// Registers a detached job and runs the batch on a spawned task (issue #1039, ADR-1039).
///
/// The job's token is a child of the service's shutdown token, never of the request's: a client
/// disconnect (ADR-0861) cancels the request token and must not touch the job. The task writes
/// each list-ordered entry into the registry and ends the job with the batch's own result body.
fn start_detached(batch: BatchRequest<'static>, state: Arc<AppState>) -> Result<Value, Error> {
    let total = batch.total();
    let (job_id, token) =
        state
            .ingest_jobs
            .start(total, batch.extraction_concurrency(), &state.cancel_token)?;
    let task_state = Arc::clone(&state);
    let id = job_id.clone();
    let handle = tokio::spawn(async move {
        let guard = crate::ingest_job::JobGuard::new(&task_state.ingest_jobs, id.clone());
        let body = run_batch(&batch, Arc::clone(&task_state), token, |entry, stopped| {
            task_state.ingest_jobs.push_entry(&id, entry, stopped)
        })
        .await;
        task_state.ingest_jobs.finish(&id, &body);
        guard.disarm();
    });
    state.ingest_jobs.set_handle(&job_id, handle);
    Ok(json!({"job_id": job_id, "total": total}))
}

// ── knowledge_job_status / knowledge_job_cancel (issue #1039, ADR-1039) ─────────────────────────

fn parse_job_id(p: &Value) -> Result<String, Error> {
    match &p["job_id"] {
        Value::String(s) if !s.is_empty() => Ok(s.clone()),
        _ => Err(Error::InvalidArgument(
            "job_id is required and must be a non-empty string".to_string(),
        )),
    }
}

/// `knowledge_job_status`: the state, counts and list-ordered entries of a detached job, paged
/// with `cursor` (the position is the next entry index). `next_cursor` is present while more
/// entries exist or the job still runs, so a poller keeps its place; it is absent once a finished
/// job's last entry has been returned.
pub(super) async fn handle_knowledge_job_status(
    req: &IpcRequest,
    state: Arc<AppState>,
) -> Result<Value, Error> {
    use crate::read_page as rp;
    let p = &req.params;
    let job_id = parse_job_id(p)?;
    let paged = rp::is_paged(p);
    let cursor = rp::parse_cursor_strict(p)?;
    let limit = rp::parse_page_size(p, usize::MAX, paged)?;
    let shape = rp::shape_of(rp::JOB_STATUS_TAG, &json!({ "job_id": job_id }));
    let start = match cursor {
        Some(c) => {
            let pos = rp::decode_cursor_strict(&c, rp::JOB_STATUS_TAG, &shape)?;
            pos["i"]
                .as_u64()
                .ok_or_else(|| Error::InvalidCursor("malformed".to_string()))? as usize
        }
        None => 0,
    };
    let snap = state.ingest_jobs.snapshot(&job_id, start, Some(limit))?;
    if start > snap.released {
        return Err(Error::InvalidCursor(
            "cursor is past the entries this job has released".to_string(),
        ));
    }
    let mut body = json!({
        "job_id": snap.job_id,
        "state": snap.state.as_str(),
        "total": snap.total,
        "counts": snap.counts.to_json(),
        "extraction_concurrency": snap.extraction_concurrency,
        "started_at": snap.started_at.to_rfc3339(),
        "elapsed_seconds": snap.elapsed_seconds,
    });
    if let Some(Value::Object(f)) = &snap.final_fields {
        for (k, v) in f {
            body[k] = v.clone();
        }
    }
    if let Some(e) = &snap.error {
        body["error"] = json!(e);
    }
    if snap.cancel_requested {
        body["cancel_requested"] = json!(true);
    }
    // The page is cut at an entry boundary when it would pass the reply-size ceiling (#1034).
    let overhead = crate::read_guard::serialized_len(&body, usize::MAX).unwrap_or(0) + 400;
    // The page is sized on the shared entries; only the ones that fit are copied, after the
    // registry lock was released.
    let fit = crate::read_guard::fit_prefix_iter(
        "knowledge_job_status",
        snap.entries.iter().map(|e| &**e),
        overhead,
    )?;
    let next = start + fit.count;
    let entries: Vec<Value> = snap
        .entries
        .iter()
        .take(fit.count)
        .map(|e| (**e).clone())
        .collect();
    body["items"] = Value::Array(entries);
    if next < snap.released || snap.state == crate::ingest_job::JobState::Running {
        body["next_cursor"] = json!(rp::encode_cursor(
            rp::JOB_STATUS_TAG,
            &shape,
            json!({ "i": next })
        ));
    }
    Ok(body)
}

/// `knowledge_job_cancel`: asks a running detached job to stop, as a disconnect stops a connected
/// batch (a commit in flight finishes, unstarted items are `not_run`). Idempotent: on a finished
/// job it reports the final state with `cancel_requested: false`.
pub(super) async fn handle_knowledge_job_cancel(
    req: &IpcRequest,
    state: Arc<AppState>,
) -> Result<Value, Error> {
    let job_id = parse_job_id(&req.params)?;
    let out = state.ingest_jobs.cancel(&job_id)?;
    Ok(json!({
        "job_id": job_id,
        "state": out.state.as_str(),
        "cancel_requested": out.cancel_requested,
    }))
}
