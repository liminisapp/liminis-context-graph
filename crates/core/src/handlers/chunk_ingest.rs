//! The shared half of `knowledge_process_chunk` (issue #1006, ADR-1006): parsing and validating
//! the request, the unchanged-resubmission no-op, the episode options and the result body. The
//! single-chunk handler and the ordered batch method both call it, so a chunk item in a batch is
//! validated, no-op'd and reported exactly as the same request to `knowledge_process_chunk` would
//! be.

use super::*;

/// A validated `knowledge_process_chunk` request.
pub(super) struct ChunkIngest {
    pub chunk_text: String,
    pub chunk_id: String,
    pub source_file: String,
    pub group_id: String,
    pub attributes: String,
    pub origin: Option<crate::origin::Origin>,
    pub ref_time: String,
    pub explicit_reference_time_us: Option<i64>,
    pub chunk_text_chars: usize,
    pub threshold_chars: usize,
    pub source_desc: String,
    pub source_type: SourceType,
    pub supersede: bool,
    pub keep: Vec<String>,
    pub doc_id: Option<String>,
}

impl ChunkIngest {
    /// Validates `p` (everything but `deadline_ms`, which the caller parses first).
    pub(super) fn parse(p: &Value) -> Result<Self, Error> {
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
        // (none when omitted, i.e. "now"); the unchanged check (#858) reuses it.
        let (ref_time, explicit_reference_time_us) = match p["reference_time"].as_str() {
            Some(s) => {
                let t = chrono::DateTime::parse_from_rfc3339(s).map_err(|_| {
                    Error::Ipc(format!("reference_time is not valid ISO 8601: {s}"))
                })?;
                (s.to_string(), Some(t.timestamp_micros()))
            }
            None => (chrono::Utc::now().to_rfc3339(), None),
        };

        // #407 FR-001/FR-006: purely observational — character count (not bytes), computed
        // independent of add_episode's outcome, changing nothing about its inputs or the
        // episode/WAL/DB path (FR-004, SC-005).
        let chunk_text_chars = chunk_text.chars().count();
        let threshold_chars = resolve_chunk_text_advisory_max_chars();

        let source_desc = format!("{}:{}", source_file, chunk_id);
        let source_type = if source_file.to_lowercase().ends_with(".json") {
            SourceType::Json
        } else {
            SourceType::Text
        };
        // Issue #705, FR-003: resubmitting a `chunk_id` supersedes that chunk's earlier live
        // episodes in this group once this ingest has fully succeeded. A multi-unit revision (one
        // chunk split into several calls under the same `chunk_id`) sends `supersede: false` on
        // every non-final unit and passes the episode uuids those units returned as
        // `same_revision_episode_uuids` on the final one, which are then kept live. Stateless: a
        // unit that fails means the final call never happens and the old episodes stay live.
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
        Ok(ChunkIngest {
            chunk_text,
            chunk_id,
            source_file,
            group_id,
            attributes,
            origin,
            ref_time,
            explicit_reference_time_us,
            chunk_text_chars,
            threshold_chars,
            source_desc,
            source_type,
            supersede,
            keep,
            doc_id,
        })
    }

