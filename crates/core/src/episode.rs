use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};

use tokio_util::sync::CancellationToken;

use chrono::DateTime;

use crate::{
    app_state::{build_indices_once, load_db, AppState, OntologyDriftState},
    canonicalize::build_alias_map_directed,
    db::Db,
    dedup_adapter::{pair_from, DedupMode},
    dedup_judge::{DedupVerdict, DuplicatePair},
    embedder::EmbedRole,
    error::{is_missing_index_error, Error, MISSING_INDEX_USER_MSG},
    extractor::ExtractOptions,
    ontology::{normalize_entity_type, normalize_relation_type, Ontology, OntologyMode},
    ontology_sidecar,
    prompts::normalize_name,
    reprocess_relations::UNCLASSIFIED,
    types::{
        DroppedEdgeDetail, EntityRow, EpisodicRow, ExtractionOutcome, MentionsEdge, RelatesToEdge,
        SourceType, UnresolvedEndpoint,
    },
    wal_exec,
};

/// Per-chunk tally of Phase B entity-resolution outcomes by path (issue #650, ADR-0650). One
/// named field per path so later work (#652's LLM-confirmed / LLM-rejected paths) can extend the
/// struct without reshaping call sites. Each extracted entity increments exactly one of
/// `exact_name`, `embedding_merge`, `vetoed`, `adapter_rejected`, `llm_confirmed`, `llm_rejected`, `llm_unavailable`, or none (a plain insert with no
/// above-threshold candidate); `salvage_vetoed` counts off-list edge endpoints, not entities.
///
/// `short_name` (#958) is the exception to "one path per entity": a first-name mention resolved
/// to a full-name entity in the same episode never reaches Phase B, so it increments only
/// `short_name`. `short_name_ambiguous` counts short names *skipped* — they stay in the batch and
/// still resolve through one of the paths above.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct DedupPathCounts {
    /// Merged via the exact case-insensitive name match (no veto, no adapter).
    pub exact_name: usize,
    /// Merged on the embedding path without an LLM verdict: a candidate survived the identifier
    /// veto and either shared the incoming entity's normalized name or the (veto-only) adapter
    /// confirmed it.
    pub embedding_merge: usize,
    /// Above-threshold candidates existed but every one was discarded by the identifier-mismatch
    /// veto, so the entity was inserted. Counted once per incoming entity.
    pub vetoed: usize,
    /// A candidate survived the veto but a non-LLM (custom/legacy) dedup adapter said "not a
    /// duplicate", so the entity was inserted.
    pub adapter_rejected: usize,
    /// The LLM dedup check (#652) judged a surviving candidate a duplicate and it merged.
    pub llm_confirmed: usize,
    /// The LLM dedup check judged a surviving candidate distinct, so the entity was inserted.
    pub llm_rejected: usize,
    /// The LLM dedup check could not give a verdict (error, timeout, malformed or unattributable
    /// answer), so the entity was inserted.
    pub llm_unavailable: usize,
    /// Off-list edge endpoints whose above-threshold salvage candidates were all vetoed.
    pub salvage_vetoed: usize,
    /// Short-name mentions merged into the one same-type, same-episode entity whose name they
    /// are a whole-token prefix of (#958). Counted once per merged short-name entity.
    pub short_name: usize,
    /// Short-name entities left alone because two or more distinct longer names qualified, or
    /// the short name is shared with an entity of another type (#958). Counted once per entity.
    pub short_name_ambiguous: usize,
    /// Short-name mentions merged into the one same-type entity, mentioned by a live episode of
    /// the *same document*, whose name they are a strict whole-token prefix of (#973). A Phase B
    /// decision (not a pre-Phase-B rewrite): skips the veto, embedding and LLM steps and records
    /// no alias. Counted once per merged entity.
    pub short_name_document: usize,
    /// Resolved through exactly one entity's alias (#959): an alias recorded by a merge of
    /// entities, a `same_as` correction, or the host — or a name merged away into a live survivor
    /// (followed through `merged_into`). Skips the embedding, veto and LLM steps.
    pub alias: usize,
    /// The incoming name matched the alias of more than one entity of its kind, so nothing was
    /// merged and the entity was inserted (#959). Counted once per incoming entity.
    pub alias_ambiguous: usize,
    /// Entities Phase B classed as new that the write-lock re-check bound to the one live
    /// committed entity now holding their name or alias (#1005, ADR-1005): a concurrent ingest
    /// committed it after this chunk's lock-free resolution. An *overlay* on the paths above, not
    /// an exclusive one — the entity also counted whichever path classed it new (or none).
    pub commit_rebind: usize,
    /// Entities the commit-time re-check found several live committed holders for (#1005). Nothing
    /// is bound — the entity is inserted as before. An entity already counted in `alias_ambiguous`
    /// by Phase B is not counted again when only alias holders are involved.
    pub commit_rebind_ambiguous: usize,
}

/// Summing is defined here, once. The destructure has no `..`, so a counter added to
/// [`DedupPathCounts`] (for example `short_name_document`, #973) does not compile until it is
/// added below, and `knowledge_process_document` then reports it with no change to document
/// ingest (#976).
impl std::ops::AddAssign for DedupPathCounts {
    fn add_assign(&mut self, rhs: Self) {
        let DedupPathCounts {
            exact_name,
            embedding_merge,
            vetoed,
            adapter_rejected,
            llm_confirmed,
            llm_rejected,
            llm_unavailable,
            salvage_vetoed,
            short_name,
            short_name_ambiguous,
            short_name_document,
            alias,
            alias_ambiguous,
            commit_rebind,
            commit_rebind_ambiguous,
        } = rhs;
        self.exact_name += exact_name;
        self.embedding_merge += embedding_merge;
        self.vetoed += vetoed;
        self.adapter_rejected += adapter_rejected;
        self.llm_confirmed += llm_confirmed;
        self.llm_rejected += llm_rejected;
        self.llm_unavailable += llm_unavailable;
        self.salvage_vetoed += salvage_vetoed;
        self.short_name += short_name;
        self.short_name_ambiguous += short_name_ambiguous;
        self.short_name_document += short_name_document;
        self.alias += alias;
        self.alias_ambiguous += alias_ambiguous;
        self.commit_rebind += commit_rebind;
        self.commit_rebind_ambiguous += commit_rebind_ambiguous;
    }
}

/// The per-extraction counters `knowledge_process_chunk` reports, summable across the units of a
/// `knowledge_process_document` call (#976). Serializes flat, with the same field names as the
/// chunk result, so a host reads both modes with one mapping.
///
/// A new counter on [`AddEpisodeResult`] or [`DedupPathCounts`] is summed automatically: both
/// [`ExtractionCounters::from_result`] and the `AddAssign` impls destructure exhaustively, so
/// forgetting one is a compile error, and document ingest needs no edit. Non-counter fields
/// (`dropped_edges`, `episode_uuid`, the superseded/left-alone lists) are deliberately not
/// carried; `nodes_extracted` / `edges_extracted` are totalled by document ingest itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ExtractionCounters {
    pub edges_dropped_unresolvable: usize,
    pub edges_dropped_self_loop: usize,
    pub edges_reclassified_unclassified: usize,
    pub edges_swapped: usize,
    pub edges_signature_mismatch: usize,
    pub edges_literal_object: usize,
    pub edges_literal_repointed: usize,
    pub edges_literal_misattached: usize,
    pub edges_group_collapsed: usize,
    pub edges_group_flagged: usize,
    pub edges_suspected_misattachment: usize,
    pub entities_reclassified_unclassified: usize,
    pub entities_dropped_malformed: usize,
    pub entities_dropped_source_id: usize,
    pub edges_dropped_malformed: usize,
    pub edges_endpoint_duplicate_tie: usize,
    pub dedup_paths: DedupPathCounts,
}

impl ExtractionCounters {
    /// The counters of one extraction.
    pub fn from_result(result: &AddEpisodeResult) -> Self {
        let AddEpisodeResult {
            episode_uuid: _,
            nodes_extracted: _,
            edges_extracted: _,
            edges_dropped_unresolvable,
            edges_dropped_self_loop,
            dropped_edges: _,
            edges_reclassified_unclassified,
            edges_swapped,
            edges_signature_mismatch,
            edges_literal_object,
            edges_literal_repointed,
            edges_literal_misattached,
            edges_group_collapsed,
            edges_group_flagged,
            edges_suspected_misattachment,
            entities_reclassified_unclassified,
            entities_dropped_malformed,
            entities_dropped_source_id,
            edges_dropped_malformed,
            edges_endpoint_duplicate_tie,
            dedup_paths,
            superseded_episode_uuids: _,
            left_alone_episode_uuids: _,
        } = result;
        ExtractionCounters {
            edges_dropped_unresolvable: *edges_dropped_unresolvable,
            edges_dropped_self_loop: *edges_dropped_self_loop,
            edges_reclassified_unclassified: *edges_reclassified_unclassified,
            edges_swapped: *edges_swapped,
            edges_signature_mismatch: *edges_signature_mismatch,
            edges_literal_object: *edges_literal_object,
            edges_literal_repointed: *edges_literal_repointed,
            edges_literal_misattached: *edges_literal_misattached,
            edges_group_collapsed: *edges_group_collapsed,
            edges_group_flagged: *edges_group_flagged,
            edges_suspected_misattachment: *edges_suspected_misattachment,
            entities_reclassified_unclassified: *entities_reclassified_unclassified,
            entities_dropped_malformed: *entities_dropped_malformed,
            entities_dropped_source_id: *entities_dropped_source_id,
            edges_dropped_malformed: *edges_dropped_malformed,
            edges_endpoint_duplicate_tie: *edges_endpoint_duplicate_tie,
            dedup_paths: dedup_paths.clone(),
        }
    }
}

impl std::ops::AddAssign for ExtractionCounters {
    fn add_assign(&mut self, rhs: Self) {
        let ExtractionCounters {
            edges_dropped_unresolvable,
            edges_dropped_self_loop,
            edges_reclassified_unclassified,
            edges_swapped,
            edges_signature_mismatch,
            edges_literal_object,
            edges_literal_repointed,
            edges_literal_misattached,
            edges_group_collapsed,
            edges_group_flagged,
            edges_suspected_misattachment,
            entities_reclassified_unclassified,
            entities_dropped_malformed,
            entities_dropped_source_id,
            edges_dropped_malformed,
            edges_endpoint_duplicate_tie,
            dedup_paths,
        } = rhs;
        self.edges_dropped_unresolvable += edges_dropped_unresolvable;
        self.edges_dropped_self_loop += edges_dropped_self_loop;
        self.edges_reclassified_unclassified += edges_reclassified_unclassified;
        self.edges_swapped += edges_swapped;
        self.edges_signature_mismatch += edges_signature_mismatch;
        self.edges_literal_object += edges_literal_object;
        self.edges_literal_repointed += edges_literal_repointed;
        self.edges_literal_misattached += edges_literal_misattached;
        self.edges_group_collapsed += edges_group_collapsed;
        self.edges_group_flagged += edges_group_flagged;
        self.edges_suspected_misattachment += edges_suspected_misattachment;
        self.entities_reclassified_unclassified += entities_reclassified_unclassified;
        self.entities_dropped_malformed += entities_dropped_malformed;
        self.entities_dropped_source_id += entities_dropped_source_id;
        self.edges_dropped_malformed += edges_dropped_malformed;
        self.edges_endpoint_duplicate_tie += edges_endpoint_duplicate_tie;
        self.dedup_paths += dedup_paths;
    }
}

#[derive(Debug)]
pub struct AddEpisodeResult {
    pub episode_uuid: String,
    pub nodes_extracted: usize,
    pub edges_extracted: usize,
    /// Edges whose endpoint(s) could not be resolved against either this batch's entities or
    /// the persisted graph, and were dropped at Phase C commit time (issue #281 FR-004/FR-005).
    pub edges_dropped_unresolvable: usize,
    /// Edges stored on an endpoint that the persisted graph holds more than once under one kind
    /// (same group, kind and case-insensitive name — a race duplicate, or one that predates the
    /// commit-time re-check): Phase C picks the earliest `ingested_at`, then the lowest `uuid`,
    /// instead of dropping the edge (issue #1005, ADR-1005). Counted once per stored edge with at
    /// least one such endpoint. A name held under more than one *kind* is still ambiguous and
    /// dropped (#414), and is not counted here.
    pub edges_endpoint_duplicate_tie: usize,
    /// Edges whose two differently named endpoints resolved to the same entity UUID at Phase C
    /// commit time (dedup merges or salvage collapsing them onto one entity), dropped rather than
    /// inserted as a self-loop (issue #666). Distinct from the name-level self-reference filter
    /// (never counted) and from `edges_dropped_unresolvable`; carries no `dropped_edges` entry.
    /// Under an ontology an edge with *identical* endpoint names is instead the sanctioned
    /// literal-object form and is stored (`edges_literal_object`, #823).
    pub edges_dropped_self_loop: usize,
    /// Per-edge detail behind `edges_dropped_unresolvable` above — one entry per edge counted
    /// there, in extraction order, carrying the edge's extracted content and which endpoint(s)
    /// failed to resolve (issue #411 FR-001/FR-002/FR-003/FR-006). Always present, empty when
    /// nothing was dropped (FR-005).
    pub dropped_edges: Vec<DroppedEdgeDetail>,
    /// Strict-mode edges whose relation type was outside the ontology's vocabulary even after
    /// alias normalisation, reclassified to `UNCLASSIFIED` rather than dropped (issue #310
    /// FR-004/FR-005 — distinct from `edges_dropped_unresolvable`'s issue #281 FR-004/FR-005
    /// above). The original relation type is preserved in the stored edge's `attributes` field,
    /// not lost.
    pub edges_reclassified_unclassified: usize,
    /// Edges whose endpoints were swapped because they fit the relation's declared signature
    /// only when reversed (#816, ADR-0816). Inverse-alias swaps are not counted here.
    pub edges_swapped: usize,
    /// Edges stored unchanged but marked `signature_mismatch` because their endpoints fit the
    /// relation's declared signature in neither direction (#816). Never dropped.
    pub edges_signature_mismatch: usize,
    /// Edges stored as a self-loop on one entity because, under an ontology, the model emitted a
    /// literal-valued fact about that entity with `source_name == target_name` — the sanctioned
    /// literal-object form (#823, ADR-0823). Each carries `attributes.literal_object = true`.
    /// Admission is by name equality alone (the fact is not checked for a value, since role and
    /// title facts carry none), so this is an upper bound on genuine literal-valued facts.
    /// Always 0 with no ontology, where such a self-reference is still dropped.
    pub edges_literal_object: usize,
    /// Literal-object self-loops re-pointed at the one other entity their fact names (#950,
    /// ADR-0950). Stored as ordinary two-entity edges with `attributes.repointed_from_literal =
    /// true` and no `literal_object` marker, so not counted in `edges_literal_object`.
    pub edges_literal_repointed: usize,
    /// Literal-object self-loops kept but flagged `attributes.suspected_misattachment = true`
    /// (#950): their fact names several other entities, or their relation has
    /// `literal_object: false` and no `literal_target` to divert to. A subset of
    /// `edges_literal_object`; not counted in `edges_suspected_misattachment`.
    pub edges_literal_misattached: usize,
    /// Edges of a group clique dropped at commit (#957, ADR-0957): an episode's edges sharing one
    /// relation type and normalised fact text whose endpoints cover every pair of at least three
    /// participants, where every participant also has an edge from the same episode to an entity
    /// outside the participant set (the topic or the meeting). Not stored, so not in
    /// `edges_extracted`; carries no `dropped_edges` entry. Ontology mode only.
    pub edges_group_collapsed: usize,
    /// Edges of a group clique stored with `attributes.group_statement = true` because at least one
    /// participant had no edge to an entity outside the participant set (#957). Nothing is dropped
    /// without a fallback. Counted in `edges_extracted`.
    pub edges_group_flagged: usize,
    /// Edges between two different entities stored unchanged but marked
    /// `attributes.suspected_misattachment = true` because their fact states a literal value
    /// (a digit or currency symbol) yet does not name both endpoints (#823 FR-007, ADR-0823).
    /// Counted in every mode; never dropped. A text heuristic, so false positives are expected.
    pub edges_suspected_misattachment: usize,
    /// Strict-mode entities whose type was outside the ontology's declared vocabulary after
    /// normalisation, reclassified to `Unclassified` rather than dropped (issue #312 FR-004).
    /// The original entity type is preserved in the stored entity's `attributes` field, not
    /// lost.
    pub entities_reclassified_unclassified: usize,
    /// Entities dropped for failing required-field validation — either at parse time (the
    /// extractor's per-item salvage, which since #347 rejects a missing `name` *and* a blank or
    /// whitespace-only `name`) or by the empty-name `retain` below, in `add_episode`
    /// (defense-in-depth for `Extractor` implementors that bypass parse-time salvage, e.g.
    /// `ConfigurableExtractor`, `MockExtractor`). An item is only ever removed by one of the two
    /// layers, never both, so they feed this one counter disjointly —
    /// missing/`null`/empty-string/whitespace-only `name` all still produce a single observable
    /// outcome (#342 FR-003, FR-007; #347 FR-004).
    pub entities_dropped_malformed: usize,
    /// Extracted entities dropped because their name was the episode's own source ID, or a cited
    /// note ID (verbatim an all-lowercase, ID-shaped `[[wikilink]]` target in the episode body that
    /// names a note already ingested in the same group, e.g. `project-quill-core-1`), together with
    /// the edges touching them (issue #824, ADR-0824). One counter covers both rules. Counts
    /// entities only; the discarded edges are not counted in `edges_dropped_unresolvable`. The
    /// own-ID rule needs a `doc_id` (or, on the chunk path, a chunk id / source file), but the
    /// citation rule reads the body on every path, so this can be non-zero for a free-form episode
    /// with no `doc_id` whose body cites an ingested note.
    pub entities_dropped_source_id: usize,
    /// Edges dropped for failing required-field validation during extraction-response parsing —
    /// a missing `source_name`/`target_name`/`fact` (#342), or, since #347, a `source_name`,
    /// `target_name`, or `fact` that deserializes fine but is blank or whitespace-only (#347
    /// FR-001/FR-002). A blank endpoint name is counted here rather than in
    /// `edges_dropped_unresolvable` because it can never resolve in any graph, at any time — it
    /// is an invalid item, not an unresolved reference, and a parse-time-rejected edge never
    /// reaches the Phase C resolution code that populates `edges_dropped_unresolvable` anyway.
    /// An edge with multiple blank fields is counted once, not once per field.
    pub edges_dropped_malformed: usize,
    /// Phase B resolution outcomes by path for this chunk (issue #650).
    pub dedup_paths: DedupPathCounts,
    /// UUIDs of earlier episodes of the same chunk this ingest superseded (issue #705, FR-003).
    /// Always empty under [`SupersedePolicy::None`].
    pub superseded_episode_uuids: Vec<String>,
    /// Live same-named episodes of the chunk that a [`SupersedePolicy::ReviseChunk`] ingest left
    /// alone because it cannot attribute them to its own prior writes (issue #292, ADR-0292).
    /// Always empty under [`SupersedePolicy::None`].
    pub left_alone_episode_uuids: Vec<String>,
}

