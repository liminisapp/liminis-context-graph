//! `knowledge_process_batch` (issue #1006, ADR-1006): an ordered list of document and chunk
//! ingests whose extractions run up to N at a time and whose commits follow list order, so the
//! graph equals the one the same list builds serially.

use std::sync::Mutex;

use futures::future::BoxFuture;

use super::chunk_ingest::ChunkIngest;
use super::*;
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

/// `knowledge_process_batch`: see the module docs.
pub(super) async fn handle_knowledge_process_batch(
    req: &IpcRequest,
    state: Arc<AppState>,
    progress_tx: Option<UnboundedSender<Value>>,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<Value, Error> {
    let p = &req.params;
    let deadline_ms = crate::deadline::parse_deadline_ms(p)?;
    let concurrency = ordered::resolve_concurrency(parse_extraction_concurrency_param(
        &p["extraction_concurrency"],
    )?);
    let items = match &p["items"] {
        Value::Array(a) if !a.is_empty() => a,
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
    let started = Instant::now();
    let deadline = crate::deadline::RequestDeadline::start(cancel, deadline_ms);
    let token = deadline.token();
    // Tracks a write in flight for the whole run so `rebuild_from_wal` gates on it.
    let _active = episode::active_write_guard(&state);
    // Read once per request (issue #1012), so a long batch neither re-reads it per item nor warns
    // once per item about an unparseable value.
    let consolidation_concurrency = crate::summary_merge::resolve_consolidation_concurrency(None);

    let built: Vec<(String, Arc<dyn OrderedJob>)> = items
        .iter()
        .map(|item| build_job(item, &state, &token, consolidation_concurrency))
        .collect();
    let kinds: Vec<String> = built.iter().map(|(k, _)| k.clone()).collect();
    let jobs: Vec<Arc<dyn OrderedJob>> = built.into_iter().map(|(_, j)| j).collect();
    let total = jobs.len();
    // An item can reach its outcome before an earlier one does (a later item that fails
    // validation, or is blocked, never waits for a commit), so frames are held back and sent in
    // list order: frame `i` goes out once items `0..=i` all have an outcome.
    let mut statuses: Vec<Option<&'static str>> = vec![None; total];
    let mut next = 0usize;
    let kinds_cb = kinds.clone();
    let outcomes = ordered::run(jobs, concurrency, token.clone(), |i, o| {
        statuses[i] = Some(match o {
            ItemOutcome::Ok(_) => "ok",
            ItemOutcome::Err(_) => "error",
            ItemOutcome::Blocked { .. } => "blocked",
            ItemOutcome::NotRun => "not_run",
        });
        while let Some(Some(status)) = statuses.get(next) {
            if let Some(tx) = &progress_tx {
                let _ = tx.send(json!({
                    "type": "progress",
                    "phase": "item",
                    "index": next,
                    "kind": kinds_cb[next],
                    "status": status,
                    "done": next + 1,
                    "total": total,
                }));
            }
            next += 1;
        }
    })
    .await;

    let (mut ok, mut errors, mut blocked, mut not_run) = (0, 0, 0, 0);
    let results: Vec<Value> = outcomes
        .into_iter()
        .enumerate()
        .map(|(i, o)| match o {
            ItemOutcome::Ok(v) => {
                ok += 1;
                json!({"index": i, "kind": kinds[i], "status": "ok", "result": v})
            }
            ItemOutcome::Err(e) => {
                errors += 1;
                // An item the batch deadline interrupted sees `Cancelled`; report it with the
                // code its own method would use (`-32006`), as the result schema promises.
                // A commit in progress is never cancelled, so the item was still extracting or
                // waiting for its ordered turn.
                let e = deadline.classify(e, "extracting", kinds[i] == "document");
                json!({"index": i, "kind": kinds[i], "status": "error", "error": error_json(&e)})
            }
            ItemOutcome::Blocked { by } => {
                blocked += 1;
                json!({
                    "index": i, "kind": kinds[i], "status": "blocked", "blocked_by_item": by,
                    "error": {"code": -32000, "message": format!(
                        "not committed: item {by}, which targets the same document or chunk_id, failed"
                    )},
                })
            }
            ItemOutcome::NotRun => {
                not_run += 1;
                json!({"index": i, "kind": kinds[i], "status": "not_run"})
            }
        })
        .collect();
    let mut body = json!({
        "success": errors == 0 && blocked == 0 && not_run == 0,
        "extraction_concurrency": concurrency.min(MAX_EXTRACTION_CONCURRENCY),
        "items": results,
        "counts": {"total": total, "ok": ok, "error": errors, "blocked": blocked, "not_run": not_run},
        "duration_seconds": started.elapsed().as_secs_f64(),
    });
    if deadline.exceeded() {
        body["deadline_exceeded"] = json!(true);
    }
    Ok(body)
}