    pub(super) fn view(&self) -> crate::chunk_unchanged::ChunkRequestView<'_> {
        crate::chunk_unchanged::ChunkRequestView {
            chunk_text: &self.chunk_text,
            chunk_id: &self.chunk_id,
            attributes: &self.attributes,
            origin: self.origin.unwrap_or(crate::origin::Origin::Primary),
            source_file: &self.source_file,
            doc_id: self.doc_id.as_deref(),
            explicit_reference_time_us: self.explicit_reference_time_us,
        }
    }

    /// Whether the unchanged no-op may apply: a plain supersede, not a multi-unit revision
    /// (FR-007). The caller also requires that no other call for the chunk is in flight.
    pub(super) fn noop_eligible(&self) -> bool {
        self.supersede && self.keep.is_empty()
    }

    /// A resubmission identical to the chunk's single live episode is a no-op — no embed, no
    /// extract, no write, no WAL record. Fails closed: anything but one chunk-attributable live
    /// episode that matches on every compared field returns `None` and takes the ordinary
    /// supersede path.
    pub(super) async fn check_unchanged(
        &self,
        state: &Arc<AppState>,
    ) -> Result<Option<Value>, Error> {
        // Refusals (#616 identity drift) apply to a no-op exactly as to an ingest.
        state.check_identity(&self.group_id)?;
        let db = load_db(state)?;
        let (gid, cid) = (self.group_id.clone(), self.chunk_id.clone());
        // Read under the shared lock, like the other read handlers, so a rebuild or clear in
        // progress cannot be observed half-applied. Released before the ingest, which takes the
        // exclusive lock itself.
        let live = {
            let _read = state.write_lock.read().await;
            tokio::task::spawn_blocking(move || {
                let conn = db.connect()?;
                conn.live_chunk_snapshot_for_chunk(&cid, &gid, &chrono::Utc::now().to_rfc3339())
            })
            .await??
        };
        let view = self.view();
        if let Some(existing) = crate::chunk_unchanged::unchanged_episode_uuid(&live, &view) {
            let existing = existing.to_string();
            // "One document has one origin": a no-op must be refused exactly where the ingest
            // it replaces would be (the matched row has the request's origin, but the
            // document's other chunks may not).
            if self.doc_id.is_some() {
                let db = load_db(state)?;
                let (gid, cid, did) = (
                    self.group_id.clone(),
                    self.chunk_id.clone(),
                    self.doc_id.clone(),
                );
                let org = self.origin.unwrap_or(crate::origin::Origin::Primary);
                let _read = state.write_lock.read().await;
                tokio::task::spawn_blocking(move || {
                    let conn = db.connect()?;
                    episode::check_origin_guards(&conn, &cid, &gid, org, did.as_deref(), true)
                })
                .await??;
            }
            return Ok(Some(json!({
                "success": true,
                "status": "unchanged",
                "chunk_id": self.chunk_id,
                "source_file": self.source_file,
                "episode_uuid": existing,
            })));
        }
        Ok(None)
    }

    pub(super) fn episode_opts(
        &self,
        token: tokio_util::sync::CancellationToken,
        progress_tx: Option<UnboundedSender<Value>>,
        phase: Option<crate::deadline::PhaseCell>,
    ) -> episode::EpisodeOpts {
        episode::EpisodeOpts {
            supersede: if self.supersede {
                episode::SupersedePolicy::ReviseChunk {
                    keep: self.keep.clone(),
                }
            } else {
                episode::SupersedePolicy::None
            },
            doc_id: self.doc_id.clone(),
            origin: self.origin,
            // `chunk_id` is a chunk identity here: a derived/answer unit may not revise a primary
            // one.
            guard_chunk_collision: true,
            // Issue #292: only this handler stamps `chunk`, which is what makes its own prior
            // writes recognisable to a later revise.
            write_path: episode::WritePath::Chunk,
            document: None,
            // Issue #853: store the two halves of `source_description` separately.
            source_file: Some(self.source_file.clone()),
            // Issue #861: per-request cancel (client disconnect) and phase progress. Issue #914:
            // the cancel token is the deadline's child, and the phase cell names where a deadline
            // landed.
            cancel: Some(token),
            progress: progress_tx,
            phase,
            retiring_episode_uuids: Vec::new(),
            // Issue #1012: one unit per request, so Phase B reads `LCG_CONSOLIDATION_CONCURRENCY`
            // itself; a batch overrides this with its once-per-request value.
            consolidation_concurrency: None,
        }
    }

    /// The result body for a completed ingest, plus the oversize telemetry (#407), which is the
    /// leader's alone — a joined request adds no extraction.
    pub(super) fn result_body(
        &self,
        state: &Arc<AppState>,
        result: &episode::AddEpisodeResult,
    ) -> Value {
        let mut body = json!({
            "success": true,
            "chunk_id": self.chunk_id,
            "superseded_episode_uuids": result.superseded_episode_uuids,
            "source_file": self.source_file,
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
            "edges_endpoint_duplicate_tie": result.edges_endpoint_duplicate_tie,
            "dedup_paths": result.dedup_paths,
        });
        // Issue #292: present only when a same-named episode written by another path was left
        // alone, so an unambiguous call's response is unchanged.
        if !result.left_alone_episode_uuids.is_empty() {
            body["left_alone_episode_uuids"] = json!(result.left_alone_episode_uuids);
        }
        if self.chunk_text_chars > self.threshold_chars {
            state.sink.emit(TelemetryEvent::ChunkTextOversized {
                ts_ms: now_ms(),
                chunk_id: self.chunk_id.clone(),
                source_file: self.source_file.clone(),
                chunk_text_chars: self.chunk_text_chars,
                threshold_chars: self.threshold_chars,
            });
        }
        body
    }
}