/// Applies the short-name merge plan (#958) to one episode's extraction: folds each merged short
/// entity's summary into its target, rewrites edge endpoints naming it to the target's name,
/// drops edges the rewrite collapsed into a self-reference (they related two mentions of one
/// entity), and removes the short entities.
///
/// Records no alias for the merged short form (#972): aliases match group-wide and persist past
/// the episode that justified them, and a first name is too weak an identifier for that.
///
/// Returns the normalized names the plan flagged ambiguous. They stay in the batch, and the
/// document scope (#973) must not second-guess a refusal the within-episode rule already made —
/// nor count the same entity in `short_name_ambiguous` twice.
fn apply_short_name_resolution(
    extraction: &mut crate::types::ExtractionResult,
    onto: &Ontology,
    counts: &mut DedupPathCounts,
) -> std::collections::HashSet<String> {
    let entities: Vec<(String, String)> = extraction
        .entities
        .iter()
        .map(|e| (normalize_entity_type(&e.entity_type), e.name.clone()))
        .collect();
    let plan = crate::short_name::plan_short_name_merges(&entities, |t| {
        onto.short_name_resolution_enabled(t)
    });
    counts.short_name_ambiguous += plan.ambiguous.len();
    let ambiguous_names: std::collections::HashSet<String> = plan
        .ambiguous
        .iter()
        .map(|&i| normalize_name(&extraction.entities[i].name))
        .collect();
    for &i in &plan.ambiguous {
        eprintln!(
            "liminis-context-graph: short-name resolution: '{}' is ambiguous, not merged",
            extraction.entities[i].name
        );
    }
    if plan.merges.is_empty() {
        return ambiguous_names;
    }
    counts.short_name += plan.merges.len();

    for &(short_idx, target_idx) in &plan.merges {
        let short_name = extraction.entities[short_idx].name.clone();
        let short_summary = extraction.entities[short_idx].summary.trim().to_string();
        let target_name = extraction.entities[target_idx].name.clone();
        eprintln!("liminis-context-graph: short-name resolution: '{short_name}' → '{target_name}'");

        // Fold the short mention's summary in only when it adds something.
        let target = &mut extraction.entities[target_idx];
        if !short_summary.is_empty()
            && !target
                .summary
                .to_lowercase()
                .contains(&short_summary.to_lowercase())
        {
            if !target.summary.trim().is_empty() {
                target.summary.push(' ');
            }
            target.summary.push_str(&short_summary);
        }

        // Edges carry names only: point every endpoint that resolved to the short entity at the
        // target instead. An edge that *became* a self-reference was a relation between two
        // mentions of one entity — drop it. One that was already a name-level self-reference
        // (a literal-object self-loop, #823) keeps its shape.
        let short_key = normalize_name(&short_name);
        let target_key = normalize_name(&target_name);
        extraction.edges.retain_mut(|edge| {
            let src = normalize_name(&edge.source_name);
            let tgt = normalize_name(&edge.target_name);
            let was_self_ref = src == tgt;
            if src == short_key {
                edge.source_name = target_name.clone();
            }
            if tgt == short_key {
                edge.target_name = target_name.clone();
            }
            let now_src = if src == short_key { &target_key } else { &src };
            let now_tgt = if tgt == short_key { &target_key } else { &tgt };
            if !was_self_ref && now_src == now_tgt {
                eprintln!(
                    "liminis-context-graph: short-name resolution: dropping edge between two mentions of '{target_name}'"
                );
                return false;
            }
            true
        });
    }

    let merged: std::collections::HashSet<usize> = plan.merges.iter().map(|&(s, _)| s).collect();
    let mut idx = 0;
    extraction.entities.retain(|_| {
        let keep = !merged.contains(&idx);
        idx += 1;
        keep
    });
    ambiguous_names
}

/// Whether an ingest needs the origin guards at all: only a `doc_id` (FR-013) or a non-
/// corroborating chunk (FR-012) can be refused, so a plain primary ingest pays no extra query.
fn guard_needed(origin: crate::origin::Origin, doc_id: Option<&str>, chunk_guard: bool) -> bool {
    doc_id.is_some() || (chunk_guard && !origin.is_corroborating())
}

/// The origin refusals of an ingest (FR-012, FR-013). Pure reads: returns `Err` before the caller
/// has written anything.
pub(crate) fn check_origin_guards(
    conn: &crate::db::Conn<'_>,
    name: &str,
    group_id: &str,
    origin: crate::origin::Origin,
    doc_id: Option<&str>,
    chunk_guard: bool,
) -> Result<(), Error> {
    if let Some(doc) = doc_id {
        let existing = conn.origins_for_doc(group_id, doc)?;
        if let Some(other) = existing.iter().find(|o| **o != origin) {
            return Err(crate::origin::conflict(format!(
                "doc_id {doc:?} already has origin {:?}; a submission with origin {:?} is refused \
                 (one document has one origin)",
                other.as_str(),
                origin.as_str()
            )));
        }
    }
    if chunk_guard && !origin.is_corroborating() {
        let now = crate::db::ingested_at_or_now("");
        // Only rows a revise would supersede count (issue #292): a foreign same-named episode is
        // left alone by the revise, so it must not cause a refusal either.
        let live = conn.live_revisable_origins_for_chunk(name, group_id, &now)?;
        if live.iter().any(|o| o.is_corroborating()) {
            return Err(crate::origin::conflict(format!(
                "chunk {name:?} has a live primary or external episode; a {:?} submission would \
                 revise it and is refused",
                origin.as_str()
            )));
        }
    }
    Ok(())
}

/// Whether an ingest ends belief in earlier episodes of the same chunk (issue #705, FR-003).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SupersedePolicy {
    /// Pure append: nothing is superseded. `knowledge_add_episode` (whose `name` is free-form)
    /// and every pre-#705 caller.
    #[default]
    None,
    /// The episode `name` is a chunk id: once this ingest has fully succeeded, supersede the
    /// chunk's other live episodes **in this group**, except those in `keep` (the earlier units
    /// of the same multi-unit revision).
    ReviseChunk { keep: Vec<String> },
}

/// Which write path an ingest is, stamped on `Episodic.write_path` (issue #292, ADR-0292).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WritePath {
    /// Every path except `knowledge_process_chunk`: `knowledge_add_episode`, the library
    /// `add_episode`, the eval runner.
    #[default]
    Episode,
    /// `knowledge_process_chunk`.
    Chunk,
    /// `knowledge_process_document` (issue #785). Not chunk-eligible, so a chunk-mode revise by
    /// name leaves these rows alone (ADR-0292 §2).
    Document,
}

impl WritePath {
    pub fn as_str(self) -> &'static str {
        match self {
            WritePath::Episode => crate::types::WRITE_PATH_EPISODE,
            WritePath::Chunk => crate::types::WRITE_PATH_CHUNK,
            WritePath::Document => crate::types::WRITE_PATH_DOCUMENT,
        }
    }
}

/// The document-mode stamp of one extraction unit (issue #785, ADR-0785): written on the episode
/// row, pending until the revision's commit step sets `revision_committed_at`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocumentEpisode {
    pub revision_id: String,
    pub byte_start: i64,
    pub byte_end: i64,
    pub heading_path: Vec<String>,
    /// The logical chunk's hash (shared by all its units).
    pub chunk_hash: String,
    /// The rendered `<DOCUMENT_CONTEXT>` block handed to the extractor (FR-011).
    pub context: String,
    /// [`crate::document::adopt::base_fingerprint`] of this unit's graph-independent inputs
    /// (issue #998). Completed with the ontology and extractor in force at extraction time and
    /// stored as `Episodic.extraction_fingerprint`. Empty stores no fingerprint.
    pub fingerprint_base: String,
}

/// Optional behaviours of [`add_episode_with_opts`]; `add_episode` uses the default.
#[derive(Debug, Clone, Default)]
pub struct EpisodeOpts {
    pub supersede: SupersedePolicy,
    /// Stable identity of the logical document the episode came from (issue #707). `None` leaves
    /// the episode outside document supersession.
    pub doc_id: Option<String>,
    /// Caller-declared origin (issue #752, ADR-0752). `None` is `primary`.
    pub origin: Option<crate::origin::Origin>,
    /// Treat `name` as a chunk id for the origin guard (FR-012): a `derived`/`answer` ingest whose
    /// chunk has a live `primary`/`external` episode is refused whatever `supersede` says. Set by
    /// `knowledge_process_chunk`, whose `name` is a chunk id; `knowledge_add_episode`'s is free-form.
    pub guard_chunk_collision: bool,
    /// Provenance stamp for the episode (issue #292). Defaults to [`WritePath::Episode`], so only
    /// `knowledge_process_chunk` opts in to `Chunk`.
    pub write_path: WritePath,
    /// Document-mode stamp (issue #785). `None` on every other path, which leaves the episode's
    /// revision columns NULL and its extraction prompt free of any document context.
    pub document: Option<DocumentEpisode>,
    /// Source identity (issue #853, ADR-0853): the source file the episode's `name` is a chunk of.
    /// When set, the episode is stamped with `source_file` and with `chunk_id = name`, so
    /// `source_description == source_file + ":" + chunk_id` holds by construction. Set only by
    /// `knowledge_process_chunk` and document ingest; `None` leaves the episode a legacy row.
    pub source_file: Option<String>,
    /// Per-request cancellation token (issue #861, ADR-0861). `None` falls back to the
    /// process-wide shutdown token `state.cancel_token`. The connection layer hands each
    /// cooperative request a child of that token, so shutdown still cascades while a client
    /// disconnect cancels only this request. Checked at every pre-commit cancellation point;
    /// never inside or after the Phase C write-lock acquisition.
    pub cancel: Option<CancellationToken>,
    /// Phase-progress sink for `knowledge_process_chunk` (issue #861): receives
    /// `{"type":"progress","phase":"embed"|"extract"|"commit"}` frames. `None` emits nothing.
    /// Send failures (a closed receiver) are ignored — a dead client is the cancel token's
    /// business, not an ingest error.
    pub progress: Option<tokio::sync::mpsc::UnboundedSender<serde_json::Value>>,
    /// Records the last phase reached (issue #914, ADR-0914) so a `deadline_exceeded` error can
    /// name it: `embed`, `extract`, then `awaiting_write_lock`. Never read after the write lock is
    /// held — a started commit is not interrupted.
    pub phase: Option<crate::deadline::PhaseCell>,
    /// Episodes of `doc_id` that the same revision will supersede or retire at its commit step
    /// (issue #973, ADR-0973): the previous episodes of every changed chunk, of every removed
    /// chunk, and any stale or mode-transition episodes. They are still `superseded_at IS NULL`
    /// while the revision's units extract, so document-scoped short-name resolution must exclude
    /// them from its candidates or it would resolve a first name against content the revision is
    /// replacing. Empty everywhere but document ingest.
    pub retiring_episode_uuids: Vec<String>,
}

/// Counts a cancellation in `cancelled_chunks` only when it was caused by process shutdown, so a
/// client-disconnect cancel (issue #861) does not inflate the shutdown "stopped" telemetry.
pub(crate) fn note_cancelled(state: &AppState) {
    if state.cancel_token.is_cancelled() {
        state.cancelled_chunks.fetch_add(1, Ordering::Relaxed);
    }
}

/// Records `phase` in the request's phase cell and emits its progress frame.
fn enter_phase(
    cell: &Option<crate::deadline::PhaseCell>,
    tx: &Option<tokio::sync::mpsc::UnboundedSender<serde_json::Value>>,
    phase: &'static str,
) {
    if let Some(cell) = cell {
        cell.set(phase);
    }
    emit_phase(tx, phase);
}

fn emit_phase(tx: &Option<tokio::sync::mpsc::UnboundedSender<serde_json::Value>>, phase: &str) {
    if let Some(tx) = tx {
        let _ = tx.send(serde_json::json!({"type": "progress", "phase": phase}));
    }
}

/// Phase C's result: `(edges_inserted, edges_dropped_unresolvable,
/// edges_reclassified_unclassified, dropped_edges, edges_dropped_self_loop,
/// superseded_episode_uuids, left_alone_episode_uuids, edges_swapped,
/// edges_signature_mismatch, edges_literal_object, edges_suspected_misattachment,
/// edges_literal_repointed, edges_literal_misattached, edges_group_collapsed,
/// edges_group_flagged, commit_rebind, commit_rebind_ambiguous,
/// edges_endpoint_duplicate_tie)`.
type PhaseCOutcome = (
    usize,
    usize,
    usize,
    Vec<DroppedEdgeDetail>,
    usize,
    Vec<String>,
    Vec<String>,
    usize,
    usize,
    usize,
    usize,
    usize,
    usize,
    usize,
    usize,
    usize,
    usize,
    usize,
);

/// Counts a write in flight until dropped, so `rebuild_from_wal` can gate on it.
pub struct ActiveWriteGuard(Arc<std::sync::atomic::AtomicUsize>);

/// Registers a write in flight for as long as the returned guard lives (issue #1006: the ordered
/// batch holds one across the whole run, between the guards of its individual commits).
pub fn active_write_guard(state: &AppState) -> ActiveWriteGuard {
    state.active_writes.fetch_add(1, Ordering::Relaxed);
    ActiveWriteGuard(Arc::clone(&state.active_writes))
}

impl Drop for ActiveWriteGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

const DEDUP_THRESHOLD: f32 = 0.85;
/// Entity-side counterpart of `reprocess_relations::UNCLASSIFIED`, matching entity-type
/// (PascalCase) rather than relation-type (SCREAMING_SNAKE_CASE) casing conventions. Has
/// exactly one call site today; promote to a shared export if a future entity-side
/// canonicalize pass needs it (see ADR-0312).
const ENTITY_UNCLASSIFIED: &str = "Unclassified";

static HYBRID_THRESHOLD: OnceLock<usize> = OnceLock::new();

fn hybrid_threshold() -> usize {
    *HYBRID_THRESHOLD.get_or_init(|| {
        std::env::var("LIMINIS_DEDUP_HYBRID_THRESHOLD")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1_000)
    })
}

enum DedupDecision {
    Merge {
        existing_uuid: String,
        /// The summary this merge leaves the entity with (consolidated or fallback, always
        /// within `MERGED_SUMMARY_CAP`) — issue #651.
        merged_summary: String,
        /// `Some` only on the *last* merge into a uuid within a chunk whose final summary differs
        /// from the stored one: Phase C then writes `summary` and `summary_embedding` in a single
        /// `SET`. `None` means "nothing to write" (summary unchanged, or superseded by a later
        /// merge into the same uuid in this chunk).
        summary_embedding: Option<Vec<f32>>,
    },
    Insert {
        // Boxed: `EntityRow` grew past clippy::large_enum_variant's threshold once
        // `summary_embedding` (issue #470) was added, and `Merge`'s variant is much smaller.
        row: Box<EntityRow>,
    },
}

/// Produces the summary a merge leaves behind (issue #651): `Ok(None)` when the stored summary
/// stays as it is (empty or already-contained incoming), otherwise the new bounded summary.
///
/// Runs in Phase B — lock-free and cancellable, exactly like `dedup.is_duplicate`. The extractor
/// is consulted only when both sides carry text and the incoming one adds information. Any
/// failure — `Unconfigured` (silent), a transport/parse error, an empty reply — degrades to the
/// deterministic `fallback_merge`; a failed consolidation never fails the chunk.
async fn merged_summary_for(
    state: &AppState,
    cancel: &CancellationToken,
    entity_name: &str,
    current: &str,
    incoming: &str,
) -> Result<Option<String>, Error> {
    use crate::summary_merge::{
        decide_consolidation, fallback_merge, finalize_consolidation, ConsolidationPlan,
    };
    let merged = match decide_consolidation(current, incoming) {
        ConsolidationPlan::Keep => return Ok(None),
        ConsolidationPlan::UseIncoming(s) => s,
        ConsolidationPlan::Consolidate => {
            let reply = tokio::select! {
                r = state.extractor.consolidate_summary(entity_name, current, incoming) => r,
                _ = cancel.cancelled() => {
                    note_cancelled(state);
                    return Err(Error::Cancelled);
                }
            };
            match reply {
                Ok(text) => finalize_consolidation(&text)
                    .unwrap_or_else(|| fallback_merge(current, incoming)),
                Err(Error::Config(_)) => fallback_merge(current, incoming),
                Err(e) => {
                    eprintln!(
                        "liminis-context-graph: summary consolidation failed for '{entity_name}', \
                         using bounded fallback: {e}"
                    );
                    fallback_merge(current, incoming)
                }
            }
        }
    };
    Ok((merged != current).then_some(merged))
}

/// Resolves one merge decision in Phase B: advances the per-uuid running summary through
/// [`merged_summary_for`] and returns the `Merge` decision with no embedding yet (the post-loop
/// batch attaches it to the latest merge per uuid). Records `decision_idx` as that uuid's latest.
async fn merge_into(
    state: &AppState,
    cancel: &CancellationToken,
    merge_state: &mut std::collections::HashMap<String, (String, String, usize)>,
    decision_idx: usize,
    existing: &EntityRow,
    incoming: &str,
) -> Result<DedupDecision, Error> {
    let entry = merge_state.entry(existing.uuid.clone()).or_insert_with(|| {
        (
            existing.summary.clone(),
            existing.summary.clone(),
            decision_idx,
        )
    });
    if let Some(next) =
        merged_summary_for(state, cancel, &existing.name, &entry.1, incoming).await?
    {
        entry.1 = next;
    }
    // Pass 2 of Phase B (#652) merges judged candidates after the pass-1 ones, so decision
    // indices arrive out of order; the *highest* index is the last Phase C write for this uuid.
    entry.2 = entry.2.max(decision_idx);
    Ok(DedupDecision::Merge {
        existing_uuid: existing.uuid.clone(),
        merged_summary: entry.1.clone(),
        summary_embedding: None,
    })
}

/// Phase C's commit-time re-resolution of new entities (issue #1005, ADR-1005). Runs under the
/// write lock, before the first insert of this episode, and rewrites every `Insert` whose name or
/// alias a committed entity now holds into the ordinary `Merge` decision — so MENTIONS, edge
/// endpoints, literal re-pointing, provenance and the WAL all follow with no further edits.
///
/// Reads committed state only (never this episode's own inserts), so two same-name entities in
/// one extraction behave exactly as before and a sequential run never finds a new match. No LLM
/// or embedder call runs here (ADR-0543): the summary is written only when the incoming text is
/// used verbatim with its Phase A embedding, otherwise the episode just links to the entity.
///
/// Returns `(commit_rebind, commit_rebind_ambiguous)`. `alias_ambiguous_at_b[i]` marks entities
/// Phase B already counted as `alias_ambiguous`; alias-only ambiguity is not counted again.
#[allow(clippy::too_many_arguments)]
fn apply_commit_rebind(
    conn: &crate::db::Conn,
    group_id: &str,
    entities: &[crate::types::ExtractedEntity],
    kinds: &[String],
    summary_embeddings: &[Vec<f32>],
    alias_ambiguous_at_b: &[bool],
    origin: crate::origin::Origin,
    decisions: &mut [DedupDecision],
) -> Result<(usize, usize), Error> {
    use crate::commit_rebind::{
        rebind_summary_write, recheck_inserts, InsertCandidate, RebindOutcome,
    };
    let candidates: Vec<InsertCandidate<'_>> = decisions
        .iter()
        .enumerate()
        .filter(|(_, d)| matches!(d, DedupDecision::Insert { .. }))
        .map(|(i, _)| InsertCandidate {
            index: i,
            name: entities[i].name.trim(),
            kind: kinds[i].as_str(),
        })
        .collect();
    if candidates.is_empty() {
        return Ok((0, 0));
    }
    let outcomes = recheck_inserts(conn, group_id, &candidates)?;

    // Origin guard (#752), as in Phase B: a derived/answer episode may link to an entity with a
    // live primary mention but may not rewrite its summary.
    let protected: std::collections::HashSet<String> = if origin.is_corroborating() {
        std::collections::HashSet::new()
    } else {
        let mut targets: Vec<String> = outcomes
            .iter()
            .filter_map(|o| match o {
                RebindOutcome::Rebind(row) => Some(row.uuid.clone()),
                _ => None,
            })
            .collect();
        targets.sort();
        targets.dedup();
        if targets.is_empty() {
            std::collections::HashSet::new()
        } else {
            conn.entities_with_corroborating_mention(
                &targets,
                chrono::Utc::now().timestamp_micros(),
            )?
        }
    };

    // Only one write per uuid: a Phase B merge into the same entity, or an earlier rebind, already
    // owns its summary; the rest link only (the last-write-wins hazard `merge_state` guards, #651).
    let mut written: std::collections::HashSet<String> = decisions
        .iter()
        .filter_map(|d| match d {
            DedupDecision::Merge { existing_uuid, .. } => Some(existing_uuid.clone()),
            DedupDecision::Insert { .. } => None,
        })
        .collect();
    let (mut rebound, mut ambiguous) = (0usize, 0usize);
    for (cand, outcome) in candidates.iter().zip(outcomes) {
        let i = cand.index;
        match outcome {
            RebindOutcome::None => {}
            RebindOutcome::Ambiguous { alias_only } => {
                if !(alias_only && alias_ambiguous_at_b[i]) {
                    ambiguous += 1;
                }
            }
            RebindOutcome::Rebind(row) => {
                let write = if protected.contains(&row.uuid) || written.contains(&row.uuid) {
                    None
                } else {
                    rebind_summary_write(&row.summary, &entities[i].summary, &summary_embeddings[i])
                };
                let (merged_summary, summary_embedding) = match write {
                    Some((summary, emb)) => {
                        written.insert(row.uuid.clone());
                        (summary, Some(emb))
                    }
                    None => (row.summary.clone(), None),
                };
                decisions[i] = DedupDecision::Merge {
                    existing_uuid: row.uuid,
                    merged_summary,
                    summary_embedding,
                };
                rebound += 1;
            }
        }
    }
    Ok((rebound, ambiguous))
}

/// Outcome of resolving one edge endpoint name in Phase C (issue #616). `Ambiguous` means the
/// name maps to entities of more than one kind; the edge is dropped rather than guessed at.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EndpointResolution {
    Found(String),
    Missing,
    Ambiguous,
}

impl EndpointResolution {
    fn into_uuid(self) -> Option<String> {
        match self {
            EndpointResolution::Found(u) => Some(u),
            _ => None,
        }
    }
}

/// Looks an edge endpoint name up in the persisted graph (issue #666: shared by the pre-lock
/// exact-match probe that precedes salvage and by Phase C's authoritative re-resolution, so the
/// two cannot drift on eligibility). Same group, case-insensitive; with only the default kind it
/// is the pre-#616 scan-fallback lookup, otherwise the multi-kind lookup where hits under more
/// than one *kind* are `Ambiguous` (issue #616).
///
/// The bool is true when the single resolved kind holds the name in several live entities and
/// the earliest-ingested one was picked (#1005, [`pick_same_kind_holder`]); it is never true for
/// `Missing` or `Ambiguous`.
fn resolve_stored_endpoint(
    conn: &crate::db::Conn<'_>,
    raw_name: &str,
    group_id: &str,
    endpoint_kinds: &[String],
) -> Result<(EndpointResolution, bool), Error> {
    let mut hits = if endpoint_kinds.len() == 1 {
        // No identity-bearing kinds in this group: exactly the pre-#616 lookup.
        conn.get_entity_by_name_ci_with_scan_fallback(
            raw_name,
            group_id,
            crate::types::DEFAULT_KIND,
        )?
        .into_iter()
        .collect()
    } else {
        // Default kind plus the group's identity-bearing kinds (issue #616). Each kind yields at
        // most one hit, so more than one hit means more than one kind — never picked between.
        conn.resolve_entities_by_name_in_kinds(raw_name, group_id, endpoint_kinds)?
    };
    Ok(match hits.len() {
        0 => (EndpointResolution::Missing, false),
        1 => {
            let (row, tied) = pick_same_kind_holder(conn, raw_name, group_id, hits.remove(0))?;
            (EndpointResolution::Found(row.uuid), tied)
        }
        _ => (EndpointResolution::Ambiguous, false),
    })
}

/// Tie-break among same-kind duplicates of an endpoint name (issue #1005, ADR-1005). The probe
/// that produced `hit` returns one row per kind, so a name held twice under one kind used to
/// resolve to whichever row sorted first by `created_at` — the extractor's reference time, not
/// the commit order. Same group, same kind and the same case-insensitive name are one entity by
/// our own exact-match rule (a race duplicate, or one that predates the commit-time re-check), so
/// the edge goes on the earliest `ingested_at`, then the lowest `uuid`, deterministically; a row
/// without an `ingested_at` sorts last. `Merged` tombstones are not holders. With fewer than two
/// live holders the probe's `hit` stands unchanged. One indexed lookup, only for a name that hit.
fn pick_same_kind_holder(
    conn: &crate::db::Conn<'_>,
    raw_name: &str,
    group_id: &str,
    hit: EntityRow,
) -> Result<(EntityRow, bool), Error> {
    let key = crate::db::compute_lookup_key(group_id, &hit.kind, raw_name);
    let wanted = raw_name.trim().to_lowercase();
    let mut holders: Vec<EntityRow> = conn
        .entities_by_lookup_keys(std::slice::from_ref(&key))?
        .into_iter()
        .filter(|r| {
            r.group_id == group_id
                && r.kind == hit.kind
                && r.name.trim().to_lowercase() == wanted
                && !r.labels.iter().any(|l| l == "Merged")
        })
        .collect();
    if holders.len() < 2 {
        return Ok((hit, false));
    }
    // `entities_by_lookup_keys` is already ordered `ingested_at, uuid` at full precision (the row's
    // string is only second-precise), so a stable sort on "has no ingested_at" alone keeps that
    // order and moves legacy rows without one last.
    holders.sort_by_key(|r| r.ingested_at.is_empty());
    Ok((holders.remove(0), true))
}

/// Result of Phase B's per-entity resolution attempt.
/// Name-matched entities skip the async dedup-adapter check entirely.
enum PhaseBResult {
    /// Exact case-insensitive name match found in the persisted graph.
    NameMatch { existing: EntityRow },
    /// No live primary-name match, but exactly one entity of the kind holds the name as an alias
    /// — or the name belongs to a `Merged` tombstone, redirected to its live survivor (#959).
    AliasMatch { existing: EntityRow },
    /// Several entities of the kind hold the name as an alias: nothing merges (#959).
    AliasAmbiguous,
    /// The name is a strict whole-token prefix of exactly one same-type entity mentioned by a
    /// live episode of the same document (#973, ADR-0973). Resolved like an exact-name match, but
    /// records no alias.
    ShortNameDocumentMatch { existing: EntityRow },
    /// No name match; embedding-based candidate (may be None if no similar entity exists).
    /// `vetoed` is the number of above-threshold candidates the identifier-mismatch veto
    /// discarded (issue #650).
    EmbeddingCandidate {
        candidate: Option<EntityRow>,
        vetoed: usize,
    },
}

/// `(kind, alias_key)` → live entities of that kind holding the alias (#959).
pub(crate) type AliasIndex = std::collections::HashMap<(String, String), Vec<EntityRow>>;

/// Indexes alias-bearing entities by `(kind, alias_key)`, dropping `Merged` tombstones (FR-013)
/// and counting an entity once per key however its aliases are spelled.
pub(crate) fn build_alias_index(rows: Vec<EntityRow>) -> AliasIndex {
    let mut index: AliasIndex = std::collections::HashMap::new();
    for row in rows {
        if row.labels.iter().any(|l| l == "Merged") {
            continue;
        }
        let mut keys: Vec<String> = row
            .aliases
            .iter()
            .map(|a| crate::aliases::alias_key(a))
            .filter(|k| !k.is_empty())
            .collect();
        keys.sort();
        keys.dedup();
        for key in keys {
            index
                .entry((row.kind.clone(), key))
                .or_default()
                .push(row.clone());
        }
    }
    index
}

/// Validates and returns a timestamp string from LLM output.
///
/// Returns `None` for empty strings or values that cannot be parsed as RFC 3339,
/// so invalid LLM output does not reach the DB's `timestamp()` call.
fn validate_llm_timestamp(s: Option<String>) -> Option<String> {
    let s = s?;
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    if DateTime::parse_from_rfc3339(trimmed).is_ok() {
        Some(trimmed.to_string())
    } else {
        eprintln!(
            "liminis-context-graph: dropping invalid LLM timestamp: {:?}",
            trimmed
        );
        None
    }
}

/// What document-scoped short-name resolution (#973) needs from one episode: the document, the
/// episodes its revision is retiring, and — per extracted entity — the normalized type to resolve
/// within, or `None` when the entity is not eligible.
struct DocScope {
    doc_id: String,
    retiring: std::collections::HashSet<String>,
    entity_types: Vec<Option<String>>,
}

/// Decides whether an episode needs the document scope at all. `None` — and so no candidate
/// query — unless the episode has a `doc_id`, the ontology has a short-name type, and at least
/// one entity is eligible: its type opted in and the within-episode rule did not already refuse
/// it (`within_episode_ambiguous`, normalized names).
fn doc_scope_for(
    doc_id: Option<&str>,
    retiring: &[String],
    onto: Option<&Ontology>,
    entities: &[crate::types::ExtractedEntity],
    within_episode_ambiguous: &std::collections::HashSet<String>,
) -> Option<DocScope> {
    let doc_id = doc_id?;
    let onto = onto.filter(|o| o.any_short_name_resolution())?;
    let entity_types: Vec<Option<String>> = entities
        .iter()
        .map(|e| {
            let ty = normalize_entity_type(&e.entity_type);
            (onto.short_name_resolution_enabled(&ty)
                && !within_episode_ambiguous.contains(&normalize_name(&e.name)))
            .then_some(ty)
        })
        .collect();
    if entity_types.iter().all(Option::is_none) {
        return None;
    }
    Some(DocScope {
        doc_id: doc_id.to_string(),
        retiring: retiring.iter().cloned().collect(),
        entity_types,
    })
}

/// Reduces `(episode_uuid, entity)` mention rows to the distinct candidate entities: mentions
/// from a retiring episode are dropped, `Merged` tombstones are dropped, and an entity mentioned
/// by several surviving episodes appears once.
fn build_doc_candidates(
    rows: Vec<(String, EntityRow)>,
    retiring: &std::collections::HashSet<String>,
) -> Vec<EntityRow> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (ep_uuid, row) in rows {
        if retiring.contains(&ep_uuid) || row.labels.iter().any(|l| l == "Merged") {
            continue;
        }
        if seen.insert(row.uuid.clone()) {
            out.push(row);
        }
    }
    out
}

/// The candidates `name` resolves to in the document scope: same kind, same primary type, and
/// `name` a strict whole-token prefix of the candidate's name — #958's rule, exactly
/// ([`crate::short_name::is_whole_token_prefix`]). The primary type is the last non-`Entity`
/// label (ancestors precede it). Exactly one means a merge, two or more are ambiguous.
fn doc_short_name_matches<'a>(
    candidates: &'a [EntityRow],
    name: &str,
    entity_type: &str,
    kind: &str,
) -> Vec<&'a EntityRow> {
    let short = crate::short_name::name_tokens(name);
    candidates
        .iter()
        .filter(|c| c.kind == kind)
        .filter(|c| {
            c.labels
                .iter()
                .rev()
                .find(|l| l.as_str() != "Entity")
                .is_some_and(|l| normalize_entity_type(l) == entity_type)
        })
        .filter(|c| {
            crate::short_name::is_whole_token_prefix(
                &short,
                &crate::short_name::name_tokens(&c.name),
            )
        })
        .collect()
}

/// [`resolve_phase_b`]'s output: one result per entity, plus the document-scope ambiguities it
/// found (counted by the caller, since the work runs inside a `spawn_blocking` closure).
struct PhaseBBatch {
    results: Vec<PhaseBResult>,
    short_name_doc_ambiguous: usize,
}

/// Resolves each extracted entity name against the persisted graph: an exact case-insensitive
/// name match short-circuits to `NameMatch`, otherwise falls back to embedding-based candidate
/// lookup (hybrid HNSW+FTS above the dedup threshold, brute-force cosine scan below it).
///
/// Runs the whole batch inside a single `spawn_blocking` closure. On a missing-index error
/// (the hybrid path depends on `entity_name_embedding_idx`), the caller retries by calling this
/// function again in full — there is no partial/mid-batch resume.
async fn resolve_phase_b(
    db: Arc<Db>,
    group_id: String,
    entity_names: Vec<String>,
    entity_kinds: Vec<String>,
    name_embeddings: Vec<Vec<f32>>,
    use_hybrid: bool,
    doc_scope: Option<DocScope>,
) -> Result<PhaseBBatch, Error> {
    tokio::task::spawn_blocking(move || {
        let conn = db.connect()?;
        let mut out = Vec::with_capacity(entity_names.len());
        // Document scope (#973): loaded once, on the first eligible entity, never when there is no
        // `doc_id` (the caller passes `None`).
        let mut doc_candidates: Option<Vec<EntityRow>> = None;
        let mut short_name_doc_ambiguous = 0usize;
        // Lazily loaded on the first name that misses the primary-name step (#959).
        let mut alias_index: Option<AliasIndex> = None;
        for (i, name) in entity_names.iter().enumerate() {
            let trimmed = name.trim();
            // Name-first resolution: case-insensitive exact match short-circuits embedding lookup.
            // Resolution is scoped to the entity's own kind (issue #616): an identity-bearing
            // kind only ever matches its own kind, and the default kind only the default kind.
            let kind = entity_kinds[i].as_str();
            // Document-scoped short-name step (#973), before the exact-name and alias steps: the
            // document is more specific evidence than a group-wide name. A leftover entity with
            // the very same name is no candidate (a strict prefix is required), so it falls
            // through to the exact-name step.
            if let Some((scope, ty)) = doc_scope
                .as_ref()
                .and_then(|s| s.entity_types[i].as_deref().map(|ty| (s, ty)))
            {
                if doc_candidates.is_none() {
                    let rows = conn.document_mention_candidates(&group_id, &scope.doc_id)?;
                    doc_candidates = Some(build_doc_candidates(rows, &scope.retiring));
                }
                let candidates = doc_candidates.as_deref().unwrap_or(&[]);
                let matches = doc_short_name_matches(candidates, trimmed, ty, kind);
                match matches.as_slice() {
                    [] => {}
                    [only] => {
                        out.push(PhaseBResult::ShortNameDocumentMatch {
                            existing: (*only).clone(),
                        });
                        continue;
                    }
                    _ => {
                        short_name_doc_ambiguous += 1;
                        eprintln!(
                            "liminis-context-graph: short-name resolution: '{trimmed}' matches \
                             {} entities of its document, not merged",
                            matches.len()
                        );
                    }
                }
            }
            if let Some(existing) = conn.get_entity_by_name_ci(trimmed, &group_id, kind)? {
                // A merged-away name hits its `Merged` tombstone as a primary-name match. Follow
                // `merged_into` to the live survivor (#959) so the old name stops re-creating
                // the duplicate. A dead-end chain (dangling, cyclic, cross-group) or a survivor of
                // another kind keeps the pre-#959 behaviour.
                if existing.labels.iter().any(|l| l == "Merged") {
                    if let Some(survivor) = crate::cross_group::follow_merged_into_chain(
                        &conn,
                        &group_id,
                        existing.clone(),
                    )? {
                        if survivor.kind == kind {
                            out.push(PhaseBResult::AliasMatch { existing: survivor });
                            continue;
                        }
                    }
                }
                out.push(PhaseBResult::NameMatch { existing });
                continue;
            }
            // Alias step (#959): only when no primary name matched, so a name that resolves
            // today resolves identically. Matched on the shared `alias_key` normalisation, within
            // the group and the entity's own kind; tombstones are never targets.
            let akey = crate::aliases::alias_key(trimmed);
            if !akey.is_empty() {
                if alias_index.is_none() {
                    alias_index = Some(build_alias_index(conn.entities_with_aliases(&group_id)?));
                }
                if let Some(holders) = alias_index
                    .as_ref()
                    .and_then(|idx| idx.get(&(kind.to_string(), akey)))
                {
                    match holders.as_slice() {
                        [only] => out.push(PhaseBResult::AliasMatch {
                            existing: only.clone(),
                        }),
                        _ => out.push(PhaseBResult::AliasAmbiguous),
                    }
                    continue;
                }
            }
            // Embedding-based resolution fallback.
            let emb = &name_embeddings[i];
            // Name-aware selection: candidates failing the identifier-mismatch veto are discarded
            // before the best is picked (issue #650, ADR-0650).
            let selection = if use_hybrid {
                conn.hybrid_dedup_similar_entity_kind_for_name(
                    emb,
                    trimmed,
                    &group_id,
                    DEDUP_THRESHOLD,
                    kind,
                )?
            } else {
                conn.brute_force_similar_entity_kind_for_name(
                    emb,
                    trimmed,
                    &group_id,
                    DEDUP_THRESHOLD,
                    kind,
                )?
            };
            out.push(PhaseBResult::EmbeddingCandidate {
                candidate: selection.candidate,
                vetoed: selection.vetoed,
            });
        }
        Ok::<_, Error>(PhaseBBatch {
            results: out,
            short_name_doc_ambiguous,
        })
    })
    .await?
}

/// Runs the full add_episode pipeline in three async phases (AD-4).
///
/// Phase A: concurrent HTTP (no lock) — embed body, extract entities/edges, embed names/facts.
/// Phase B: async dedup (no lock) — fetch cosine candidates, call DedupAdapter per candidate.
/// Phase C: commit (exclusive write lock) — apply dedup decisions, insert edges, episodic, MENTIONS.
///
/// Returns the episode UUID.
#[allow(clippy::too_many_arguments)]
pub async fn add_episode(
    state: Arc<AppState>,
    name: &str,
    body: &str,
    source: &str,
    source_description: &str,
    reference_time: &str,
    group_id: &str,
    source_type: SourceType,
    custom_instructions: Option<&str>,
    attributes: &str,
) -> Result<AddEpisodeResult, Error> {
    add_episode_with_opts(
        state,
        name,
        body,
        source,
        source_description,
        reference_time,
        group_id,
        source_type,
        custom_instructions,
        attributes,
        EpisodeOpts::default(),
    )
    .await
}

/// What the origin-guard pre-check needs (issue #752).
#[derive(Debug, Clone)]
pub struct GuardArgs {
    pub origin: crate::origin::Origin,
    pub doc_id: Option<String>,
    pub guard_chunk_collision: bool,
}

/// Owned inputs of the extraction half (Phase A) of the episode pipeline (issue #1006,
/// ADR-1006). Owned so the extraction future is `'static` and can be run beside others.
#[derive(Debug, Clone)]
pub struct ExtractInput {
    pub name: String,
    pub body: String,
    pub group_id: String,
    pub source_type: SourceType,
    pub custom_instructions: Option<String>,
    pub reference_time: String,
    /// The rendered `<DOCUMENT_CONTEXT>` block (document mode).
    pub document_context: Option<String>,
    /// [`DocumentEpisode::fingerprint_base`]; empty stores no fingerprint.
    pub fingerprint_base: String,
    /// `Some` runs the origin-guard pre-check before extracting (the N = 1 order). `None` leaves
    /// it to [`resolve_and_commit_episode`], which then runs it first.
    pub guard: Option<GuardArgs>,
}

/// The output of [`extract_episode`]: everything the extraction half produced, owned, plus the
/// per-item snapshot (resolved ontology, fingerprint) both halves share.
pub struct ExtractedEpisode {
    pub(crate) content_embedding: Vec<f32>,
    pub(crate) outcome: ExtractionOutcome,
    pub(crate) ontology: Option<Arc<Ontology>>,
    pub(crate) fingerprint: Option<String>,
    pub(crate) guard_checked: bool,
}

/// Runs the origin guards (issue #752) against the committed graph. Phase C re-runs them under
/// the write lock as the authority; this is the cheap early refusal.
pub(crate) async fn precheck_origin_guard(
    state: &Arc<AppState>,
    name: &str,
    group_id: &str,
    g: &GuardArgs,
) -> Result<(), Error> {
    if guard_needed(g.origin, g.doc_id.as_deref(), g.guard_chunk_collision) {
        let db_g = load_db(state)?;
        let (n, gid, d, c, origin) = (
            name.to_string(),
            group_id.to_string(),
            g.doc_id.clone(),
            g.guard_chunk_collision,
            g.origin,
        );
        tokio::task::spawn_blocking(move || {
            let conn = db_g.connect()?;
            check_origin_guards(&conn, &n, &gid, origin, d.as_deref(), c)
        })
        .await??;
    }
    Ok(())
}

/// The extraction half (Phase A) of [`add_episode_with_opts`]: embeds the body and runs the
/// extractor. It reads no committed graph state, so several can run at once; everything that
/// does read it (citation filter, salvage, resolution, commit) is in
/// [`resolve_and_commit_episode`] (issue #1006).
///
/// Snapshots the ontology and extraction fingerprint once, so both halves use the same ones.
pub async fn extract_episode(
    state: Arc<AppState>,
    input: ExtractInput,
    cancel: CancellationToken,
    progress: Option<tokio::sync::mpsc::UnboundedSender<serde_json::Value>>,
    phase: Option<crate::deadline::PhaseCell>,
) -> Result<ExtractedEpisode, Error> {
    // Identity-bearing-set guard (issue #616, D1): a group whose ontology changed the
    // identity-bearing set in a way that would reinterpret existing entities is refused here,
    // before any extraction, without touching data or other groups.
    state.check_identity(&input.group_id)?;

    // Origin guards (issue #752, FR-012/FR-013), cheap and before any extraction: nothing has been
    // written, so a refusal leaves the graph and the WAL untouched.
    let guard_checked = match &input.guard {
        Some(g) => {
            precheck_origin_guard(&state, &input.name, &input.group_id, g).await?;
            true
        }
        None => false,
    };

    // Resolves this group's own ontology file if one exists, else falls back to the
    // workspace-wide ontology (FR-001, FR-002, FR-005) — governs extraction guidance, strict-mode
    // validation, and (via `ancestor_map`) canonicalization for this group only.
    let resolved_ontology = state.resolve_ontology(&input.group_id);
    let ontology_ref = resolved_ontology.as_deref();
    // Issue #998: completed here, against the very ontology and extractor this call extracts
    // with, so a reload landing mid-ingest cannot stamp a fingerprint the unit was not made under.
    let extraction_fingerprint: Option<String> = Some(&input.fingerprint_base)
        .filter(|b| !b.is_empty())
        .and_then(|b| crate::document::adopt::finalize(&state, b, ontology_ref));
    let extract_opts = ExtractOptions {
        episode_body: &input.body,
        group_id: &input.group_id,
        source_type: input.source_type,
        custom_instructions: input.custom_instructions.as_deref(),
        reference_time: &input.reference_time,
        ontology: ontology_ref,
        chunk_key: Some(&input.name),
        document_context: input.document_context.as_deref(),
    };
    // Phase A runs embed and extract concurrently; the two frames are start-of-phase markers
    // emitted in a fixed order (issue #861).
    enter_phase(&phase, &progress, "embed");
    enter_phase(&phase, &progress, "extract");
    let (content_embedding, outcome): (Vec<f32>, ExtractionOutcome) = tokio::select! {
        result = async {
            tokio::try_join!(
                state.embedder.embed(&input.body, EmbedRole::Document),
                state.extractor.extract(extract_opts)
            )
        } => result?,
        _ = cancel.cancelled() => {
            note_cancelled(&state);
            return Err(Error::Cancelled);
        }
    };
    Ok(ExtractedEpisode {
        content_embedding,
        outcome,
        ontology: resolved_ontology,
        fingerprint: extraction_fingerprint,
        guard_checked,
    })
}

/// [`add_episode`] with [`EpisodeOpts`] — the entry point `knowledge_process_chunk` uses to
/// supersede the chunk's earlier episodes (issue #705). Runs [`extract_episode`] then
/// [`resolve_and_commit_episode`] in sequence (issue #1006).
#[allow(clippy::too_many_arguments)]
pub async fn add_episode_with_opts(
    state: Arc<AppState>,
    name: &str,
    body: &str,
    source: &str,
    source_description: &str,
    reference_time: &str,
    group_id: &str,
    source_type: SourceType,
    custom_instructions: Option<&str>,
    attributes: &str,
    opts: EpisodeOpts,
) -> Result<AddEpisodeResult, Error> {
    // Track write in flight so rebuild_from_wal can gate on active writes.
    state.active_writes.fetch_add(1, Ordering::Relaxed);
    let _active_guard = ActiveWriteGuard(Arc::clone(&state.active_writes));
    let cancel = opts
        .cancel
        .clone()
        .unwrap_or_else(|| state.cancel_token.clone());
    let input = ExtractInput {
        name: name.to_string(),
        body: body.to_string(),
        group_id: group_id.to_string(),
        source_type,
        custom_instructions: custom_instructions.map(str::to_string),
        reference_time: reference_time.to_string(),
        document_context: opts.document.as_ref().map(|d| d.context.clone()),
        fingerprint_base: opts
            .document
            .as_ref()
            .map(|d| d.fingerprint_base.clone())
            .unwrap_or_default(),
        guard: Some(GuardArgs {
            origin: opts.origin.unwrap_or(crate::origin::Origin::Primary),
            doc_id: opts.doc_id.clone(),
            guard_chunk_collision: opts.guard_chunk_collision,
        }),
    };
    let extracted = extract_episode(
        Arc::clone(&state),
        input,
        cancel,
        opts.progress.clone(),
        opts.phase.clone(),
    )
    .await?;
    resolve_and_commit_episode(
        state,
        name,
        body,
        source,
        source_description,
        reference_time,
        group_id,
        source_type,
        custom_instructions,
        attributes,
        opts,
        extracted,
    )
    .await
}

/// The ordered half (Phases B and C) of [`add_episode_with_opts`]: everything after the extractor
/// returns — the pre-extraction graph reads that must see earlier items' commits (origin guard if
/// not already run, citation targets), the pure post-processing, name/summary/fact embeds,
/// salvage, entity resolution, and the commit (issue #1006, ADR-1006).
#[allow(clippy::too_many_arguments)]
pub async fn resolve_and_commit_episode(
    state: Arc<AppState>,
    name: &str,
    body: &str,
    source: &str,
    source_description: &str,
    reference_time: &str,
    group_id: &str,
    source_type: SourceType,
    custom_instructions: Option<&str>,
    attributes: &str,
    opts: EpisodeOpts,
    extracted: ExtractedEpisode,
) -> Result<AddEpisodeResult, Error> {
    let _ = (source_type, custom_instructions);
    // Per-request token (issue #861), else the shutdown token: every pre-commit cancellation
    // point below reads this one.
    let cancel = opts
        .cancel
        .clone()
        .unwrap_or_else(|| state.cancel_token.clone());
    state.active_writes.fetch_add(1, Ordering::Relaxed);
    let _active_guard = ActiveWriteGuard(Arc::clone(&state.active_writes));
    let origin = opts.origin.unwrap_or(crate::origin::Origin::Primary);
    if !extracted.guard_checked {
        let g = GuardArgs {
            origin,
            doc_id: opts.doc_id.clone(),
            guard_chunk_collision: opts.guard_chunk_collision,
        };
        precheck_origin_guard(&state, name, group_id, &g).await?;
    }

    // Citation targets (issue #824, ADR-0824): `[[wikilink]]` targets in the body that could be a
    // note ID — verbatim lowercase, space-free, ID-shaped — and that name a note already ingested
    // in this group. Resolved here, with the other cheap pre-extraction reads, so the post-
    // extraction filter below stays pure. A read failure is fail-open (nothing is dropped): the
    // filter is a noise reduction, never a reason to fail an ingest.
    let citation_cands = crate::source_id::citation_candidates(body);
    let known_cited: std::collections::BTreeSet<String> = if citation_cands.is_empty() {
        Default::default()
    } else {
        let norms: std::collections::BTreeSet<String> =
            citation_cands.values().take(64).cloned().collect();
        match load_db(&state) {
            Ok(db_g) => {
                let g = group_id.to_string();
                tokio::task::spawn_blocking(move || {
                    let conn = db_g.connect()?;
                    let mut known = std::collections::BTreeSet::new();
                    for t in &norms {
                        let rows = conn.episode_id_rows_for_target(&g, t)?;
                        if crate::source_id::known_source_ids_of_rows(&rows).contains(t) {
                            known.insert(t.clone());
                        }
                    }
                    Ok::<_, Error>(known)
                })
                .await?
                .unwrap_or_else(|e| {
                    eprintln!("liminis-context-graph: citation-target lookup failed ({e}); not filtering citations");
                    Default::default()
                })
            }
            Err(_) => Default::default(),
        }
    };

    let resolved_ontology = extracted.ontology;
    let ontology_ref = resolved_ontology.as_deref();
    // Literal-object edges (#823, ADR-0823): the same predicate that renders the edge prompt's
    // literal-value rule decides whether a name-level self-reference is the sanctioned
    // literal-object form (kept, stored as a self-loop) or an error (dropped, as before).
    let literal_object_mode = crate::prompts::literal_object_edges_enabled(ontology_ref);
    let extraction_fingerprint = extracted.fingerprint;
    let content_embedding = extracted.content_embedding;
    let extraction_outcome = extracted.outcome;
    let mut extraction = extraction_outcome.result;
    // Parse-time salvage count (#342 FR-003) — folded together with the empty-name `retain`'s
    // count below (FR-007) into one counter, since both represent the same observable outcome
    // (a malformed item never reaching storage) even though they're caught at different layers.
    let mut entities_dropped_malformed = extraction_outcome.entities_dropped_malformed;
    let edges_dropped_malformed = extraction_outcome.edges_dropped_malformed;

    // `original_relation_type` is deserialized directly from raw, untrusted extractor/LLM JSON
    // (`#[serde(default)]`, no `deny_unknown_fields`) — a hallucinated or prompt-injected key of
    // that name in the model's edge output must never survive to storage. Clear it here,
    // unconditionally and regardless of ontology mode/config, before any mode-specific filtering
    // runs below. It is set again, only by this function's own logic, in the strict-mode
    // out-of-vocabulary branch further down.
    for e in extraction.edges.iter_mut() {
        e.original_relation_type = None;
    }

    // `original_entity_type` is deserialized directly from raw, untrusted extractor/LLM JSON
    // (`#[serde(default)]`, no `deny_unknown_fields`) — a hallucinated or prompt-injected key of
    // that name in the model's entity output must never survive to storage. Clear it here,
    // unconditionally and regardless of ontology mode/config, before any mode-specific filtering
    // runs below. It is set again, only by this function's own logic, in the strict-mode
    // out-of-vocabulary branch further down.
    for e in extraction.entities.iter_mut() {
        e.original_entity_type = None;
    }

    // Drop entities with empty or whitespace-only names before any strict-mode filtering that
    // tallies counts (also before edge validation, so any edges referencing them are dropped as
    // unresolvable — spec edge case: treat empty-name extraction as a failure and do not create
    // a node for it). Doing this before the reclassify loop below, rather than after, matters:
    // an empty-named entity must never be counted toward `entities_reclassified_unclassified`
    // since it never reaches storage — counting it first and dropping it after would desync the
    // tally from what's actually persisted (review finding on issue #312).
    //
    // This drop is disjoint from the parse-time salvage folded into `entities_dropped_malformed`
    // above: parse-time salvage removes items that failed to deserialize (missing/`null` name)
    // and, since #347, items that deserialized fine but carry a blank/whitespace-only name too —
    // for the two real providers (Anthropic, OAI-compatible), this `retain` is now a no-op in
    // practice. It stays load-bearing as defense-in-depth for `Extractor` implementors that
    // bypass parse-time salvage entirely (`ConfigurableExtractor`, `MockExtractor`, other test
    // doubles that build `ExtractionResult` directly), which never call `salvage_items`. An item
    // is only ever removed by one of the two layers, never both, so folding this count into the
    // same counter (#342 FR-007, #347 FR-004) makes missing/`null`/empty-string/whitespace-only
    // `name` all produce one observable outcome without double-counting.
    let before_empty_name_retain = extraction.entities.len();
    extraction.entities.retain(|e| !e.name.trim().is_empty());
    entities_dropped_malformed += before_empty_name_retain - extraction.entities.len();

    // Own-source-ID filter (issue #824, ADR-0824): an extracted entity named after the episode's
    // own source ID (`project-quill-core-1` for a note of that id) is the model extracting the note
    // itself — the sanctioned representation of the note is the host-asserted Document/Source
    // entity, so the extracted one is dropped. Deterministic, so it holds when the model ignores
    // any prompt guidance (FR-003). Placed here — after the empty-name retain, before the
    // reclassify tallies and edge validation — so no counter counts an entity that is never stored.
    //
    // Edges touching an own-ID endpoint are discarded too, *before* strict-mode relation handling
    // and name salvage: otherwise salvage could re-point such an edge at a look-alike batch entity,
    // or Phase C could resolve the name against a pre-existing persisted junk node (FR-005). These
    // are an intentional discard, like the self-reference filter, and are not counted in
    // `edges_dropped_unresolvable` (ADR-0051: Phase C is the sole authority for that counter).
    //
    // The same drop also covers *citation targets* (issue #824 maintainer follow-up): an entity whose
    // name is verbatim a `[[wikilink]]` target that is all-lowercase, space-free and ID-shaped, *and*
    // that names a note already ingested in this group (`Sources: [[project-quill-core-1]]`). On v2
    // that — another note's ID cited as a source — is the observed origin of the junk nodes. The
    // two-part test is what spares `[[GPT-4]]` (not lowercase), `[[machine-learning]]` (no such note)
    // and `[[Quill Core]]` (not ID-shaped); no name shape alone could.
    let own_source_ids = crate::source_id::own_source_ids(
        name,
        source_description,
        opts.doc_id.as_deref(),
        opts.guard_chunk_collision,
    );
    // The verbatim citation targets that name a known note (rules (a) and (b) of ADR-0824). Kept
    // apart from the own IDs so a drop's log line can say which rule fired.
    let citation_drop: std::collections::BTreeSet<&str> = citation_cands
        .iter()
        .filter(|(_, norm)| known_cited.contains(*norm))
        .map(|(raw, _)| raw.as_str())
        .collect();
    let mut entities_dropped_source_id = 0usize;
    if !own_source_ids.is_empty() || !citation_drop.is_empty() {
        let own_hit = |n: &str| crate::source_id::matches_source_id(n, &own_source_ids);
        // Rule (a): the entity name is, before any normalisation, verbatim the link target.
        let cited_hit = |n: &str| citation_drop.contains(n.trim());
        let before = extraction.entities.len();
        extraction.entities.retain(|e| {
            let by_cite = cited_hit(&e.name);
            let hit = by_cite || own_hit(&e.name);
            if hit {
                let rule = if by_cite {
                    "cited [[wikilink]] note ID of an ingested note"
                } else {
                    "episode's own source ID"
                };
                eprintln!(
                    "liminis-context-graph: dropping extracted entity '{}' (type '{}') named after the {rule}",
                    e.name, e.entity_type
                );
            }
            !hit
        });
        entities_dropped_source_id = before - extraction.entities.len();
        let edges_before = extraction.edges.len();
        extraction.edges.retain(|edge| {
            !(own_hit(&edge.source_name)
                || own_hit(&edge.target_name)
                || cited_hit(&edge.source_name)
                || cited_hit(&edge.target_name))
        });
        let edges_discarded = edges_before - extraction.edges.len();
        if entities_dropped_source_id > 0 || edges_discarded > 0 {
            // The discarded edges have no response counter (they are an intentional discard, not
            // `edges_dropped_unresolvable`), so log the number to keep the loss measurable.
            eprintln!(
                "liminis-context-graph: source-ID filter dropped {entities_dropped_source_id} entit(ies) and discarded {edges_discarded} edge(s)"
            );
        }
    }

    // Strict-mode entity filtering (issue #312): an entity is never dropped for its entity_type
    // alone. An entity whose normalized type is empty or the literal "Entity" means "no specific
    // type" — as it does everywhere else in this function — and passes through unchanged (FR-007),
    // with `entity_type` rewritten to its normalized form (empty or "Entity") so a raw case/
    // separator variant (e.g. "entity", "ENTITY") can never leak into `EntityRow.labels` via
    // `make_insert_row`'s raw-string check (review finding on issue #312). A non-empty,
    // non-matching type is reclassified to `Unclassified`, with the original label preserved on
    // `original_entity_type` for later storage in `attributes` (FR-002/FR-003) — never deleted,
    // consistent with ADR-0033/ADR-0037/ADR-0310/ADR-0312. Unlike the edge-side reclassify tally
    // (deferred to Phase C per ADR-0051, since an edge can still be dropped afterward), the
    // entity tally is counted directly here: because the empty-name retain above already ran,
    // every entity reaching this loop is guaranteed to be persisted, so there's no desync risk.
    let mut entities_reclassified_unclassified = 0usize;
    //
    // `extract: false` types (#637, ADR-0637) are excluded from the strict-mode vocabulary, so a
    // stray label naming one is reclassified here like any other off-vocabulary type. The same
    // reclassification also applies in open mode (below), where the raw label would otherwise be
    // stamped on the entity verbatim — the only open-mode labels touched are `extract: false` ones.
    if let Some(onto) = ontology_ref {
        // Strict mode with no extractable entity type has no vocabulary to filter against (the
        // prompt falls back to the default one), so it takes the same direct-label path as open mode.
        if onto.mode != OntologyMode::Strict || onto.extractable_entity_types().next().is_none() {
            for e in extraction.entities.iter_mut() {
                if onto.is_extract_false_entity(&e.entity_type) {
                    eprintln!(
                        "liminis-context-graph: ontology: reclassifying entity '{}' to Unclassified (type '{}' is extract: false)",
                        e.name, e.entity_type
                    );
                    e.original_entity_type = Some(e.entity_type.clone());
                    e.entity_type = ENTITY_UNCLASSIFIED.to_string();
                    entities_reclassified_unclassified += 1;
                }
            }
        }
        if onto.mode == OntologyMode::Strict && onto.extractable_entity_types().next().is_some() {
            let vocab = onto.extractable_entity_type_names();
            for e in extraction.entities.iter_mut() {
                let normalized = normalize_entity_type(&e.entity_type);
                if normalized.is_empty() || normalized == "Entity" {
                    // No specific type extracted — resolves as a plain untyped Entity, same as
                    // every other ontology mode. Not a reclassification.
                    e.entity_type = normalized;
                    continue;
                }
                if vocab.contains(&normalized) {
                    e.entity_type = normalized;
                } else {
                    eprintln!(
                        "liminis-context-graph: ontology strict: reclassifying entity '{}' to Unclassified (type '{}' not in vocabulary)",
                        e.name, e.entity_type
                    );
                    e.original_entity_type = Some(e.entity_type.clone());
                    e.entity_type = ENTITY_UNCLASSIFIED.to_string();
                    entities_reclassified_unclassified += 1;
                }
            }
        }
    }

    // Strict-mode relation_type filtering (issue #310): an edge is never dropped for its
    // relation_type alone. First alias-normalise against the ontology's declared alias map
    // (FR-001, reusing `canonicalize::build_alias_map_directed` rather than a second parallel map) so a
    // declared alias like `LAUNCHED_BY` is rewritten to its canonical `LAUNCHED` instead of
    // being destroyed. An edge whose relation_type is outside the vocabulary even after
    // normalisation is reclassified to `UNCLASSIFIED`, with the original label preserved on
    // `original_relation_type` for later storage in `attributes` (FR-004) — never deleted,
    // consistent with ADR-0033/ADR-0037/ADR-0310.
    //
    // This pass only rewrites `relation_type`/`original_relation_type`; it deliberately does not
    // tally `edges_reclassified_unclassified` here. An edge marked here can still be dropped
    // afterward as self-referential or (in Phase C) for an unresolvable endpoint, and counting
    // here would desync the tally from what's actually persisted — the same failure mode
    // ADR-0051 fixed for `edges_dropped_unresolvable` by making Phase C the sole authoritative
    // counting point. The tally is instead taken in Phase C, alongside `edges_inserted`.
    //
    // `extract: false` relation types (#637, ADR-0637) are absent from `build_alias_map`, so in
    // strict mode a stray label naming one falls through to `UNCLASSIFIED` here. In open mode only
    // those labels are reclassified (the tally in Phase C keys on `original_relation_type`).
    if let Some(onto) = ontology_ref {
        if onto.mode != OntologyMode::Strict || onto.extractable_relation_types().next().is_none() {
            for e in extraction.edges.iter_mut() {
                let Some(original) = e.relation_type.clone() else {
                    continue;
                };
                if onto.is_extract_false_relation(&original) {
                    eprintln!(
                        "liminis-context-graph: ontology: reclassifying edge '{}' → '{}' to UNCLASSIFIED (relation_type '{}' is extract: false)",
                        e.source_name, e.target_name, original
                    );
                    e.relation_type = Some(UNCLASSIFIED.to_string());
                    e.original_relation_type = Some(original);
                }
            }
        }
        if onto.mode == OntologyMode::Strict && onto.extractable_relation_types().next().is_some() {
            let alias_map = build_alias_map_directed(onto);
            for e in extraction.edges.iter_mut() {
                let original = e.relation_type.clone();
                let normalized = original
                    .as_deref()
                    .map(normalize_relation_type)
                    .unwrap_or_default();
                match alias_map.get(&normalized) {
                    Some((canonical, inverted)) => {
                        // An inverse alias (#816, ADR-0816) reads the relation backwards: swap
                        // the endpoints *before* Phase C's signature check, so "inverse first,
                        // then check" holds and it works even when the canonical type declares
                        // no signature — the inverse reading is itself the direction.
                        if *inverted {
                            std::mem::swap(&mut e.source_name, &mut e.target_name);
                        }
                        e.relation_type = Some(canonical.clone());
                    }
                    None => {
                        eprintln!(
                            "liminis-context-graph: ontology strict: reclassifying edge '{}' → '{}' to UNCLASSIFIED (relation_type '{}' not in vocabulary)",
                            e.source_name, e.target_name, original.as_deref().unwrap_or("")
                        );
                        e.relation_type = Some(UNCLASSIFIED.to_string());
                        e.original_relation_type = if normalized.is_empty() {
                            None
                        } else {
                            original
                        };
                    }
                }
            }
        }
    }

    // Short-name resolution (#958, ADR-0958): a first-name mention merges into the one same-type
    // full-name entity of this episode *before* anything index-aligned (names, kinds, embeddings,
    // Phase B decisions) is built, so the short entity never reaches Phase B and the full-name
    // entity resolves against the graph by the normal steps. Off unless a type opts in.
    let mut dedup_paths = DedupPathCounts::default();
    // A short-name merge records no alias (#972): aliases match group-wide and persist, and a
    // first name is too weak an identifier for that.
    let within_episode_ambiguous = match ontology_ref.filter(|o| o.any_short_name_resolution()) {
        Some(onto) => apply_short_name_resolution(&mut extraction, onto, &mut dedup_paths),
        None => std::collections::HashSet::new(),
    };

    // Load the DB handle here (rather than at Phase B, below) — Phase B's entity-count check
    // and dedup resolution reuse this same Arc. Phase C, below, reloads its own handle
    // (`db_c`) right before acquiring the write lock, deliberately, in case a concurrent
    // `clear_all` swapped `state.db` in the meantime.
    let db_shared = state.db.load_full().ok_or_else(|| {
        let reason = state
            .degraded_reason
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_else(|| "unknown".to_string());
        Error::DbUnavailable(reason)
    })?;

    // name_embeddings is computed here — before edge validation, rather than after it as
    // before — so the salvage step below can cosine-match an off-list edge endpoint against
    // the batch's own entity name embeddings without re-embedding anything (order-only change;
    // extraction.entities is already final by this point).
    //
    // The summary_embedding pass (issue #470) batches alongside it via a second `embed_batch`
    // call, joined concurrently with `futures::future::try_join` rather than run sequentially —
    // the two batches are independent, so running them concurrently keeps this chunk's added
    // latency to one batch round-trip instead of two (issue #445). Per ADR-0314, an extracted
    // `summary` legitimately defaults to `""` — that's never sent to the embedder (would waste a
    // batch slot encoding nothing); those entities are excluded from the summary batch and get a
    // same-dimension zero vector instead, the same sentinel `insert_entity` falls back to for any
    // unset `summary_embedding`. `summary_indices` records each included entity's original
    // position so the batch's output (dense, in submission order) can be scattered back to the
    // right index — the one non-mechanical step in this conversion (see #445 research/plan).
    let entity_names: Vec<String> = extraction.entities.iter().map(|e| e.name.clone()).collect();
    // Per-entity kind (issue #616, FR-002/FR-003): the entity's *primary* extracted type, if and
    // only if the group's resolved ontology marks that type identity-bearing; otherwise the
    // default kind. Decided here, once, from the primary type alone — parent-hierarchy ancestors
    // never confer kind and no label or declaration order is consulted. `Unclassified` (the
    // strict-mode catch-all) is never identity-bearing.
    let entity_kinds: Vec<String> = extraction
        .entities
        .iter()
        .map(|e| {
            if e.entity_type == ENTITY_UNCLASSIFIED {
                return crate::types::DEFAULT_KIND.to_string();
            }
            ontology_ref
                .and_then(|o| o.identity_kind(&e.entity_type))
                .unwrap_or_else(|| crate::types::DEFAULT_KIND.to_string())
        })
        .collect();
    // Kinds an edge endpoint that is not in this batch may resolve against (cross-batch
    // resolution): the default kind plus this group's identity-bearing kinds. Never asserted
    // kinds extraction did not create (#615: extraction stays out of them).
    let endpoint_kinds: Vec<String> = {
        let mut k = vec![crate::types::DEFAULT_KIND.to_string()];
        if let Some(o) = ontology_ref {
            k.extend(o.identity_set());
        }
        k
    };
    let name_refs: Vec<&str> = entity_names.iter().map(|s| s.as_str()).collect();
    let summary_indices: Vec<usize> = extraction
        .entities
        .iter()
        .enumerate()
        .filter(|(_, e)| !e.summary.trim().is_empty())
        .map(|(i, _)| i)
        .collect();
    let summary_refs: Vec<&str> = summary_indices
        .iter()
        .map(|&i| extraction.entities[i].summary.as_str())
        .collect();

    let (name_embeddings, summary_batch_embeddings) = tokio::select! {
        r = futures::future::try_join(
            state.embedder.embed_batch(&name_refs, EmbedRole::Document),
            state.embedder.embed_batch(&summary_refs, EmbedRole::Document),
        ) => r?,
        _ = cancel.cancelled() => {
            note_cancelled(&state);
            return Err(Error::Cancelled);
        }
    };

    let mut summary_embeddings: Vec<Vec<f32>> =
        vec![vec![0.0f32; state.embedder.dim()]; extraction.entities.len()];
    for (idx, emb) in summary_indices.into_iter().zip(summary_batch_embeddings) {
        summary_embeddings[idx] = emb;
    }

    // Post-extraction edge validation (pre-lock, advisory only): drop self-referential edges —
    // a pure, DB-independent check that's always correct — then *salvage*, rather than
    // permanently drop, edges whose endpoint name is absent from this batch's own entity list.
    // An off-list endpoint's name embedding is cosine-matched against the batch's entity
    // name_embeddings, reusing DEDUP_THRESHOLD (the same threshold already used for entity
    // dedup); a match rewrites the edge's endpoint to that entity's canonical name in place.
    // An off-list endpoint that exactly matches the stored graph is not salvaged at all (#666).
    // Anything that doesn't salvage-match is left untouched and passed through to Phase C
    // (write-lock held), which is now the *sole* point that resolves an endpoint — falling back
    // to the persisted graph — or finally drops the edge, making `edges_dropped_unresolvable`
    // authoritative (FR-003, FR-005) instead of one of two independent, easily-desynced passes.
    //
    // Under an ontology (#823, ADR-0823) a name-level self-reference is the sanctioned
    // literal-object form — the prompt asks for it when a fact states a literal value about one
    // entity — so it is kept here and stored as a self-loop in Phase C. With no ontology it is
    // still always wrong and dropped (ADR-0051 §1).
    extraction.edges.retain(|edge| {
        if !literal_object_mode
            && normalize_name(&edge.source_name) == normalize_name(&edge.target_name)
        {
            eprintln!(
                "liminis-context-graph: dropping self-referential edge: '{}' → '{}'",
                edge.source_name, edge.target_name
            );
            return false;
        }
        true
    });

    if !extraction.edges.is_empty() {
        // Keyed by the same normalization applied to a name before it ever reaches the model
        // (control-char strip + trim + lowercase, `prompts::normalize_name`) — an entity name
        // containing a control character is shown to the model with that character stripped, so
        // matching against the *original* name here would spuriously miss it.
        let entity_name_set: std::collections::HashSet<String> = extraction
            .entities
            .iter()
            .map(|e| normalize_name(&e.name))
            .collect();

        // Collect the unique off-batch endpoint names needing salvage, keyed by the normalized
        // name, so a batch with many edges naming the same missing endpoint costs one
        // embed+match, not one per edge.
        let mut missing_names: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        // Every distinct raw spelling behind a normalized key (issue #666): the normalized key
        // strips control characters, but the stored-graph probe below uses the DB's
        // `trim().to_lowercase()` identity, so `A\u{1}pple` and `Apple` share a key yet only
        // one may be an exact stored hit. Probing all spellings keeps the exact-match-beats-
        // salvage guarantee independent of which spelling the map happened to keep.
        let mut missing_variants: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for edge in &extraction.edges {
            for name in [&edge.source_name, &edge.target_name] {
                let key = normalize_name(name);
                if !entity_name_set.contains(&key) {
                    let raw = name.trim().to_string();
                    let variants = missing_variants.entry(key.clone()).or_default();
                    if !variants.contains(&raw) {
                        variants.push(raw.clone());
                    }
                    missing_names.entry(key).or_insert(raw);
                }
            }
        }

        // Collected into a Vec with one fixed ordering (rather than iterated directly off the
        // HashMap) so the batch call's output — dense, in submission order — can be zipped back
        // to the correct key by position; HashMap iteration order is unspecified per-run, so
        // iterating the map twice (once to build the request, once to zip the response) could
        // silently misassign an embedding to the wrong endpoint name (#445 research/plan).
        let missing_names: Vec<(String, String)> = missing_names.into_iter().collect();

        // Exact stored-graph match beats cosine salvage (issue #666). An off-list endpoint that
        // already exists in the persisted graph — same group, eligible kinds, case-insensitive,
        // the same lookup Phase C uses — is not a salvage candidate: rewriting it onto a merely
        // similar batch entity would be a silent wrong re-point. An `Ambiguous` hit (same name
        // under more than one kind) counts too: Phase C drops it, and salvaging it onto a batch
        // entity would be the guess ADR-0615 forbids. The name is left untouched; Phase C
        // re-resolves it under the write lock and stays the sole authority (ADR-0051). Lock-free
        // like Phase B, so the same ADR-0029 TOCTOU caveat applies. Exact hits need no embedding.
        let missing_names: Vec<(String, String)> = if missing_names.is_empty() {
            missing_names
        } else {
            let probe_db = Arc::clone(&db_shared);
            let probe_gid = group_id.to_string();
            let probe_kinds = endpoint_kinds.clone();
            tokio::task::spawn_blocking(move || -> Result<Vec<(String, String)>, Error> {
                let conn = probe_db.connect()?;
                let mut remaining = Vec::with_capacity(missing_names.len());
                for (lower, original) in missing_names {
                    // A key is an exact hit if any raw spelling behind it is: salvage rewrites
                    // by key, so a hit on one spelling must not be salvaged over via another.
                    let mut exact = None;
                    for variant in missing_variants.get(&lower).into_iter().flatten() {
                        match resolve_stored_endpoint(&conn, variant, &probe_gid, &probe_kinds)?.0 {
                            EndpointResolution::Missing => {}
                            EndpointResolution::Found(_) | EndpointResolution::Ambiguous => {
                                exact = Some(variant.clone());
                                break;
                            }
                        }
                    }
                    match exact {
                        None => remaining.push((lower, original)),
                        Some(hit) => eprintln!(
                            "liminis-context-graph: off-list edge endpoint '{hit}' matches the stored graph exactly — skipping salvage"
                        ),
                    }
                }
                Ok(remaining)
            })
            .await??
        };

        let missing_refs: Vec<&str> = missing_names.iter().map(|(_, o)| o.as_str()).collect();
        let missing_embeddings = if missing_refs.is_empty() {
            Vec::new()
        } else {
            tokio::select! {
                r = state.embedder.embed_batch(&missing_refs, EmbedRole::Document) => r?,
                _ = cancel.cancelled() => {
                    note_cancelled(&state);
                    return Err(Error::Cancelled);
                }
            }
        };

        let mut salvage_map: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        for ((lower, original), emb) in missing_names.into_iter().zip(missing_embeddings) {
            let mut best: Option<(f32, &str)> = None;
            let mut any_vetoed = false;
            for (i, candidate_emb) in name_embeddings.iter().enumerate() {
                let score = crate::db::cosine_similarity(&emb, candidate_emb);
                let is_better = match best {
                    Some((b, _)) => score > b,
                    None => true,
                };
                if score >= DEDUP_THRESHOLD {
                    // Identifier-mismatch veto (issue #650): `ADR 2018` must not be rewritten
                    // onto a batch entity `ADR 2019`.
                    if crate::identifier_veto::identifier_mismatch(
                        &original,
                        &extraction.entities[i].name,
                    ) {
                        any_vetoed = true;
                    } else if is_better {
                        best = Some((score, extraction.entities[i].name.as_str()));
                    }
                }
            }
            if best.is_none() && any_vetoed {
                dedup_paths.salvage_vetoed += 1;
            }
            if let Some((score, canonical)) = best {
                eprintln!(
                    "liminis-context-graph: salvaging off-list edge endpoint '{}' → '{}' (cosine similarity {:.3})",
                    original, canonical, score
                );
                salvage_map.insert(lower, canonical.to_string());
            }
        }

        if !salvage_map.is_empty() {
            // Which edges were already sanctioned literal-object self-references before salvage
            // (#823): only those survive the post-salvage filter below; an edge whose endpoints
            // became equal *through* salvage is still a collision and is dropped.
            let was_self_ref: Vec<bool> = extraction
                .edges
                .iter()
                .map(|e| {
                    literal_object_mode
                        && normalize_name(&e.source_name) == normalize_name(&e.target_name)
                })
                .collect();
            for edge in extraction.edges.iter_mut() {
                if let Some(canonical) = salvage_map.get(&normalize_name(&edge.source_name)) {
                    edge.source_name = canonical.clone();
                }
                if let Some(canonical) = salvage_map.get(&normalize_name(&edge.target_name)) {
                    edge.target_name = canonical.clone();
                }
            }

            // Rewriting an off-list endpoint to its canonical entity name can make two
            // previously-distinct endpoints collide (e.g. "Global Warming" and "Climate Change"
            // both salvage to the same batch entity) — re-run the self-referential filter after
            // salvage so a rewritten edge like that doesn't slip past the earlier check and get
            // inserted as a self-loop in Phase C. Phase C's UUID-level guard (#666) would still
            // catch it, but only as a counted `edges_dropped_self_loop`; this name-level filter
            // drops such collisions silently, as it always has.
            let mut idx = 0usize;
            extraction.edges.retain(|edge| {
                let sanctioned = was_self_ref[idx];
                idx += 1;
                if !sanctioned
                    && normalize_name(&edge.source_name) == normalize_name(&edge.target_name)
                {
                    eprintln!(
                        "liminis-context-graph: dropping self-referential edge after salvage: '{}' → '{}'",
                        edge.source_name, edge.target_name
                    );
                    return false;
                }
                true
            });
        }
    }

    let edge_facts: Vec<String> = extraction.edges.iter().map(|e| e.fact.clone()).collect();
    let edge_fact_refs: Vec<&str> = edge_facts.iter().map(|s| s.as_str()).collect();
    let fact_embeddings = tokio::select! {
        r = state.embedder.embed_batch(&edge_fact_refs, EmbedRole::Document) => r?,
        _ = cancel.cancelled() => {
            note_cancelled(&state);
            return Err(Error::Cancelled);
        }
    };

    // ── Phase B: async dedup (no lock) ────────────────────────────────────────
    if cancel.is_cancelled() {
        note_cancelled(&state);
        return Err(Error::Cancelled);
    }
    // Fetch cosine candidates in a blocking pass, then verify each with DedupAdapter.
    // `db_shared` was already loaded above, before edge validation (#209).
    let gid_b = group_id.to_string();
    let db_b = Arc::clone(&db_shared);
    let entity_count = tokio::task::spawn_blocking(move || {
        let conn = db_b.connect()?;
        conn.entity_count_in_group(&gid_b)
    })
    .await??;

    let use_hybrid = entity_count >= hybrid_threshold();
    // Above the hybrid-dedup threshold, this query depends on entity_name_embedding_idx (and the
    // FTS indexes hybrid_dedup_similar_entity also uses). On a workspace where nothing has ever
    // built those indices, retry once via the same missing-index auto-heal the search handlers
    // use (ADR-0025) rather than failing the chunk (#208).
    let doc_scope_fn = || {
        doc_scope_for(
            opts.doc_id.as_deref(),
            &opts.retiring_episode_uuids,
            ontology_ref,
            &extraction.entities,
            &within_episode_ambiguous,
        )
    };
    let phase_b_attempt = resolve_phase_b(
        Arc::clone(&db_shared),
        group_id.to_string(),
        entity_names.clone(),
        entity_kinds.clone(),
        name_embeddings.clone(),
        use_hybrid,
        doc_scope_fn(),
    )
    .await;
    let phase_b_batch: PhaseBBatch = match phase_b_attempt {
        Ok(results) => results,
        Err(e) if is_missing_index_error(&e) => {
            if state.indices_built.load(Ordering::Acquire) {
                // Indices are supposedly built but the query still failed this way — a redundant
                // rebuild wouldn't help (mirrors the search handlers' identical quirk).
                return Err(Error::Ipc(MISSING_INDEX_USER_MSG.to_string()));
            }
            build_indices_once(&state).await?;
            // Reload the db in case a concurrent clear_all swapped it while we were building.
            let db_retry = load_db(&state)?;
            resolve_phase_b(
                db_retry,
                group_id.to_string(),
                entity_names.clone(),
                entity_kinds.clone(),
                name_embeddings.clone(),
                use_hybrid,
                doc_scope_fn(),
            )
            .await
            .map_err(|e2| {
                if is_missing_index_error(&e2) {
                    Error::Ipc(MISSING_INDEX_USER_MSG.to_string())
                } else {
                    e2
                }
            })?
        }
        Err(e) => return Err(e),
    };
    dedup_paths.short_name_ambiguous += phase_b_batch.short_name_doc_ambiguous;
    let phase_b_results: Vec<PhaseBResult> = phase_b_batch.results;

    // Async dedup verification (no lock), in two passes (#652). Pass 1 resolves everything that
    // needs no judgement and collects the embedding-path candidates that do; pass 2 judges them
    // in one batched extractor call. The LLM call therefore stays in Phase B, outside the Phase C
    // write lock.
    let ref_time_owned = reference_time.to_string();
    let gid_owned = group_id.to_string();
    // Per-existing-uuid running summary (issue #651): a second merge into the same entity within
    // this chunk consolidates on top of the first result, not on the stale pre-chunk summary
    // (which would let the last Phase C `SET` silently discard the earlier merge).
    // `merge_state` maps uuid → (summary before this chunk, running summary, index of the latest
    // Merge decision for that uuid).
    let mut merge_state: std::collections::HashMap<String, (String, String, usize)> =
        std::collections::HashMap::new();
    let make_insert_row = |i: usize| {
        let extracted = &extraction.entities[i];
        let name_embedding = name_embeddings[i].clone();
        let summary_embedding = summary_embeddings[i].clone();
        DedupDecision::Insert {
            row: Box::new(EntityRow {
                ingested_at: String::new(),
                uuid: uuid::Uuid::new_v4().to_string(),
                name: extracted.name.clone(),
                group_id: gid_owned.clone(),
                // Ontology-driven kind (issue #616): the primary type when identity-bearing,
                // otherwise the default kind (issue #615, FR-010: extraction stays out of
                // asserted kinds).
                kind: entity_kinds[i].clone(),
                labels: {
                    let mut labels = vec!["Entity".to_string()];
                    // An identity-bearing kind is spelled by its normalized type name, so
                    // `kind ∈ labels` holds in open mode too, where the raw string is kept.
                    let label_type = if entity_kinds[i] != crate::types::DEFAULT_KIND {
                        entity_kinds[i].as_str()
                    } else {
                        extracted.entity_type.as_str()
                    };
                    if !label_type.is_empty() && label_type != "Entity" {
                        if let Some(ancestors) =
                            ontology_ref.and_then(|o| o.ancestor_map.get(label_type))
                        {
                            labels.extend(ancestors.iter().cloned());
                        }
                        labels.push(label_type.to_string());
                    }
                    labels
                },
                created_at: ref_time_owned.clone(),
                name_embedding,
                summary: extracted.summary.clone(),
                attributes: match &extracted.original_entity_type {
                    Some(orig) => serde_json::json!({ "original_entity_type": orig }).to_string(),
                    None => "{}".to_string(),
                },
                episode_uuids: vec![],
                source_descriptions: vec![],
                summary_embedding,
                aliases: vec![],
            }),
        }
    };
    // Origin guard (issue #752, FR-010): a derived/answer episode may not rewrite an entity that
    // has a live primary/external mention, nor merge into it on the strength of an embedding or
    // an LLM verdict. Identity-level matches (exact or identical-normalized name) still *link*
    // the episode to the entity — provenance, FR-006 — but leave its summary and embedding alone.
    // Best-effort like all of Phase B: a concurrent primary ingest can add a mention after this
    // read (the accepted ADR-0029 TOCTOU); the decision is baked into the statements Phase C
    // logs, so WAL replay reproduces it verbatim.
    let protected: std::collections::HashSet<String> = if origin.is_corroborating() {
        std::collections::HashSet::new()
    } else {
        let mut uuids: Vec<String> = phase_b_results
            .iter()
            .filter_map(|r| match r {
                PhaseBResult::NameMatch { existing }
                | PhaseBResult::AliasMatch { existing }
                | PhaseBResult::ShortNameDocumentMatch { existing } => Some(existing.uuid.clone()),
                PhaseBResult::EmbeddingCandidate {
                    candidate: Some(existing),
                    ..
                } => Some(existing.uuid.clone()),
                _ => None,
            })
            .collect();
        uuids.sort();
        uuids.dedup();
        let db_p = Arc::clone(&db_shared);
        let now_us = chrono::Utc::now().timestamp_micros();
        tokio::task::spawn_blocking(move || {
            db_p.connect()?
                .entities_with_corroborating_mention(&uuids, now_us)
        })
        .await??
    };
    let link_only = |existing: &EntityRow| DedupDecision::Merge {
        existing_uuid: existing.uuid.clone(),
        merged_summary: existing.summary.clone(),
        summary_embedding: None,
    };
    let mut decisions: Vec<Option<DedupDecision>> = Vec::with_capacity(extraction.entities.len());
    // (entity index, pair) for each candidate that survived the veto and still needs a verdict.
    let mut pending: Vec<(usize, DuplicatePair)> = Vec::new();
    for (i, extracted) in extraction.entities.iter().enumerate() {
        if cancel.is_cancelled() {
            note_cancelled(&state);
            return Err(Error::Cancelled);
        }
        let decision = match &phase_b_results[i] {
            PhaseBResult::NameMatch { existing } => {
                // Exact name match — resolve immediately, no dedup-adapter check needed.
                if !extracted.entity_type.is_empty()
                    && extracted.entity_type != "Entity"
                    && !existing.labels.contains(&extracted.entity_type)
                {
                    eprintln!(
                        "liminis-context-graph: entity resolution: type conflict for '{}': \
                         existing labels {:?}, extracted type '{}'",
                        existing.name, existing.labels, extracted.entity_type
                    );
                }
                dedup_paths.exact_name += 1;
                if protected.contains(&existing.uuid) {
                    link_only(existing)
                } else {
                    merge_into(
                        &state,
                        &cancel,
                        &mut merge_state,
                        decisions.len(),
                        existing,
                        &extracted.summary,
                    )
                    .await?
                }
            }
            PhaseBResult::AliasMatch { existing } => {
                // Resolved by an alias (or a merged-away name's survivor): the host or an earlier
                // merge asserted the identity, so the veto, embedding and LLM steps are skipped
                // (#959). Otherwise treated exactly like an exact-name match, origin guard included.
                dedup_paths.alias += 1;
                if protected.contains(&existing.uuid) {
                    link_only(existing)
                } else {
                    merge_into(
                        &state,
                        &cancel,
                        &mut merge_state,
                        decisions.len(),
                        existing,
                        &extracted.summary,
                    )
                    .await?
                }
            }
            PhaseBResult::ShortNameDocumentMatch { existing } => {
                // A first name resolved to the one full name its document already mentions
                // (#973). Treated like an exact-name match — veto, embedding and LLM steps are
                // skipped, the origin guard applies, the summary merges — but no alias is
                // recorded: the lookup is recomputed from the document's live episodes each time.
                dedup_paths.short_name_document += 1;
                if protected.contains(&existing.uuid) {
                    link_only(existing)
                } else {
                    merge_into(
                        &state,
                        &cancel,
                        &mut merge_state,
                        decisions.len(),
                        existing,
                        &extracted.summary,
                    )
                    .await?
                }
            }
            PhaseBResult::AliasAmbiguous => {
                // Two or more entities hold the alias: merging into either would be a guess, and
                // letting the embedding or LLM step choose between them would defeat the rule.
                dedup_paths.alias_ambiguous += 1;
                make_insert_row(i)
            }
            PhaseBResult::EmbeddingCandidate {
                candidate: Some(existing),
                ..
            } => {
                if normalize_name(&existing.name) == normalize_name(&extracted.name) {
                    // Identical normalized names: the same entity, no judgement needed (FR-005).
                    dedup_paths.embedding_merge += 1;
                    if protected.contains(&existing.uuid) {
                        link_only(existing)
                    } else {
                        merge_into(
                            &state,
                            &cancel,
                            &mut merge_state,
                            decisions.len(),
                            existing,
                            &extracted.summary,
                        )
                        .await?
                    }
                } else if protected.contains(&existing.uuid) {
                    // A judged merge on a derived episode's authority alone is refused (FR-010):
                    // keep the extracted entity separate, and skip the judge call entirely.
                    make_insert_row(i)
                } else {
                    pending.push((i, pair_from(existing, extracted)));
                    decisions.push(None);
                    continue;
                }
            }
            PhaseBResult::EmbeddingCandidate {
                candidate: None,
                vetoed,
            } => {
                if *vetoed > 0 {
                    dedup_paths.vetoed += 1;
                }
                make_insert_row(i)
            }
        };
        decisions.push(Some(decision));
    }

    if !pending.is_empty() {
        let pairs: Vec<DuplicatePair> = pending.iter().map(|(_, p)| p.clone()).collect();
        let verdicts = tokio::select! {
            v = state.dedup.judge_batch(&pairs) => v,
            _ = cancel.cancelled() => {
                note_cancelled(&state);
                return Err(Error::Cancelled);
            }
        };
        let llm_mode = state.dedup.mode() == DedupMode::LlmVerified;
        for ((i, _), verdict) in pending.iter().zip(
            verdicts
                .into_iter()
                .chain(std::iter::repeat(DedupVerdict::Unknown)),
        ) {
            let PhaseBResult::EmbeddingCandidate {
                candidate: Some(existing),
                ..
            } = &phase_b_results[*i]
            else {
                unreachable!("pending entries are embedding candidates");
            };
            let extracted = &extraction.entities[*i];
            decisions[*i] = Some(match verdict {
                DedupVerdict::Duplicate => {
                    if llm_mode {
                        dedup_paths.llm_confirmed += 1;
                    } else {
                        dedup_paths.embedding_merge += 1;
                    }
                    merge_into(
                        &state,
                        &cancel,
                        &mut merge_state,
                        *i,
                        existing,
                        &extracted.summary,
                    )
                    .await?
                }
                DedupVerdict::Distinct => {
                    if llm_mode {
                        dedup_paths.llm_rejected += 1;
                    } else {
                        dedup_paths.adapter_rejected += 1;
                    }
                    make_insert_row(*i)
                }
                DedupVerdict::Unknown => {
                    // A legacy per-pair adapter's `Err` lands here too; it is likewise an insert,
                    // but must not be reported as LLM activity while the mode is veto-only.
                    if llm_mode {
                        dedup_paths.llm_unavailable += 1;
                    } else {
                        dedup_paths.adapter_rejected += 1;
                    }
                    make_insert_row(*i)
                }
            });
        }
    }
    let mut decisions: Vec<DedupDecision> = decisions
        .into_iter()
        .map(|d| d.expect("every entity resolved by pass 2"))
        .collect();

    // Re-embed every merged summary that actually changed — one lock-free, cancellable batch
    // (issue #651, FR-005), outside `write_lock` per ADR-0543. Only the latest merge into a uuid
    // carries the embedding; an embedder error fails the chunk (as the pre-lock embedding pass
    // does) rather than leaving a silently stale vector.
    let mut changed: Vec<(usize, &str)> = merge_state
        .values()
        .filter(|(before, running, _)| before != running)
        .map(|(_, running, idx)| (*idx, running.as_str()))
        .collect();
    changed.sort_by_key(|(idx, _)| *idx);
    if !changed.is_empty() {
        let refs: Vec<&str> = changed.iter().map(|(_, s)| *s).collect();
        let embeddings = tokio::select! {
            r = state.embedder.embed_batch(&refs, EmbedRole::Document) => r?,
            _ = cancel.cancelled() => {
                note_cancelled(&state);
                return Err(Error::Cancelled);
            }
        };
        let targets: Vec<(usize, String)> =
            changed.iter().map(|(i, s)| (*i, s.to_string())).collect();
        for ((idx, summary), emb) in targets.into_iter().zip(embeddings) {
            if let DedupDecision::Merge {
                merged_summary,
                summary_embedding,
                ..
            } = &mut decisions[idx]
            {
                *merged_summary = summary;
                *summary_embedding = Some(emb);
            }
        }
    }

    // Capture counts before extraction moves into the Phase C closure. `edges_extracted` is
    // no longer precomputed here — it's now the actual insert count Phase C returns, since
    // Phase C is the sole point that finally resolves or drops an edge (FR-004, FR-005).
    let nodes_extracted = extraction.entities.len();
    // Gates the `edges_reclassified_unclassified` tally below: without this, an edge whose
    // relation_type happens to already be the literal string "UNCLASSIFIED" (e.g. under `open`
    // mode, where the strict-mode reclassify filter never runs) would be miscounted as a
    // strict-mode reclassification. Captured now since `ontology_ref` isn't 'static and can't
    // move into the spawn_blocking closure.
    // The strict relation filter only runs when some relation type is extractable (#637).
    let is_strict_mode = ontology_ref.is_some_and(|o| {
        o.mode == OntologyMode::Strict && o.extractable_relation_types().next().is_some()
    });

    // Which entities Phase B already counted as `alias_ambiguous`, so the commit-time re-check does
    // not count the same alias-only ambiguity a second time (#1005).
    let alias_ambiguous_at_b: Vec<bool> = phase_b_results
        .iter()
        .map(|r| matches!(r, PhaseBResult::AliasAmbiguous))
        .collect();

    // The endpoint direction check (#816) runs in Phase C, whose closure is 'static: hand it an
    // owned ontology, and only when some relation declares a signature or inverse alias.
    let direction_onto: Option<crate::ontology::Ontology> =
        ontology_ref.filter(|o| o.has_direction_info()).cloned();
    // The literal-object checks (#950) consult per-relation `literal_object` / `literal_target`;
    // hand Phase C the ontology only when some relation deviates from the default.
    let literal_onto: Option<crate::ontology::Ontology> = ontology_ref
        .filter(|o| {
            literal_object_mode
                && o.relation_types
                    .iter()
                    .any(|r| !r.literal_object || r.literal_target)
        })
        .cloned();

    // ── Phase C: commit under write lock ─────────────────────────────────────
    let episode_uuid = uuid::Uuid::new_v4().to_string();
    let ep_uuid = episode_uuid.clone();
    let name_owned = name.to_string();
    let body_owned = body.to_string();
    let source_owned = source.to_string();
    let source_desc_owned = source_description.to_string();
    let ref_time_owned = reference_time.to_string();
    let gid_owned = group_id.to_string();
    let supersede_policy = opts.supersede;
    let doc_id_owned = opts.doc_id;
    let chunk_guard = opts.guard_chunk_collision;
    let write_path_stamp = opts.write_path.as_str();
    let document_stamp = opts.document;
    let extraction_fingerprint_stamp = extraction_fingerprint;
    let source_file_stamp = opts.source_file.filter(|s| !s.is_empty());
    // Source identity (issue #853): the chunk ID is this episode's name.
    let chunk_id_stamp = source_file_stamp.as_ref().map(|_| name.to_string());
    let chunk_name_for_supersede = name.to_string();
    // `attributes` is expected to already be a serialized JSON object (handlers.rs's
    // `attributes_param_to_string` guarantees this for the two IPC entry points), but
    // `add_episode` is a public library function — an internal/library caller passing `""` or
    // other non-JSON-object text would otherwise violate `EpisodicRow.attributes`'s documented
    // invariant of always being a parseable JSON object string. Normalize here so the invariant
    // holds regardless of caller (Copilot review, issue #528).
    let attributes_owned = match serde_json::from_str::<serde_json::Value>(attributes.trim()) {
        Ok(serde_json::Value::Object(_)) => attributes.to_string(),
        _ => "{}".to_string(),
    };
    let db_c = state.db.load_full().ok_or_else(|| {
        let reason = state
            .degraded_reason
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_else(|| "unknown".to_string());
        Error::DbUnavailable(reason)
    })?;

    let state_c = Arc::clone(&state);
    let gid_wal = gid_owned.clone();
    // Guard stays in async scope; spawn_blocking completes while it is held.
    // tokio::sync::RwLockWriteGuard is not 'static so it cannot move into the closure.
    // Cancellation is checked here — once the write guard is acquired the commit runs to
    // completion (FR-003: Phase C must not be torn mid-write).
    // `biased;` with the lock arm first: once the lock is obtainable the commit proceeds, so
    // "commit has started" is deterministic and a ready lock beats a ready cancel (issue #861).
    if let Some(cell) = &opts.phase {
        cell.set("awaiting_write_lock");
    }
    let _write_guard = tokio::select! {
        biased;
        g = state.write_lock.write() => g,
        _ = cancel.cancelled() => {
            note_cancelled(&state);
            return Err(Error::Cancelled);
        }
    };
    // The `commit` frame is sent only once the write lock is held: it means "the commit has
    // started and will finish whatever the client does". A request still waiting for the lock
    // behind another writer has not committed and is still cancellable (issue #861).
    enter_phase(&opts.phase, &opts.progress, "commit");
    // Re-run the D1 guard now that the write lock is held (issue #616). The check at the top ran
    // before extraction, lock-free; a `knowledge_delete_by_group` / `knowledge_clear_all` that
    // completed in between removed this group's stamp and dropped its cached ontology. Without
    // this, Phase C would write identity-kind entities with no stamp, and the next resolve would
    // falsely refuse the group though its ontology never changed. After such a purge the group
    // has no carriers, so this re-stamps; otherwise it is a cache hit.
    state.check_identity(group_id)?;
    // One service-clock instant for the whole commit (issue #705): it is the new episode's and
    // every new edge's `ingested_at` *and* the `superseded_at` of the episodes this ingest
    // supersedes, so the old facts lose belief at the very instant the new ones gain it — no gap
    // and no overlap (SC-003). ADR-0673's stamp-only-when-empty rule allows pre-stamping. Taken
    // *after* the write lock is acquired so commit order and instant order agree: a concurrent
    // resubmit that commits second can never supersede an episode at an instant before that
    // episode's own `ingested_at`.
    let commit_instant = crate::db::ingested_at_or_now("");
    let (
        edges_inserted,
        edges_dropped_unresolvable,
        edges_reclassified_unclassified,
        dropped_edges,
        edges_dropped_self_loop,
        superseded_episode_uuids,
        left_alone_episode_uuids,
        edges_swapped,
        edges_signature_mismatch,
        edges_literal_object,
        edges_suspected_misattachment,
        edges_literal_repointed,
        edges_literal_misattached,
        edges_group_collapsed,
        edges_group_flagged,
        commit_rebind,
        commit_rebind_ambiguous,
        edges_endpoint_duplicate_tie,
    ) = tokio::task::spawn_blocking(
            move || -> Result<PhaseCOutcome, Error> {
        let conn = db_c.connect()?;
        // Authoritative origin guards (issue #752): every refusal precedes the first mutation, so
        // a refused ingest writes nothing (lbug auto-commits per statement, ADR-0705).
        if guard_needed(origin, doc_id_owned.as_deref(), chunk_guard) {
            check_origin_guards(
                &conn,
                &chunk_name_for_supersede,
                &gid_owned,
                origin,
                doc_id_owned.as_deref(),
                chunk_guard,
            )?;
        }
        let mut edges_inserted = 0usize;
        let mut edges_dropped_unresolvable = 0usize;
        let mut edges_dropped_self_loop = 0usize;
        let mut dropped_edges: Vec<DroppedEdgeDetail> = Vec::new();
        // Authoritative count of edges persisted with `relation_type = UNCLASSIFIED` (FR-005) —
        // taken here, not in the pre-lock strict-mode pass above, so an edge that was marked
        // reclassified but then dropped as self-referential or unresolvable is never counted.
        let mut edges_reclassified_unclassified = 0usize;
        // Endpoint direction check tallies (#816) and the per-call endpoint-label cache: one
        // read per unique endpoint, from the stored row (authoritative after dedup merges and
        // for endpoints persisted by an earlier ingest).
        let mut edges_swapped = 0usize;
        let mut edges_signature_mismatch = 0usize;
        // #823 tallies: sanctioned literal-object self-loops, and value facts on an edge whose
        // text does not name both endpoints (marked, never dropped).
        let mut edges_literal_object = 0usize;
        let mut edges_suspected_misattachment = 0usize;
        let mut edges_literal_repointed = 0usize;
        let mut edges_literal_misattached = 0usize;
        // #957 tallies: group-clique edges dropped (every participant has a fallback edge) and
        // stored-but-flagged (some participant lacks one).
        let mut edges_group_collapsed = 0usize;
        let mut edges_group_flagged = 0usize;
        // #1005: edges stored on an endpoint tie-broken among same-kind duplicates.
        let mut edges_endpoint_duplicate_tie = 0usize;
        let mut label_cache: std::collections::HashMap<String, Option<Vec<String>>> =
            std::collections::HashMap::new();

        // Commit-time re-resolution (#1005): before the first insert, rewrite any `Insert` a
        // concurrently committed entity now covers into a `Merge` onto that entity.
        let (commit_rebind, commit_rebind_ambiguous) = apply_commit_rebind(
            &conn,
            &gid_owned,
            &extraction.entities,
            &entity_kinds,
            &summary_embeddings,
            &alias_ambiguous_at_b,
            origin,
            &mut decisions,
        )?;

        // Apply dedup decisions → collect entity UUIDs
        let mut entity_uuids: Vec<String> = Vec::with_capacity(decisions.len());
        for decision in decisions {
            match decision {
                DedupDecision::Merge {
                    existing_uuid,
                    merged_summary,
                    summary_embedding,
                } => {
                    // `summary` and `summary_embedding` go in ONE statement (issue #651): the
                    // logged WAL template then names `$summary_embedding`, `log_mutation` strips
                    // the vector, and replay recomputes it from the co-located `summary`
                    // (ADR-0526) — so a rebuilt database embeds exactly what this one does.
                    if let Some(emb) = summary_embedding {
                        conn.exec_params(
                            "MATCH (e:Entity {uuid: $uuid}) \
                             SET e.summary = $summary, e.summary_embedding = $summary_embedding",
                            serde_json::json!({
                                "uuid": &existing_uuid,
                                "summary": &merged_summary,
                                "summary_embedding": emb,
                            }),
                        )?;
                    }
                    entity_uuids.push(existing_uuid);
                }
                DedupDecision::Insert { row } => {
                    let uuid = row.uuid.clone();
                    conn.insert_entity(&row)?;
                    entity_uuids.push(uuid);
                }
            }
        }

        // name→uuid map for edge endpoint resolution. Keys use `prompts::normalize_name` (control
        // -char strip + trim + lowercase) — the same normalization a name gets before it reaches
        // the model — so neither a batch-internal case mismatch (#209) nor a control character
        // in the original entity name causes a genuine batch-local match to fall through to the
        // global fallback unnecessarily.
        //
        // Multi-kind (issue #616): edges carry names only, so a name can map to one entity per
        // kind in this batch (e.g. a `Person` "Aurora" and a default-kind "Aurora"). Within one
        // kind a later duplicate replaces the earlier (the pre-#616 behaviour); across kinds the
        // name is *ambiguous* and the edge is dropped rather than guessed at (#414 / ADR-0615).
        let mut name_to_uuid: std::collections::HashMap<String, Vec<(String, String)>> =
            std::collections::HashMap::new();
        for (i, e) in extraction.entities.iter().enumerate() {
            let slot = name_to_uuid.entry(normalize_name(&e.name)).or_default();
            match slot.iter_mut().find(|(k, _)| *k == entity_kinds[i]) {
                Some(existing) => existing.1 = entity_uuids[i].clone(),
                None => slot.push((entity_kinds[i].clone(), entity_uuids[i].clone())),
            }
        }

        // Every entity of this episode as (extracted name, resolved uuid): the candidate pool
        // for re-pointing a literal-object self-loop (#950). Two names that dedup-merged share
        // a uuid and read as one entity's name and alias.
        let episode_entities: Vec<(&str, &str)> = extraction
            .entities
            .iter()
            .zip(entity_uuids.iter())
            .map(|(e, u)| (e.name.as_str(), u.as_str()))
            .collect();

        let mut scan_cache: std::collections::HashMap<String, EndpointResolution> =
            std::collections::HashMap::new();
        // Stored-graph endpoint names (keyed like `scan_cache`) resolved by the same-kind
        // duplicate tie-break (#1005); read by the edge loop to count `edges_endpoint_duplicate_tie`.
        let tied_names: std::cell::RefCell<std::collections::HashSet<String>> =
            std::cell::RefCell::new(std::collections::HashSet::new());
        let mut resolve_via_scan = |raw_name: &str| -> Result<EndpointResolution, Error> {
            let key = raw_name.trim().to_lowercase();
            if let Some(cached) = scan_cache.get(&key) {
                return Ok(cached.clone());
            }
            let (resolution, tied) =
                resolve_stored_endpoint(&conn, raw_name, &gid_owned, &endpoint_kinds)?;
            if tied {
                tied_names.borrow_mut().insert(key.clone());
            }
            scan_cache.insert(key, resolution.clone());
            Ok(resolution)
        };
        // Resolves one edge endpoint: this batch first, then the persisted graph.
        let mut resolve_endpoint = |raw_name: &str| -> Result<EndpointResolution, Error> {
            match name_to_uuid.get(&normalize_name(raw_name)).map(Vec::as_slice) {
                Some([(_, uuid)]) => Ok(EndpointResolution::Found(uuid.clone())),
                Some(several) if several.len() > 1 => Ok(EndpointResolution::Ambiguous),
                _ => resolve_via_scan(raw_name),
            }
        };

        // Group-statement pre-pass (#957, ADR-0957). Ontology mode only. Runs on the edges as
        // extracted and endpoint-resolved — before the loop's swap / re-point / signature
        // mutations, none of which change an unordered endpoint pair or drop an edge — so the
        // verdict for every edge is fixed independent of loop order. Unresolvable, ambiguous and
        // self-loop edges take no part: they are neither clique members nor fallbacks.
        let group_verdicts = if literal_object_mode {
            let mut group_edges: Vec<crate::group_statement::GroupEdge> = Vec::new();
            for (i, edge) in extraction.edges.iter().enumerate() {
                let src = resolve_endpoint(&edge.source_name)?.into_uuid();
                let dst = resolve_endpoint(&edge.target_name)?.into_uuid();
                if let (Some(a), Some(b)) = (src, dst) {
                    if a != b {
                        group_edges.push(crate::group_statement::GroupEdge {
                            idx: i,
                            a,
                            b,
                            relation: edge.relation_type.clone(),
                            fact: edge.fact.clone(),
                        });
                    }
                }
            }
            crate::group_statement::detect(&group_edges)
        } else {
            crate::group_statement::GroupVerdicts::default()
        };

        // Insert relationship edges. This is the sole, authoritative point at which an edge's
        // endpoints are finally resolved or the edge is dropped (FR-003, FR-005) — pre-lock,
        // above, only salvage-rewrites an off-list endpoint name; it never drops for endpoint
        // reasons (except the always-correct self-referential case).
        for (i, edge) in extraction.edges.iter().enumerate() {
            // An endpoint absent from this batch's name→uuid map may still resolve against the
            // persisted Entity table (e.g. a recurring hub entity created in an earlier ingest
            // batch, or salvage-rewritten pre-lock above to a name this batch doesn't itself
            // contain) (FR-002, FR-003).
            //
            // Endpoint-authority resolution (issue #283/#221): a `lookup_key` miss here must not
            // be trusted as "doesn't exist" — see `get_entity_by_name_ci_with_scan_fallback`'s
            // doc comment. `resolve_via_scan` above bounds this loop to at most one scan per
            // unique unresolved name in the batch, for both hits (also self-healed via a
            // `lookup_key` write for future requests) and misses (memoized only for this pass,
            // since there's nothing to persist for a name that doesn't exist).
            let src_res = resolve_endpoint(&edge.source_name)?;
            let dst_res = resolve_endpoint(&edge.target_name)?;
            let ambiguous = src_res == EndpointResolution::Ambiguous
                || dst_res == EndpointResolution::Ambiguous;
            let src_uuid = src_res.into_uuid();
            let dst_uuid = dst_res.into_uuid();
            let (src_uuid, dst_uuid) = match (src_uuid, dst_uuid) {
                (Some(s), Some(d)) => (s, d),
                (src, dst) => {
                    if ambiguous {
                        eprintln!(
                            "liminis-context-graph: dropping edge at commit, ambiguous endpoint (same name under more than one kind): '{}' → '{}'",
                            edge.source_name, edge.target_name
                        );
                    }
                    eprintln!(
                        "liminis-context-graph: dropping edge at commit, unresolvable endpoint: '{}' → '{}' (src_resolved={}, dst_resolved={})",
                        edge.source_name, edge.target_name, src.is_some(), dst.is_some()
                    );
                    edges_dropped_unresolvable += 1;
                    let unresolved_endpoint = match (src.is_some(), dst.is_some()) {
                        (false, false) => UnresolvedEndpoint::Both,
                        (false, true) => UnresolvedEndpoint::Source,
                        (true, false) => UnresolvedEndpoint::Target,
                        (true, true) => unreachable!("both endpoints resolved is not a drop"),
                    };
                    dropped_edges.push(DroppedEdgeDetail {
                        source_name: edge.source_name.clone(),
                        target_name: edge.target_name.clone(),
                        relation_type: edge.relation_type.clone(),
                        fact: edge.fact.clone(),
                        unresolved_endpoint,
                    });
                    continue;
                }
            };
            // UUID-level self-loop guard (issue #666): two differently named endpoints can
            // resolve to one entity (dedup merges, salvage), which the name-level filters above
            // cannot see. Counted separately from unresolvable drops (ADR-0051's
            // one-`dropped_edges`-entry-per-unresolvable-drop contract is unchanged).
            //
            // Exception (#823, ADR-0823): under an ontology, an edge the model emitted with one
            // name on both ends is the sanctioned literal-object form — a literal-valued fact
            // about that entity — and is stored as a self-loop. Differently named endpoints that
            // collapse onto one UUID are still the #666 error and are dropped.
            let literal_object = literal_object_mode
                && src_uuid == dst_uuid
                && normalize_name(&edge.source_name) == normalize_name(&edge.target_name);
            if src_uuid == dst_uuid && !literal_object {
                eprintln!(
                    "liminis-context-graph: dropping edge at commit, endpoints resolve to the same entity ({}): '{}' → '{}'",
                    src_uuid, edge.source_name, edge.target_name
                );
                edges_dropped_self_loop += 1;
                continue;
            }
            // Group clique (#957): collapsed edges are never written (so never WAL-logged) and,
            // like the other counted drops, carry no `dropped_edges` entry.
            let group_verdict = group_verdicts.get(i);
            if group_verdict == crate::group_statement::GroupVerdict::Collapse {
                edges_group_collapsed += 1;
                continue;
            }
            let group_flagged = group_verdict == crate::group_statement::GroupVerdict::Flag;
            // Endpoint direction check (#816, ADR-0816): after the relation type is resolved and
            // both endpoints are known, before the edge is written. Never drops an edge.
            let (mut src_uuid, mut dst_uuid) = (src_uuid, dst_uuid);
            let (mut src_name, mut dst_name) = (&edge.source_name, &edge.target_name);
            let mut signature_mismatch = false;
            // Literal-object storage check (#950, ADR-0950): a self-loop whose fact names
            // another entity of the episode is re-pointed at it (then oriented like any
            // two-entity edge below); one that names several, or sits on a relation that
            // refuses literal objects with nowhere to go, is kept but flagged.
            let mut literal_object = literal_object;
            let mut rel_type: Option<String> = edge.relation_type.clone();
            let mut original_rel: Option<String> = edge.original_relation_type.clone();
            let mut repointed_from_literal = false;
            let mut literal_flagged = false;
            let repoint_name: String;
            if literal_object {
                let cands = crate::literal::literal_candidates(
                    &edge.fact,
                    &edge.source_name,
                    &src_uuid,
                    &episode_entities,
                );
                match cands.len() {
                    1 => {
                        eprintln!(
                            "liminis-context-graph: literal-object self-loop on '{}' re-pointed to '{}': fact names another entity",
                            edge.source_name, cands[0].name
                        );
                        dst_uuid = cands[0].uuid.clone();
                        repoint_name = cands[0].name.clone();
                        dst_name = &repoint_name;
                        literal_object = false;
                        repointed_from_literal = true;
                        edges_literal_repointed += 1;
                    }
                    0 => {
                        let refused = literal_onto.as_ref().filter(|o| {
                            rel_type
                                .as_deref()
                                .is_some_and(|l| !o.relation_allows_literal_object(l))
                        });
                        if let Some(onto) = refused {
                            match onto.literal_target_relation() {
                                Some(target) => {
                                    if original_rel.is_none() {
                                        original_rel = rel_type.clone();
                                    }
                                    rel_type = Some(target.name.clone());
                                }
                                None => literal_flagged = true,
                            }
                        }
                    }
                    _ => {
                        literal_flagged = true;
                    }
                }
            }
            // A self-loop has no direction to check: swapping is meaningless, and marking it
            // would trade a misattachment for a spurious `signature_mismatch` (#823).
            if let Some(onto) = direction_onto.as_ref().filter(|_| !literal_object) {
                let rt_def = rel_type
                    .as_deref()
                    .map(normalize_relation_type)
                    // Assert-only (`extract: false`) types are never reoriented (#637).
                    .and_then(|n| onto.extractable_relation_types().find(|r| r.name == n));
                if let Some(rt_def) = rt_def {
                    let mut types_of = |uuid: &str| -> Result<Option<Vec<String>>, Error> {
                        if !label_cache.contains_key(uuid) {
                            let labels = conn.get_entity_labels(uuid)?;
                            label_cache.insert(
                                uuid.to_string(),
                                labels.and_then(|l| crate::direction::endpoint_types(onto, &l)),
                            );
                        }
                        Ok(label_cache[uuid].clone())
                    };
                    let src_types = types_of(&src_uuid)?;
                    let dst_types = types_of(&dst_uuid)?;
                    match crate::direction::check_orientation(
                        onto,
                        rt_def,
                        src_types.as_deref(),
                        dst_types.as_deref(),
                    ) {
                        crate::direction::Orientation::Swap => {
                            eprintln!(
                                "liminis-context-graph: ontology: swapping edge '{}' → '{}' ({}): endpoints fit the declared signature only when reversed",
                                edge.source_name, edge.target_name, rt_def.name
                            );
                            std::mem::swap(&mut src_uuid, &mut dst_uuid);
                            std::mem::swap(&mut src_name, &mut dst_name);
                            edges_swapped += 1;
                        }
                        crate::direction::Orientation::Mismatch => {
                            signature_mismatch = true;
                            edges_signature_mismatch += 1;
                        }
                        crate::direction::Orientation::Keep | crate::direction::Orientation::Skip => {}
                    }
                }
            }
            // Ingest-time misattachment diagnostic (#823 FR-007): a literal-valued fact on an edge
            // between two entities whose text does not name both of them. Marked, never dropped.
            let heuristic_misattachment = !literal_object
                && crate::literal::is_suspected_misattachment(&edge.fact, src_name, dst_name);
            let suspected_misattachment = heuristic_misattachment || literal_flagged;
            if literal_object {
                edges_literal_object += 1;
            }
            if literal_flagged {
                eprintln!(
                    "liminis-context-graph: literal-object self-loop on '{}' flagged as suspected misattachment ({})",
                    src_name,
                    rel_type.as_deref().unwrap_or("?")
                );
                edges_literal_misattached += 1;
            }
            if heuristic_misattachment {
                eprintln!(
                    "liminis-context-graph: suspected misattachment: '{}' → '{}': fact states a value but does not name both endpoints",
                    src_name, dst_name
                );
                edges_suspected_misattachment += 1;
            }
            // FR-011: record whether `valid_at` came from the text or defaulted to the episode's
            // reference time — the fallback was silent before.
            let llm_valid_at = validate_llm_timestamp(edge.valid_at.clone());
            let valid_at_source = if llm_valid_at.is_some() {
                "text"
            } else {
                "reference_time"
            };
            conn.insert_relates_to_edge(&RelatesToEdge {
                ingested_at: commit_instant.clone(),
                uuid: uuid::Uuid::new_v4().to_string(),
                name: format!("{} → {}", src_name, dst_name),
                source_node_uuid: src_uuid,
                target_node_uuid: dst_uuid,
                group_id: gid_owned.clone(),
                fact: edge.fact.clone(),
                fact_embedding: fact_embeddings[i].clone(),
                created_at: ref_time_owned.clone(),
                valid_at: llm_valid_at.or_else(|| Some(ref_time_owned.clone())),
                invalid_at: validate_llm_timestamp(edge.invalid_at.clone()),
                attributes: {
                    let mut attrs = serde_json::Map::new();
                    if let Some(orig) = &original_rel {
                        attrs.insert("original_relation_type".to_string(), orig.clone().into());
                    }
                    if repointed_from_literal {
                        attrs.insert("repointed_from_literal".to_string(), true.into());
                    }
                    if signature_mismatch {
                        attrs.insert("signature_mismatch".to_string(), true.into());
                    }
                    if literal_object {
                        attrs.insert("literal_object".to_string(), true.into());
                    }
                    if suspected_misattachment {
                        attrs.insert("suspected_misattachment".to_string(), true.into());
                    }
                    if group_flagged {
                        attrs.insert("group_statement".to_string(), true.into());
                    }
                    serde_json::Value::Object(attrs).to_string()
                },
                relation_type: rel_type.clone(),
                episode_uuids: vec![],
                source_descriptions: vec![],
                // FR-005: the producing episode (exactly one — edges are not deduplicated).
                episodes: vec![ep_uuid.clone()],
                warrant: None,
                valid_at_source: Some(valid_at_source.to_string()),
            })?;
            edges_inserted += 1;
            // #1005: an endpoint outside this batch that the stored graph holds more than once
            // under one kind was tie-broken, not dropped; count the edge once.
            if [&edge.source_name, &edge.target_name].iter().any(|n| {
                !name_to_uuid.contains_key(&normalize_name(n))
                    && tied_names.borrow().contains(&n.trim().to_lowercase())
            }) {
                edges_endpoint_duplicate_tie += 1;
            }
            if group_flagged {
                edges_group_flagged += 1;
            }
            // Open mode only reclassifies `extract: false` labels (#637), which always set
            // `original_relation_type`; a literal "UNCLASSIFIED" from the extractor never does.
            if (is_strict_mode || original_rel.is_some()) && rel_type.as_deref() == Some(UNCLASSIFIED)
            {
                edges_reclassified_unclassified += 1;
            }
        }

        // Insert episodic node
        conn.insert_episodic(&EpisodicRow {
            ingested_at: commit_instant.clone(),
            uuid: ep_uuid.clone(),
            name: name_owned,
            group_id: gid_owned.clone(),
            created_at: ref_time_owned.clone(),
            source: source_owned,
            source_description: source_desc_owned,
            content: body_owned,
            content_embedding,
            valid_at: ref_time_owned.clone(),
            entity_edges: entity_uuids.clone(),
            attributes: attributes_owned.clone(),
            doc_id: doc_id_owned,
            origin: Some(origin.as_str().to_string()),
            write_path: Some(write_path_stamp.to_string()),
            // Document mode (issue #785): written pending — `revision_committed_at` stays NULL
            // until the revision's commit step, so belief ignores the episode until then.
            revision_id: document_stamp.as_ref().map(|d| d.revision_id.clone()),
            byte_start: document_stamp.as_ref().map(|d| d.byte_start),
            byte_end: document_stamp.as_ref().map(|d| d.byte_end),
            heading_path: document_stamp.as_ref().map(|d| d.heading_path.clone()),
            chunk_hash: document_stamp.as_ref().map(|d| d.chunk_hash.clone()),
            source_file: source_file_stamp,
            chunk_id: chunk_id_stamp,
            extraction_fingerprint: extraction_fingerprint_stamp,
            ..Default::default()
        })?;

        // Insert MENTIONS edges
        for entity_uuid in &entity_uuids {
            conn.insert_mentions_edge(&MentionsEdge {
                episodic_uuid: ep_uuid.clone(),
                entity_uuid: entity_uuid.clone(),
                group_id: gid_owned.clone(),
            })?;
        }

        // Supersede the chunk's earlier episodes (issue #705, FR-003) — last, so every unit of
        // this ingest (extraction, dedup, edges, episode, MENTIONS) has already succeeded; any
        // earlier `?` returns before this point and the old episodes stay live (belief ends late,
        // never wrongly). The statements land in the same `wal_flush_chunk` as the new episode, so
        // the pair is atomic in the WAL. Scoped to this group; excludes the new episode itself.
        //
        // Only episodes this handler can attribute to its own prior writes are superseded
        // (issue #292, ADR-0292): `write_path` NULL (legacy) or `chunk`. A same-named episode
        // written by another path is left alone and logged; the new episode is still inserted, so
        // the outcome is a normal fresh ingest, never an error.
        let mut superseded_episode_uuids: Vec<String> = Vec::new();
        let mut left_alone_episode_uuids: Vec<String> = Vec::new();
        if let SupersedePolicy::ReviseChunk { keep } = &supersede_policy {
            let mut exclude = keep.clone();
            exclude.push(ep_uuid.clone());
            let lineage = conn.live_chunk_lineage_for_chunk(
                &chunk_name_for_supersede,
                &gid_owned,
                &exclude,
                &commit_instant,
            )?;
            conn.supersede_episodes_by_uuids(
                &lineage.eligible,
                &commit_instant,
                Some(&ep_uuid),
                "revision",
            )?;
            superseded_episode_uuids = lineage.eligible;
            for (uuid, source_description) in lineage.left_alone {
                eprintln!(
                    "liminis-context-graph: WARN chunk {chunk_name_for_supersede:?} (group \
                     {gid_owned:?}): left same-named episode {uuid} alone (source_description \
                     {source_description:?}) — not written by knowledge_process_chunk, so a chunk \
                     ingest will not supersede it"
                );
                left_alone_episode_uuids.push(uuid);
            }
        }

        let flushed = wal_exec::wal_flush_chunk(&state_c, &gid_wal, conn.drain_mutations());
        // Advance this group's persisted WAL position (issue #353, FR-002; made per-group by
        // issue #378; generation-scoped by issue #387) after the WAL flush, which itself runs
        // after every graph mutation above already committed individually (lbug auto-commits per
        // statement; this codebase reserves explicit transactions for replay's flush_batch
        // only). Writing here — strictly after both the graph commit and the WAL flush — is the
        // write-after-commit mechanism FR-003 requires: a crash before this point leaves
        // applied_seq trailing what's actually committed (safe, redoes a little work on resume),
        // never ahead of it (which would skip committed-but-unrecorded mutations). Non-fatal: a
        // missed write only means applied_seq stays stale, not that the chunk's mutations are
        // lost. The generation persisted alongside it is the writer's own cached value (read once
        // at construction, not a fresh disk read), so this highest-frequency write path pays no
        // extra filesystem I/O.
        if let Some((seq, generation)) = flushed {
            // issue #440 FR-007: this chunk's content_embedding/name_embedding values were just
            // computed by state_c's running embedder above — record that identity alongside
            // applied_seq/generation so embedding_model_status observes a live-ingest-only
            // group's identity too, not only a group that has been explicitly rebuilt.
            let embedding_identity = crate::embedding_cache::EmbeddingIdentity {
                model: state_c.embedding_model.clone(),
                dim: state_c.embedder.dim() as i64,
                doc_prefix: state_c.embedder.instructions().document_prefix,
            };
            // `_live`: never silently re-stamps a recorded, different document prefix (#790).
            if let Err(e) = conn.set_wal_position_live(
                &gid_wal,
                seq,
                generation.as_deref(),
                &embedding_identity,
            ) {
                eprintln!(
                    "liminis-context-graph: add_episode: failed to persist applied_seq={seq} (non-fatal): {e}"
                );
            }
        }

        Ok((
            edges_inserted,
            edges_dropped_unresolvable,
            edges_reclassified_unclassified,
            dropped_edges,
            edges_dropped_self_loop,
            superseded_episode_uuids,
            left_alone_episode_uuids,
            edges_swapped,
            edges_signature_mismatch,
            edges_literal_object,
            edges_suspected_misattachment,
            edges_literal_repointed,
            edges_literal_misattached,
            edges_group_collapsed,
            edges_group_flagged,
            commit_rebind,
            commit_rebind_ambiguous,
            edges_endpoint_duplicate_tie,
        ))
            },
        )
        .await??;
    dedup_paths.commit_rebind += commit_rebind;
    dedup_paths.commit_rebind_ambiguous += commit_rebind_ambiguous;
    // The write lock stays held through the sidecar/drift block below (issue #627): it makes the
    // `reloaded_since_extraction` check and the sidecar write atomic with respect to
    // `knowledge_reload_ontology`, which takes the same lock. Dropping it first would let a reload
    // land between the check and the write and have this episode's stale hash overwrite it.

    // After a successful DB commit, persist the current ontology hash to `.lcg/ontology-hash.json`
    // and clear the drift flag. Errors are non-fatal — a missed write means drift stays reported
    // until the next successful ingest.
    if let Some(ref root) = state.workspace_root {
        let ontology_ref = state.ontology.as_deref();
        if let Err(e) = ontology_sidecar::write_sidecar(root, ontology_ref) {
            eprintln!(
                "liminis-context-graph: ontology-sidecar: failed to update {:?}: {} — drift indicator may persist",
                root, e
            );
        } else if let Ok(mut guard) = state.ontology_drift.lock() {
            *guard = OntologyDriftState::default();
        }

        // Per-group clear (issue #451, FR-009): "Recreate + re-ingest" (the documented
        // remediation, User Story 5's own example) routes through add_episode, not just
        // handle_rebuild_from_wal — extend the clear to this group specifically, using the same
        // resolved ontology (`resolved_ontology`, Phase A above) that just guided this episode's
        // extraction, so the recorded hash matches what the DB now actually reflects.
        //
        // Skipped when a `knowledge_reload_ontology` (issue #627) swapped the group's cached
        // ontology between Phase A and here: recording this episode's (now stale) hash would
        // overwrite the reloaded ontology's sidecar and clear its drift. The episode's own
        // entities stay typed by the ontology it was extracted under.
        let reloaded_since_extraction = state
            .cached_ontology_hash(group_id)
            .is_some_and(|h| h != crate::ontology::content_hash(resolved_ontology.as_deref()));
        if reloaded_since_extraction {
            eprintln!(
                "liminis-context-graph: ontology-sidecar: group {group_id:?} ontology was reloaded during this episode's extraction — not recording the stale ontology hash"
            );
        } else if let Err(e) =
            ontology_sidecar::write_group_sidecar(root, group_id, resolved_ontology.as_deref())
        {
            eprintln!(
                "liminis-context-graph: ontology-sidecar: failed to update group sidecar for {:?}: {} — drift indicator may persist",
                group_id, e
            );
        } else {
            state.clear_group_drift(group_id, resolved_ontology.clone());
        }
    }
    drop(_write_guard);

    // Publish the ontology that guided this episode's extraction as a sidecar in the group's own
    // WAL directory (FR-007) — travels automatically under the existing whole-directory publish
    // contract (see docs/operations.md). The vocabulary fields are documentation only (FR-008):
    // they never govern a consumer's extraction, validation, canonicalization, or reprocessing.
    // The one field a rebuild reads back is `identity_types` (#776), used to restore a missing
    // identity-set stamp. Best-effort like the workspace sidecar write above: a missed write only
    // loses that restore baseline (the kind-aware D1 check still covers it), never replay (FR-009).
    if let Some(root) = state.wal_root.as_deref() {
        match crate::wal_group::group_wal_dir(root, group_id) {
            Ok(gid_dir) => {
                if let Err(e) = ontology_sidecar::write_wal_ontology_sidecar(&gid_dir, ontology_ref)
                {
                    eprintln!(
                        "liminis-context-graph: ontology-sidecar: failed to write published ontology sidecar for group {group_id:?} at {:?}: {} — documentation only, replay unaffected",
                        gid_dir, e
                    );
                }
            }
            Err(e) => {
                eprintln!(
                    "liminis-context-graph: ontology-sidecar: cannot resolve WAL directory for group {group_id:?}: {e} — skipping published ontology sidecar"
                );
            }
        }
    }

    Ok(AddEpisodeResult {
        episode_uuid,
        nodes_extracted,
        edges_extracted: edges_inserted,
        edges_dropped_unresolvable,
        edges_endpoint_duplicate_tie,
        edges_dropped_self_loop,
        dropped_edges,
        edges_reclassified_unclassified,
        edges_swapped,
        edges_signature_mismatch,
        edges_literal_object,
        edges_literal_repointed,
        edges_literal_misattached,
        edges_group_collapsed,
        edges_group_flagged,
        edges_suspected_misattachment,
        entities_reclassified_unclassified,
        entities_dropped_malformed,
        entities_dropped_source_id,
        edges_dropped_malformed,
        dedup_paths,
        superseded_episode_uuids,
        left_alone_episode_uuids,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extraction_counters_default_is_all_zero() {
        let v = serde_json::to_value(ExtractionCounters::default()).unwrap();
        let obj = v.as_object().unwrap();
        assert_eq!(obj.len(), 17);
        for (k, val) in obj {
            if k == "dedup_paths" {
                let d = val.as_object().unwrap();
                assert_eq!(d.len(), 15);
                assert!(d.values().all(|x| x == 0), "{k}");
            } else {
                assert_eq!(val, 0, "{k}");
            }
        }
    }

    /// #976: summing is defined once on the counter types. Adding a field to
    /// `DedupPathCounts` or `ExtractionCounters` fails to compile in the exhaustive `AddAssign`
    /// destructure until it is summed there; document ingest needs no edit.
    #[test]
    fn extraction_counters_add_assign_sums_per_key() {
        let mut a = ExtractionCounters {
            edges_literal_repointed: 1,
            edges_group_collapsed: 2,
            dedup_paths: DedupPathCounts {
                short_name: 1,
                short_name_document: 4,
                alias: 3,
                ..Default::default()
            },
            ..Default::default()
        };
        let b = ExtractionCounters {
            edges_literal_repointed: 4,
            edges_dropped_malformed: 7,
            dedup_paths: DedupPathCounts {
                short_name: 2,
                short_name_document: 1,
                exact_name: 5,
                ..Default::default()
            },
            ..Default::default()
        };
        a += b;
        assert_eq!(a.edges_literal_repointed, 5);
        assert_eq!(a.edges_group_collapsed, 2);
        assert_eq!(a.edges_dropped_malformed, 7);
        assert_eq!(a.dedup_paths.short_name, 3);
        assert_eq!(a.dedup_paths.short_name_document, 5);
        assert_eq!(a.dedup_paths.alias, 3);
        assert_eq!(a.dedup_paths.exact_name, 5);
    }

    fn doc_row(uuid: &str, name: &str, labels: &[&str]) -> EntityRow {
        EntityRow {
            uuid: uuid.to_string(),
            name: name.to_string(),
            kind: crate::types::DEFAULT_KIND.to_string(),
            labels: labels.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    fn short_name_onto(person: bool) -> Ontology {
        let entity_types = vec![crate::ontology::EntityTypeDef {
            name: "Person".to_string(),
            description: None,
            parent: None,
            identity: false,
            extract: true,
            short_name_resolution: person,
        }];
        Ontology {
            mode: crate::ontology::OntologyMode::Strict,
            ancestor_map: crate::ontology::compute_ancestor_map(&entity_types),
            entity_types,
            relation_types: vec![],
        }
    }

    fn extracted(name: &str, ty: &str) -> crate::types::ExtractedEntity {
        crate::types::ExtractedEntity {
            name: name.to_string(),
            entity_type: ty.to_string(),
            summary: String::new(),
            original_entity_type: None,
        }
    }

    /// FR-008: no `doc_id`, no short-name type, or no eligible entity means no scope — and so no
    /// candidate query.
    #[test]
    fn doc_scope_is_none_unless_a_short_name_entity_has_a_doc() {
        let on = short_name_onto(true);
        let off = short_name_onto(false);
        let ents = vec![extracted("Dana", "Person")];
        let none = std::collections::HashSet::new();
        assert!(doc_scope_for(None, &[], Some(&on), &ents, &none).is_none());
        assert!(doc_scope_for(Some("d"), &[], None, &ents, &none).is_none());
        assert!(doc_scope_for(Some("d"), &[], Some(&off), &ents, &none).is_none());
        let other = vec![extracted("Acme", "Organization")];
        assert!(doc_scope_for(Some("d"), &[], Some(&on), &other, &none).is_none());
        let refused: std::collections::HashSet<String> = ["dana".to_string()].into();
        assert!(doc_scope_for(Some("d"), &[], Some(&on), &ents, &refused).is_none());
        let scope = doc_scope_for(Some("d"), &["e1".to_string()], Some(&on), &ents, &none).unwrap();
        assert_eq!(scope.entity_types, vec![Some("Person".to_string())]);
        assert!(scope.retiring.contains("e1"));
    }

    #[test]
    fn doc_candidates_drop_retiring_mentions_tombstones_and_duplicates() {
        let retiring: std::collections::HashSet<String> = ["old".to_string()].into();
        let rows = vec![
            (
                "old".to_string(),
                doc_row("a", "Dana Whitfield", &["Entity", "Person"]),
            ),
            (
                "new".to_string(),
                doc_row("b", "Dana Brandt", &["Entity", "Person"]),
            ),
            (
                "new2".to_string(),
                doc_row("b", "Dana Brandt", &["Entity", "Person"]),
            ),
            (
                "new".to_string(),
                doc_row("c", "Dana Gone", &["Entity", "Person", "Merged"]),
            ),
            (
                "old".to_string(),
                doc_row("d", "Dana Kept", &["Entity", "Person"]),
            ),
            (
                "new".to_string(),
                doc_row("d", "Dana Kept", &["Entity", "Person"]),
            ),
        ];
        let got: Vec<String> = build_doc_candidates(rows, &retiring)
            .into_iter()
            .map(|r| r.uuid)
            .collect();
        assert_eq!(got, vec!["b", "d"]);
    }

    #[test]
    fn doc_short_name_matches_use_strict_whole_token_prefix_type_and_kind() {
        let mut other_kind = doc_row("k", "Dana Kind", &["Entity", "Person"]);
        other_kind.kind = "Asserted".to_string();
        let cands = vec![
            doc_row("a", "Dana Whitfield", &["Entity", "Person"]),
            doc_row("b", "Dana", &["Entity", "Person"]),
            doc_row("c", "Danaher Corp", &["Entity", "Organization"]),
            doc_row("e", "Dana Org", &["Entity", "Organization"]),
            other_kind,
        ];
        let m = doc_short_name_matches(&cands, "  dana ", "Person", crate::types::DEFAULT_KIND);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].uuid, "a");
        assert!(
            doc_short_name_matches(&cands, "Dan", "Person", crate::types::DEFAULT_KIND).is_empty()
        );
    }

    /// FR-007: a genuine (non-missing-index) error from the hybrid dedup query must be
    /// distinguishable from a missing-index error, since `add_episode`'s retry logic only
    /// triggers `build_indices_once` when `is_missing_index_error` returns true — anything
    /// else takes the `Err(e) => return Err(e)` arm and propagates immediately, un-retried.
    ///
    /// `resolve_phase_b` is private, so this is exercised directly here rather than through
    /// the public `add_episode` API (there is no clean way to force a genuine DB error through
    /// the full ingest pipeline without reaching into internals — see #208 Plan).
    #[tokio::test]
    async fn resolve_phase_b_genuine_error_is_not_classified_as_missing_index() {
        let dir = tempfile::TempDir::new().unwrap();
        let db_path = dir.path().join("phase_b_error_test.db");
        let dim = 8;
        let db = Arc::new(crate::db::Db::open(db_path.to_str().unwrap()).unwrap());
        {
            let conn = db.connect().unwrap();
            conn.init_schema(dim).unwrap();
            // Build indices for real, so a subsequent failure here cannot be a missing-index
            // error — isolating the "genuine DB error" case FR-007 is about.
            conn.build_indices_and_constraints().unwrap();
        }

        // A name_embedding of the wrong dimension (dim+1 instead of dim) against an
        // already-indexed table is a genuine query failure, not a missing-index condition.
        let wrong_dim_embedding = vec![0.0f32; dim + 1];
        let result = resolve_phase_b(
            db,
            "test-group".to_string(),
            vec!["Someone".to_string()],
            vec![crate::types::DEFAULT_KIND.to_string()],
            vec![wrong_dim_embedding],
            true, // use_hybrid
            None,
        )
        .await;

        let err = match result {
            Ok(_) => panic!("dimension-mismatched vector query should fail"),
            Err(e) => e,
        };
        assert!(
            !is_missing_index_error(&err),
            "a dimension-mismatch error must not be classified as a missing-index error \
             (FR-007: only missing-index errors trigger auto-heal), got: {err}"
        );
    }
}
