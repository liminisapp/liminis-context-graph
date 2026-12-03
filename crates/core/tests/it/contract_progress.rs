//! Issue #937: the `{"type":"progress",...}` frames the ten streaming methods emit validate
//! against their committed progress schemas (`contract/progress/<method>.progress.schema.json`),
//! and broken copies of real frames are rejected.
//!
//! Every frame is captured from `handlers::dispatch(req, state, Some(tx))` against a real `Db`
//! with mock providers and validated one by one. The frames that fire only every 5000 items are
//! reached by seeding just over 5000 rows in the `*_periodic_frames` tests, which are `#[ignore]`d
//! (about a minute each in a debug build; run with `-- --ignored`) with their literals checked in
//! the default run by `periodic_frame_literals`. Frames this crate cannot produce in-process are listed
//! in [`UNEXERCISED`] and checked as literals copied from the source.
use crate::common;

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use common::{assert_invalid, assert_valid, remove_key, rename_key, schema, set, svc, Svc};
use futures::future::BoxFuture;
use lcg_core::contract::Kind;
use lcg_core::db::Db;
use lcg_core::embedder::HashEmbedder;
use lcg_core::extractor::MockExtractor;
use lcg_core::ipc::IpcRequest;
use lcg_core::ontology::{EntityTypeDef, Ontology, OntologyMode, RelationTypeDef};
use lcg_core::zero_vector_record::ZeroKind;
use lcg_core::{
    handlers, EntityRow, EpisodicRow, Error, ExtractOptions, ExtractionOutcome, Extractor,
    RelatesToEdge,
};
use serde_json::{json, Value};
use uuid::Uuid;

/// Frames no in-process test can produce: `(what, why)`. Each is validated below from a literal
/// copied from the source instead.
const UNEXERCISED: &[(&str, &str)] = &[
    (
        "heartbeat frame {\"type\":\"progress\",\"phase\":\"heartbeat\"} (process_chunk, process_document, process_batch)",
        "written by lcg-service's connection.rs (serve_cooperative), not by any handler; lcg-core \
         tests cannot reach the transport. Only the three cooperative methods get one",
    ),
    (
        "the periodic `processed`/`total` frames (every 5000 items) of reprocess_entity_types, \
         reprocess_relation_types, canonicalize_relations and backfill_relation_types",
        "need 5100 rows written one statement at a time, about a minute each in a debug build: \
         the `*_periodic_frames` tests are #[ignore]d (run them with `-- --ignored`); the \
         default run checks the literals in `periodic_frame_literals` instead",
    ),
];

const G: &str = "g1";
const TS: &str = "2026-01-01 00:00:00";

// ── harness ──────────────────────────────────────────────────────────────────────────────

fn db(s: &Svc) -> Arc<Db> {
    s.state.db.load_full().expect("db open")
}

fn state_mut(s: &mut Svc) -> &mut lcg_core::app_state::AppState {
    Arc::get_mut(&mut s.state).expect("state is uniquely owned before the first call")
}

/// Dispatches `method` with a progress channel and returns `(response, frames)`. Every frame is
/// validated against the method's committed progress schema before it is returned.
async fn stream(s: &Svc, method: &str, params: Value) -> (Value, Vec<Value>) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let req = IpcRequest {
        jsonrpc: "2.0".to_string(),
        id: json!(1),
        method: method.to_string(),
        params,
    };
    let resp = handlers::dispatch(req, Arc::clone(&s.state), Some(tx)).await;
    let resp = serde_json::to_value(resp).unwrap();
    let mut frames = Vec::new();
    while let Ok(f) = rx.try_recv() {
        frames.push(f);
    }
    for f in &frames {
        assert_valid(Kind::Progress, method, f);
    }
    (resp, frames)
}

fn phases(frames: &[Value]) -> Vec<String> {
    frames
        .iter()
        .map(|f| f["phase"].as_str().unwrap_or("<none>").to_string())
        .collect()
}

fn phase_set(frames: &[Value]) -> BTreeSet<String> {
    phases(frames).into_iter().collect()
}

/// The first frame of `phase` satisfying `pred`.
fn find<'a>(frames: &'a [Value], phase: &str, pred: impl Fn(&Value) -> bool) -> &'a Value {
    frames
        .iter()
        .find(|f| f["phase"] == phase && pred(f))
        .unwrap_or_else(|| panic!("no matching {phase} frame in {frames:?}"))
}

fn has_total(f: &Value) -> bool {
    f.get("total_mutations").is_some()
}

fn has_counts(f: &Value) -> bool {
    f.get("processed").is_some()
}

fn ok_result(resp: &Value) {
    assert!(resp.get("result").is_some(), "expected a result: {resp}");
}

/// The standard breakages of a `{type, phase, ...counters}` frame, each of which must be rejected.
fn break_frame(method: &str, real: &Value, counters: &[&str]) {
    let mut v = real.clone();
    remove_key(&mut v, "", "type");
    assert_invalid(Kind::Progress, method, "`type` dropped", &v);
    let mut v = real.clone();
    set(&mut v, "/type", json!("result"));
    assert_invalid(Kind::Progress, method, "`type` other than progress", &v);
    let mut v = real.clone();
    remove_key(&mut v, "", "phase");
    assert_invalid(Kind::Progress, method, "`phase` dropped", &v);
    let mut v = real.clone();
    set(&mut v, "/phase", json!("no_such_phase"));
    assert_invalid(Kind::Progress, method, "an unknown phase", &v);
    for c in counters {
        let mut v = real.clone();
        set(&mut v, &format!("/{c}"), json!("3"));
        assert_invalid(Kind::Progress, method, &format!("`{c}` as a string"), &v);
        let mut v = real.clone();
        rename_key(&mut v, "", c, &format!("{c}_so_far"));
        assert_invalid(Kind::Progress, method, &format!("`{c}` renamed"), &v);
        let mut v = real.clone();
        set(&mut v, &format!("/{c}"), json!(-1));
        assert_invalid(Kind::Progress, method, &format!("`{c}` negative"), &v);
    }
}

// ── fixtures (as in contract_maintenance.rs) ─────────────────────────────────────────────

/// Classifies every entity as `entity_type` and every relation as `relation_type`; extraction is
/// the mock's.
struct Classifier {
    entity_type: String,
    relation_type: String,
}

impl Extractor for Classifier {
    fn extract<'a>(
        &'a self,
        opts: ExtractOptions<'a>,
    ) -> BoxFuture<'a, Result<ExtractionOutcome, Error>> {
        Box::pin(async move { MockExtractor.extract(opts).await })
    }

    fn classify_entities<'a>(
        &'a self,
        entities: &'a [(&'a str, &'a str)],
        _allowed_types: Option<&'a [String]>,
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        let out = vec![self.entity_type.clone(); entities.len()];
        Box::pin(async move { Ok(out) })
    }

    fn classify_relations<'a>(
        &'a self,
        edges: &'a [(&'a str, &'a str)],
        _allowed_types: &'a [(String, Option<String>)],
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        let out = vec![self.relation_type.clone(); edges.len()];
        Box::pin(async move { Ok(out) })
    }
}

fn classifier(entity_type: &str, relation_type: &str) -> Arc<dyn Extractor> {
    Arc::new(Classifier {
        entity_type: entity_type.to_string(),
        relation_type: relation_type.to_string(),
    })
}

fn entity_type(name: &str, parent: Option<&str>) -> EntityTypeDef {
    EntityTypeDef {
        name: name.to_string(),
        description: None,
        parent: parent.map(str::to_string),
        identity: false,
        extract: true,
        short_name_resolution: false,
    }
}

fn relation_type(name: &str, aliases: &[&str], keywords: &[&str]) -> RelationTypeDef {
    RelationTypeDef {
        name: name.to_string(),
        description: Some(format!("{name} relation")),
        source_types: vec![],
        target_types: vec![],
        inverse_aliases: vec![],
        symmetric: false,
        aliases: aliases.iter().map(|s| s.to_string()).collect(),
        keywords: keywords.iter().map(|s| s.to_string()).collect(),
        extract: true,
        literal_object: true,
        literal_target: false,
    }
}

/// `Person` (child of `Agent`), `Organization`; relations `AUTHORED` and `MANAGES`.
fn ontology() -> Arc<Ontology> {
    let mut ancestors = HashMap::new();
    ancestors.insert("Person".to_string(), vec!["Agent".to_string()]);
    ancestors.insert("Agent".to_string(), vec![]);
    ancestors.insert("Organization".to_string(), vec![]);
    Arc::new(Ontology {
        mode: OntologyMode::Open,
        entity_types: vec![
            entity_type("Agent", None),
            entity_type("Person", Some("Agent")),
            entity_type("Organization", None),
        ],
        ancestor_map: ancestors,
        relation_types: vec![
            relation_type("AUTHORED", &["WROTE"], &["author", "writ"]),
            relation_type("MANAGES", &[], &["manag"]),
        ],
    })
}

fn entity(name: &str, kind: &str) -> EntityRow {
    let mut labels = vec!["Entity".to_string()];
    if kind != "Entity" {
        labels.push(kind.to_string());
    }
    EntityRow {
        uuid: Uuid::new_v4().to_string(),
        name: name.to_string(),
        group_id: G.to_string(),
        labels,
        kind: kind.to_string(),
        created_at: TS.to_string(),
        name_embedding: vec![1.0, 0.0, 0.0, 0.0],
        summary: format!("summary of {name}"),
        attributes: "{}".to_string(),
        ..Default::default()
    }
}

fn edge(src: &str, dst: &str, name: &str, fact: &str) -> RelatesToEdge {
    RelatesToEdge {
        uuid: Uuid::new_v4().to_string(),
        name: name.to_string(),
        source_node_uuid: src.to_string(),
        target_node_uuid: dst.to_string(),
        group_id: G.to_string(),
        fact: fact.to_string(),
        fact_embedding: vec![1.0, 0.0, 0.0, 0.0],
        created_at: TS.to_string(),
        attributes: "{}".to_string(),
        relation_type: None,
        ..Default::default()
    }
}

/// Alice, Bob (untyped) and Acme (kind `Organization`), plus three untyped edges (a mappable
/// alias, a co-occurrence noise name, an unmatched name).
fn seed_small(s: &Svc) {
    let db = db(s);
    let conn = db.connect().unwrap();
    let alice = entity("Alice", "Entity");
    let bob = entity("Bob", "Entity");
    let acme = entity("Acme", "Organization");
    for e in [&alice, &bob, &acme] {
        conn.insert_entity(e).unwrap();
    }
    conn.insert_relates_to_edge(&edge(
        &alice.uuid,
        &bob.uuid,
        "WROTE",
        "Alice wrote a book for Bob",
    ))
    .unwrap();
    conn.insert_relates_to_edge(&edge(
        &alice.uuid,
        &acme.uuid,
        "ALICE → ACME",
        "Alice and Acme co-occur",
    ))
    .unwrap();
    conn.insert_relates_to_edge(&edge(
        &bob.uuid,
        &acme.uuid,
        "IS_RELATED_TO_CONCEPT_DELTA",
        "Bob is related to Acme",
    ))
    .unwrap();
}

/// Just over the 5000-item progress interval, so every periodic counter frame fires once.
const MANY: usize = 5100;

/// `MANY` untyped entities (`Entity` label only), created by one `UNWIND` statement: a loop of
/// `insert_entity` calls takes minutes in a debug build.
fn seed_many_entities(s: &Svc) {
    let db = db(s);
    let conn = db.connect().unwrap();
    conn.run_cypher(&format!(
        "UNWIND range(0, {last}) AS i CREATE (:Entity {{\
         uuid: 'bulk-ent-' + cast(i AS STRING), name: 'ent' + cast(i AS STRING), \
         group_id: '{G}', labels: ['Entity'], created_at: timestamp('{TS}'), \
         name_embedding: [1.0, 0.0, 0.0, 0.0], summary: 'bulk summary', attributes: '{{}}', \
         summary_embedding: [0.0, 0.0, 0.0, 0.0], lookup_key: 'bulk-key-' + cast(i AS STRING), \
         kind: 'Entity', ingested_at: timestamp('{TS}')}})",
        last = MANY - 1
    ))
    .unwrap();
}

/// `MANY` untyped `RelatesToNode_` rows whose name matches no relation type (all residual for
/// canonicalize, all unclassified for reprocess/backfill). Only the shadow nodes the maintenance
/// methods read and write are created, by one `UNWIND` statement (see `seed_many_entities`).
fn seed_many_edges(s: &Svc) {
    let db = db(s);
    let conn = db.connect().unwrap();
    conn.run_cypher(&format!(
        "UNWIND range(0, {last}) AS i CREATE (:RelatesToNode_ {{\
         uuid: 'bulk-rn-' + cast(i AS STRING), name: 'UNMAPPED_LINK_' + cast(i AS STRING), \
         group_id: '{G}', created_at: timestamp('{TS}'), \
         fact: 'A is linked to B in way ' + cast(i AS STRING), \
         fact_embedding: [1.0, 0.0, 0.0, 0.0], attributes: '{{}}', ingested_at: timestamp('{TS}')}})",
        last = MANY - 1
    ))
    .unwrap();
}

fn params(extra: Value) -> Value {
    let mut p = json!({"group_id": G});
    if let (Some(o), Some(e)) = (p.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            o.insert(k.clone(), v.clone());
        }
    }
    p
}

// ── knowledge_process_chunk ──────────────────────────────────────────────────────────────

const PC: &str = "knowledge_process_chunk";

#[tokio::test(flavor = "multi_thread")]
async fn process_chunk_frames() {
    let s = svc(true);
    let p = json!({
        "chunk_text": "Alpha uses Beta", "chunk_id": "c1", "source_file": "notes/a.md",
        "group_id": G, "reference_time": "2026-08-04T00:00:00Z", "_progress_token": "t",
    });
    let (resp, frames) = stream(&s, PC, p.clone()).await;
    ok_result(&resp);
    // Phase A starts embed and extract back to back; commit follows once the lock is held.
    assert_eq!(
        phases(&frames),
        ["embed", "extract", "commit"],
        "{frames:?}"
    );
    for f in &frames {
        assert_eq!(f.as_object().unwrap().len(), 2, "only type and phase: {f}");
    }

    // An unchanged resubmission writes nothing and sends no frames.
    let (resp, again) = stream(&s, PC, p).await;
    assert_eq!(resp["result"]["status"], "unchanged", "{resp}");
    assert!(again.is_empty(), "{again:?}");

    // Broken copies of a real frame.
    let real = frames[1].clone();
    break_frame(PC, &real, &[]);
    let mut v = real.clone();
    set(&mut v, "/phase", json!("commited"));
    assert_invalid(Kind::Progress, PC, "a misspelt phase", &v);
    let mut v = real.clone();
    set(&mut v, "/phase", json!(7));
    assert_invalid(Kind::Progress, PC, "a numeric phase", &v);
    // Another method's phase is not this method's.
    let mut v = real.clone();
    set(&mut v, "/phase", json!("writing"));
    assert_invalid(Kind::Progress, PC, "a phase of another method", &v);
}

// ── knowledge_process_document ───────────────────────────────────────────────────────────

const PD: &str = "knowledge_process_document";

fn doc(body_b: &str) -> Value {
    json!({
        "doc_id": "design-note",
        "group_id": G,
        "content": format!("# Alpha\n\nAlpha uses Beta for storage.\n\n# Beta\n\n{body_b}\n"),
        "title": "Design note",
        "source_path": "notes/design.md",
        "reference_time": "2026-11-01T00:00:00Z",
        "_progress_token": "t",
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn process_document_frames() {
    let s = svc(true);
    let (resp, first) = stream(&s, PD, doc("Beta stores rows in the graph.")).await;
    ok_result(&resp);
    assert_eq!(resp["result"]["status"], "committed", "{resp}");
    assert_eq!(
        phase_set(&first),
        BTreeSet::from(["chunked", "extracting", "committing"].map(String::from)),
        "{first:?}"
    );
    assert_eq!(first.first().unwrap()["phase"], "chunked");
    assert_eq!(first.last().unwrap()["phase"], "committing");
    let chunked = first.first().unwrap().clone();
    let n = chunked["units_to_extract"].as_u64().unwrap();
    assert!(n >= 1, "{chunked}");
    let extracting = find(&first, "extracting", |_| true).clone();
    assert_eq!(
        extracting["total"], chunked["units_to_extract"],
        "{first:?}"
    );
    assert_eq!(
        first.iter().filter(|f| f["phase"] == "extracting").count() as u64,
        n,
        "one extracting frame per unit"
    );
    assert!(matches!(
        extracting["classification"].as_str(),
        Some("added" | "changed")
    ));
    let committing = first.last().unwrap().clone();

    // Edit one section: only that chunk is extracted, classified `changed`.
    let (resp, second) = stream(&s, PD, doc("Beta now stores vectors too.")).await;
    ok_result(&resp);
    let ex = find(&second, "extracting", |_| true);
    assert_eq!(ex["classification"], "changed", "{second:?}");

    // A byte-identical resubmission only announces the chunking.
    let (resp, third) = stream(&s, PD, doc("Beta now stores vectors too.")).await;
    assert_eq!(resp["result"]["status"], "unchanged", "{resp}");
    assert_eq!(phases(&third), ["chunked"], "{third:?}");
    assert_eq!(third[0]["units_to_extract"], 0);

    // Negative.
    break_frame(PD, &chunked, &["chunk_count", "units_to_extract"]);
    break_frame(
        PD,
        &extracting,
        &[
            "chunk_index",
            "chunk_count",
            "unit",
            "units",
            "extracted",
            "total",
        ],
    );
    break_frame(PD, &committing, &["chunk_count"]);
    let mut v = extracting.clone();
    set(&mut v, "/classification", json!(1));
    assert_invalid(Kind::Progress, PD, "a numeric classification", &v);
    let mut v = extracting.clone();
    remove_key(&mut v, "", "classification");
    assert_invalid(Kind::Progress, PD, "classification dropped", &v);
    // A frame must satisfy the shape of its own phase.
    let mut v = extracting.clone();
    set(&mut v, "/phase", json!("committing"));
    remove_key(&mut v, "", "total");
    // (an extracting frame relabelled committing still has chunk_count, so it is a valid
    // committing frame; dropping chunk_count makes it invalid)
    remove_key(&mut v, "", "chunk_count");
    assert_invalid(
        Kind::Progress,
        PD,
        "a committing frame without chunk_count",
        &v,
    );
}

// ── knowledge_process_batch (issue #1006) ────────────────────────────────────────────────

const PB: &str = "knowledge_process_batch";

#[tokio::test(flavor = "multi_thread")]
async fn process_batch_frames() {
    let s = svc(true);
    let chunk = |id: &str| {
        json!({"kind": "chunk", "params": {
            "chunk_text": format!("{id}: Alpha uses Beta."), "chunk_id": id,
            "source_file": "notes/a.md", "group_id": G,
        }})
    };
    let (resp, frames) = stream(
        &s,
        PB,
        json!({
            "items": [chunk("a#0"), chunk("a#1"), {"kind": "nope", "params": {}}],
            "extraction_concurrency": 2,
            "_progress_token": "t",
        }),
    )
    .await;
    ok_result(&resp);
    assert_eq!(phases(&frames), ["item", "item", "item"], "{frames:?}");
    let idx: Vec<u64> = frames
        .iter()
        .map(|f| f["index"].as_u64().unwrap())
        .collect();
    assert_eq!(idx, [0, 1, 2], "frames in list order");
    let ok = find(&frames, "item", |f| f["status"] == "ok").clone();
    let err = find(&frames, "item", |f| f["status"] == "error").clone();
    assert_eq!(ok["kind"], "chunk");
    assert_eq!(err["done"], 3);
    assert_eq!(err["total"], 3);

    break_frame(PB, &ok, &["index", "done", "total"]);
    let mut v = ok.clone();
    set(&mut v, "/status", json!("finished"));
    assert_invalid(Kind::Progress, PB, "an unknown status", &v);
    let mut v = ok.clone();
    remove_key(&mut v, "", "kind");
    assert_invalid(Kind::Progress, PB, "the item kind dropped", &v);
}

// ── knowledge_rebuild_from_wal ───────────────────────────────────────────────────────────

const RB: &str = "knowledge_rebuild_from_wal";

fn entity_wal_line(seq: u64, uuid: &str) -> String {
    format!(
        r#"{{"seq":{seq},"ts":"2026-05-22T00:00:00.000000+00:00","db":"","cypher":"MERGE (n:Entity {{uuid: '{uuid}'}}) ON CREATE SET n.name = '{uuid}', n.group_id = 'g', n.labels = ['t'], n.created_at = timestamp('2026-05-22 00:00:00'), n.name_embedding = [1.0, 0.0, 0.0, 0.0], n.summary = 's', n.attributes = '{{}}'","params":{{}}}}"#
    )
}

/// Writes one WAL file per entry of `per_file` for the default group (`liminis`), each with that
/// many entity lines.
fn write_wal(s: &Svc, per_file: &[usize]) {
    let dir = s.state.wal_root.clone().unwrap().join("liminis");
    std::fs::create_dir_all(&dir).unwrap();
    let mut seq = 0u64;
    for (f, n) in per_file.iter().enumerate() {
        let mut body = String::new();
        for _ in 0..*n {
            body.push_str(&entity_wal_line(seq, &format!("wal-ent-{seq}")));
            body.push('\n');
            seq += 1;
        }
        std::fs::write(dir.join(format!("20260522_00000{f}_{f:04}.jsonl")), body).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rebuild_from_wal_frames() {
    let s = svc(true);
    // The first file has 1000 lines so the in-file frame (every 1000 mutations) fires too.
    write_wal(&s, &[1000, 3]);
    let (resp, frames) = stream(&s, RB, json!({"_progress_token": "t"})).await;
    assert_eq!(resp["result"]["success"], true, "{resp}");
    assert!(frames.len() >= 3, "{frames:?}");
    for f in &frames {
        assert_eq!(f["type"], "progress");
        assert!(f.get("phase").is_none(), "replay frames have no phase: {f}");
        assert!(f.get("cancelled").is_none(), "{f}");
    }
    let msgs: Vec<&str> = frames
        .iter()
        .map(|f| f["message"].as_str().unwrap())
        .collect();
    assert!(
        msgs.iter().any(|m| m.starts_with("processing file ")),
        "{msgs:?}"
    );
    assert!(
        msgs.iter()
            .any(|m| m.starts_with("replayed 1000 mutations in file ")),
        "{msgs:?}"
    );
    let last = frames.last().unwrap();
    assert_eq!(last["files_total"], 2, "{last}");
    // (counters lag the in-file frame: replay applies rows in batches)
    assert!(
        last["mutations_replayed_so_far"].as_u64().unwrap() > 0,
        "{last}"
    );

    // The final result names the counter differently from the frames.
    assert!(resp["result"].get("mutations_replayed").is_some(), "{resp}");
    assert!(
        resp["result"].get("mutations_replayed_so_far").is_none(),
        "{resp}"
    );

    // Negative: the one name consumers got wrong.
    let real = frames[0].clone();
    let mut v = real.clone();
    rename_key(
        &mut v,
        "",
        "mutations_replayed_so_far",
        "mutations_replayed",
    );
    assert_invalid(
        Kind::Progress,
        RB,
        "`mutations_replayed_so_far` renamed to `mutations_replayed` (the health_check name)",
        &v,
    );
    for k in [
        "message",
        "mutations_replayed_so_far",
        "files_processed_so_far",
        "files_total",
        "failed_lines_so_far",
        "legacy_skipped_lines_so_far",
        "type",
    ] {
        let mut v = real.clone();
        remove_key(&mut v, "", k);
        assert_invalid(Kind::Progress, RB, &format!("`{k}` dropped"), &v);
    }
    for k in [
        "mutations_replayed_so_far",
        "files_processed_so_far",
        "files_total",
        "failed_lines_so_far",
        "legacy_skipped_lines_so_far",
    ] {
        let mut v = real.clone();
        set(&mut v, &format!("/{k}"), json!("1"));
        assert_invalid(Kind::Progress, RB, &format!("`{k}` as a string"), &v);
    }
    let mut v = real.clone();
    set(&mut v, "/message", json!(3));
    assert_invalid(Kind::Progress, RB, "a numeric message", &v);
    let mut v = real.clone();
    set(&mut v, "/type", json!("result"));
    assert_invalid(Kind::Progress, RB, "type other than progress", &v);
    // An ordinary frame does not claim to be cancelled.
    let mut v = real.clone();
    v["cancelled"] = json!(true);
    assert_invalid(
        Kind::Progress,
        RB,
        "cancelled:true without the cancelled frame's fields",
        &v,
    );
}

/// Service shutdown interrupting a rebuild produces one final, richer frame.
#[tokio::test(flavor = "multi_thread")]
async fn rebuild_from_wal_cancelled_frame() {
    let s = svc(true);
    write_wal(&s, &[5, 5, 5]);
    // Shutdown already requested: the replay's first cancel check aborts it.
    s.state.cancel_token.cancel();
    let (_resp, frames) = stream(&s, RB, json!({"_progress_token": "t"})).await;
    let cancelled = frames
        .iter()
        .find(|f| f.get("cancelled").is_some())
        .unwrap_or_else(|| panic!("no cancelled frame in {frames:?}"))
        .clone();
    assert_eq!(cancelled["cancelled"], true);
    assert_eq!(cancelled["message"], "Rebuild cancelled (service shutdown)");
    assert_eq!(frames.last().unwrap(), &cancelled, "it is the final frame");
    assert!(cancelled["failed_samples"].is_array(), "{cancelled}");
    assert!(cancelled.get("last_committed_seq").is_some(), "{cancelled}");

    let mut v = cancelled.clone();
    remove_key(&mut v, "", "failed_samples");
    assert_invalid(
        Kind::Progress,
        RB,
        "cancelled frame without failed_samples",
        &v,
    );
    for k in [
        "match_prefixed_replayed_so_far",
        "unrecognised_lines",
        "failed_lines",
        "unparseable_lines",
        "lines_skipped",
        "rolled_back_lines",
        "last_committed_seq",
        "transactions_committed",
        "transactions_rolled_back",
        "mutations_replayed_so_far",
    ] {
        let mut v = cancelled.clone();
        remove_key(&mut v, "", k);
        assert_invalid(
            Kind::Progress,
            RB,
            &format!("cancelled frame without `{k}`"),
            &v,
        );
    }
    let mut v = cancelled.clone();
    set(&mut v, "/cancelled", json!("true"));
    assert_invalid(Kind::Progress, RB, "a string `cancelled`", &v);
    let mut v = cancelled.clone();
    set(
        &mut v,
        "/failed_samples",
        json!([{"cypher": "x", "error": "e"}]),
    );
    assert_invalid(Kind::Progress, RB, "a failed sample without count", &v);
    let mut v = cancelled.clone();
    set(&mut v, "/last_committed_seq", json!("7"));
    assert_invalid(Kind::Progress, RB, "a string last_committed_seq", &v);
    // `last_committed_seq` is nullable: null is what a run with nothing committed sends.
    let mut v = cancelled.clone();
    set(&mut v, "/last_committed_seq", json!(null));
    assert_valid(Kind::Progress, RB, &v);
    let mut v = cancelled.clone();
    set(
        &mut v,
        "/failed_samples",
        json!([{"cypher": "MERGE", "error": "boom", "count": 2}]),
    );
    assert_valid(Kind::Progress, RB, &v);
}

// ── knowledge_reprocess_entity_types ─────────────────────────────────────────────────────

const RET: &str = "knowledge_reprocess_entity_types";

#[tokio::test(flavor = "multi_thread")]
async fn reprocess_entity_types_frames() {
    let mut s = svc(true);
    state_mut(&mut s).ontology = Some(ontology());
    state_mut(&mut s).extractor = classifier("Person", "AUTHORED");
    seed_small(&s);

    let (resp, frames) = stream(
        &s,
        RET,
        params(json!({"scope": "all", "_progress_token": "t"})),
    )
    .await;
    assert_eq!(resp["result"]["success"], true, "{resp}");
    // Small runs send the opening frame of each pass; Person has an ancestor, so it restamps.
    assert_eq!(
        phases(&frames),
        ["classifying", "writing", "restamping"],
        "{frames:?}"
    );
    let classifying = frames[0].clone();
    assert_eq!(classifying["processed"], 0);
    assert_eq!(classifying["total"], 3);
    let writing = frames[1].clone();
    assert_eq!(writing["total_mutations"], 3);
    assert!(writing.get("processed").is_none(), "{writing}");
    let restamping = frames[2].clone();
    assert_eq!(restamping.as_object().unwrap().len(), 2, "{restamping}");

    // No-ontology-hierarchy and dry runs send fewer frames; a dry run only classifies.
    let (_resp, dry) = stream(
        &s,
        RET,
        params(json!({"scope": "all", "dry_run": true, "_progress_token": "t"})),
    )
    .await;
    assert_eq!(phases(&dry), ["classifying"], "{dry:?}");

    break_frame(RET, &classifying, &["processed", "total"]);
    break_frame(RET, &writing, &["total_mutations"]);
    break_frame(RET, &restamping, &[]);
    // Each phase keeps its own required keys.
    let mut v = classifying.clone();
    remove_key(&mut v, "", "total");
    assert_invalid(Kind::Progress, RET, "a classifying frame without total", &v);
    let mut v = writing.clone();
    remove_key(&mut v, "", "total_mutations");
    assert_invalid(
        Kind::Progress,
        RET,
        "a writing frame without any counters",
        &v,
    );
    let mut v = restamping.clone();
    v["processed"] = json!("9");
    assert_invalid(Kind::Progress, RET, "a string restamping counter", &v);
}

/// Over 5000 entities: the periodic `processed`/`total` frames of every pass fire.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "seeds 5100 rows and writes them one statement at a time: about a minute in a debug build; run with --ignored"]
async fn reprocess_entity_types_periodic_frames() {
    let mut s = svc(true);
    state_mut(&mut s).ontology = Some(ontology());
    state_mut(&mut s).extractor = classifier("Person", "AUTHORED");
    seed_many_entities(&s);
    let (resp, frames) = stream(
        &s,
        RET,
        params(json!({"scope": "all", "_progress_token": "t"})),
    )
    .await;
    assert_eq!(resp["result"]["success"], true, "{resp}");
    assert_eq!(resp["result"]["reclassified_count"], MANY, "{resp}");
    let classifying = find(&frames, "classifying", |f| f["processed"] == 5000);
    assert_eq!(classifying["total"], MANY);
    let writing = find(&frames, "writing", has_counts);
    assert_eq!(writing["processed"], 5000);
    assert_eq!(writing["total"], MANY);
    assert!(frames
        .iter()
        .any(|f| f["phase"] == "writing" && has_total(f)));
    let restamping = find(&frames, "restamping", has_counts);
    assert_eq!(restamping["processed"], 5000);
    assert_eq!(restamping["total"], MANY);
    break_frame(RET, writing, &["processed", "total"]);
    // (its counters are optional: the opening frame has none)
    break_frame(RET, restamping, &[]);
    let mut v = restamping.clone();
    v["processed"] = json!("5000");
    assert_invalid(Kind::Progress, RET, "a string restamping counter", &v);
    let mut v = restamping.clone();
    v["total"] = json!(-1);
    assert_invalid(Kind::Progress, RET, "a negative restamping total", &v);
}

// ── knowledge_reprocess_relation_types ───────────────────────────────────────────────────

const RRT: &str = "knowledge_reprocess_relation_types";

#[tokio::test(flavor = "multi_thread")]
async fn reprocess_relation_types_frames() {
    let mut s = svc(true);
    state_mut(&mut s).ontology = Some(ontology());
    state_mut(&mut s).extractor = classifier("Person", "AUTHORED");
    seed_small(&s);

    // A small run classifies and writes without any periodic frame: only the write opener.
    let (resp, frames) = stream(&s, RRT, params(json!({"_progress_token": "t"}))).await;
    assert_eq!(resp["result"]["success"], true, "{resp}");
    assert_eq!(phases(&frames), ["writing"], "{frames:?}");
    let writing = frames[0].clone();
    assert_eq!(writing["total_mutations"], 3);
    assert!(writing.get("processed").is_none(), "{writing}");

    // A dry run sends nothing.
    let (_r, dry) = stream(
        &s,
        RRT,
        params(json!({"dry_run": true, "scope": "all", "_progress_token": "t"})),
    )
    .await;
    assert!(dry.is_empty(), "{dry:?}");

    break_frame(RRT, &writing, &["total_mutations"]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "seeds 5100 rows and writes them one statement at a time: about a minute in a debug build; run with --ignored"]
async fn reprocess_relation_types_periodic_frames() {
    let mut s = svc(true);
    state_mut(&mut s).ontology = Some(ontology());
    state_mut(&mut s).extractor = classifier("Person", "AUTHORED");
    seed_many_edges(&s);
    let (resp, frames) = stream(&s, RRT, params(json!({"_progress_token": "t"}))).await;
    assert_eq!(resp["result"]["success"], true, "{resp}");
    let classifying = find(&frames, "classifying", |_| true);
    assert_eq!(classifying["processed"], 5000);
    assert_eq!(classifying["total"], MANY);
    let opener = find(&frames, "writing", has_total);
    assert_eq!(opener["total_mutations"], MANY);
    let counted = find(&frames, "writing", has_counts);
    assert_eq!(counted["processed"], 5000);
    assert_eq!(counted["total"], MANY);
    break_frame(RRT, classifying, &["processed", "total"]);
    break_frame(RRT, counted, &["processed", "total"]);
    let mut v = counted.clone();
    remove_key(&mut v, "", "processed");
    assert_invalid(
        Kind::Progress,
        RRT,
        "a writing frame with total but no processed",
        &v,
    );
}

// ── knowledge_canonicalize_relations ─────────────────────────────────────────────────────

const CAN: &str = "knowledge_canonicalize_relations";

#[tokio::test(flavor = "multi_thread")]
async fn canonicalize_relations_frames() {
    let mut s = svc(true);
    state_mut(&mut s).ontology = Some(ontology());
    seed_small(&s);
    let (resp, frames) = stream(&s, CAN, params(json!({"_progress_token": "t"}))).await;
    assert!(resp.get("result").is_some(), "{resp}");
    // Three edges: no periodic frame, only the write opener.
    assert_eq!(phases(&frames), ["writing"], "{frames:?}");
    let writing = frames[0].clone();
    assert_eq!(
        writing["total_mutations"], 3,
        "mapped + noise + residual: {writing}"
    );
    let (_r, dry) = stream(
        &s,
        CAN,
        params(json!({"dry_run": true, "_progress_token": "t"})),
    )
    .await;
    assert!(dry.is_empty(), "a dry run writes nothing: {dry:?}");
    break_frame(CAN, &writing, &["total_mutations"]);
    let mut v = writing.clone();
    rename_key(&mut v, "", "total_mutations", "total");
    assert_invalid(Kind::Progress, CAN, "total_mutations renamed to total", &v);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "seeds 5100 rows and writes them one statement at a time: about a minute in a debug build; run with --ignored"]
async fn canonicalize_relations_periodic_frames() {
    let mut s = svc(true);
    state_mut(&mut s).ontology = Some(ontology());
    seed_many_edges(&s);
    let (resp, frames) = stream(&s, CAN, params(json!({"_progress_token": "t"}))).await;
    assert!(resp.get("result").is_some(), "{resp}");
    let lexical = find(&frames, "lexical", |_| true);
    assert_eq!(lexical["processed"], 5000);
    assert_eq!(lexical["total"], MANY);
    let fallback = find(&frames, "embedding_fallback", |_| true);
    assert_eq!(fallback["processed"], 5000);
    let opener = find(&frames, "writing", has_total);
    assert!(opener["total_mutations"].is_u64());
    break_frame(CAN, lexical, &["processed", "total"]);
    break_frame(CAN, fallback, &["processed", "total"]);
}

// ── knowledge_backfill_relation_types ────────────────────────────────────────────────────

const BRT: &str = "knowledge_backfill_relation_types";

#[tokio::test(flavor = "multi_thread")]
async fn backfill_relation_types_frames() {
    let s = svc(true);
    seed_small(&s);
    let (resp, frames) = stream(&s, BRT, params(json!({"_progress_token": "t"}))).await;
    assert_eq!(resp["result"]["backfilled"], 3, "{resp}");
    assert_eq!(phases(&frames), ["writing"], "{frames:?}");
    let opener = frames[0].clone();
    assert_eq!(opener["total_mutations"], 3);
    let (_r, dry) = stream(
        &s,
        BRT,
        params(json!({"dry_run": true, "_progress_token": "t"})),
    )
    .await;
    assert!(dry.is_empty(), "{dry:?}");
    break_frame(BRT, &opener, &["total_mutations"]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "seeds 5100 rows and writes them one statement at a time: about a minute in a debug build; run with --ignored"]
async fn backfill_relation_types_periodic_frames() {
    let s = svc(true);
    seed_many_edges(&s);
    let (_resp, frames) = stream(&s, BRT, params(json!({"_progress_token": "t"}))).await;
    let counted = find(&frames, "writing", has_counts);
    assert_eq!(counted["processed"], 5000);
    assert_eq!(counted["total"], MANY);
    break_frame(BRT, counted, &["processed", "total"]);
}

// ── knowledge_backfill_summary_embeddings ────────────────────────────────────────────────

const BSE: &str = "knowledge_backfill_summary_embeddings";

#[tokio::test(flavor = "multi_thread")]
async fn backfill_summary_embeddings_frames() {
    let s = svc(true);
    seed_small(&s);
    let (resp, frames) = stream(&s, BSE, params(json!({"_progress_token": "t"}))).await;
    assert_eq!(resp["result"]["backfilled"], 3, "{resp}");
    // The opener, then one counter frame after the last row (processed == total).
    assert_eq!(phases(&frames), ["writing", "writing"], "{frames:?}");
    let opener = find(&frames, "writing", has_total).clone();
    assert_eq!(opener["total_mutations"], 3);
    let counted = find(&frames, "writing", has_counts).clone();
    assert_eq!(counted["processed"], 3);
    assert_eq!(counted["total"], 3);
    let (_r, dry) = stream(
        &s,
        BSE,
        params(json!({"dry_run": true, "_progress_token": "t"})),
    )
    .await;
    assert!(dry.is_empty(), "{dry:?}");
    break_frame(BSE, &opener, &["total_mutations"]);
    break_frame(BSE, &counted, &["processed", "total"]);
    let mut v = counted.clone();
    rename_key(&mut v, "", "processed", "done");
    assert_invalid(Kind::Progress, BSE, "processed renamed", &v);
}

// ── knowledge_reembed_missing ────────────────────────────────────────────────────────────

const REM: &str = "knowledge_reembed_missing";

fn record(db: &Db, group: &str, kind: ZeroKind, uuid: &str) {
    let k = kind.as_str();
    db.connect()
        .unwrap()
        .run_cypher(&format!(
            "MERGE (z:EmbeddingZeroRow {{id: '{group}|{k}|{uuid}'}}) \
             SET z.wal_group = '{group}', z.kind = '{k}', z.uuid = '{uuid}'"
        ))
        .unwrap();
}

fn seed_zero_rows(s: &Svc) {
    let db = db(s);
    let conn = db.connect().unwrap();
    let zero = vec![0.0f32; 4];
    for (uuid, name) in [("e1", "alpha name"), ("e2", "beta name")] {
        let mut e = entity(name, "Entity");
        e.uuid = uuid.to_string();
        e.name_embedding = zero.clone();
        e.summary_embedding = zero.clone();
        conn.insert_entity(&e).unwrap();
    }
    conn.insert_episodic(&EpisodicRow {
        uuid: "ep1".to_string(),
        name: "ep-1".to_string(),
        group_id: G.to_string(),
        created_at: TS.to_string(),
        source: "text".to_string(),
        source_description: "test".to_string(),
        content: "episode content one".to_string(),
        content_embedding: zero.clone(),
        valid_at: TS.to_string(),
        entity_edges: vec![],
        ..Default::default()
    })
    .unwrap();
    let mut r = edge("e1", "e2", "REL", "alpha relates to beta");
    r.uuid = "r1".to_string();
    r.fact_embedding = zero;
    conn.insert_relates_to_edge(&r).unwrap();
    record(&db, G, ZeroKind::Name, "e1");
    record(&db, G, ZeroKind::Summary, "e1");
    record(&db, G, ZeroKind::Content, "ep1");
    record(&db, G, ZeroKind::Fact, "r1");
    conn.build_indices_and_constraints().unwrap();
    s.state
        .indices_built
        .store(true, std::sync::atomic::Ordering::SeqCst);
}

#[tokio::test(flavor = "multi_thread")]
async fn reembed_missing_frames() {
    // The mock embedder returns zero vectors, which the repair rejects as failed.
    let mut s = svc(true);
    state_mut(&mut s).embedder = Arc::new(HashEmbedder::new(4));
    seed_zero_rows(&s);
    let (resp, frames) = stream(&s, REM, params(json!({"_progress_token": "t"}))).await;
    assert_eq!(resp["result"]["kinds"]["name"]["reembedded"], 1, "{resp}");
    assert_eq!(
        phase_set(&frames),
        BTreeSet::from(["embedding", "writing"].map(String::from)),
        "{frames:?}"
    );
    // Embedding precedes writing, and each ends at the shared total.
    let ps = phases(&frames);
    let first_writing = ps.iter().position(|p| p == "writing").unwrap();
    assert!(ps[..first_writing].iter().all(|p| p == "embedding"));
    let embedding = find(&frames, "embedding", |_| true).clone();
    let last_embedding = frames.iter().rfind(|f| f["phase"] == "embedding").unwrap();
    assert_eq!(last_embedding["processed"], last_embedding["total"]);
    let writing = find(&frames, "writing", |_| true).clone();
    assert_eq!(writing["total"], embedding["total"]);

    // A dry run embeds nothing and sends nothing.
    let (_r, dry) = stream(
        &s,
        REM,
        params(json!({"dry_run": true, "_progress_token": "t"})),
    )
    .await;
    assert!(dry.is_empty(), "{dry:?}");

    break_frame(REM, &embedding, &["processed", "total"]);
    break_frame(REM, &writing, &["processed", "total"]);
    let mut v = writing.clone();
    set(&mut v, "/phase", json!("classifying"));
    assert_invalid(Kind::Progress, REM, "a phase of another method", &v);
    let mut v = embedding.clone();
    remove_key(&mut v, "", "total");
    assert_invalid(Kind::Progress, REM, "total dropped", &v);
}

// ── coverage and schema shape ────────────────────────────────────────────────────────────

/// Every streaming method has a progress schema, and each is a self-contained `anyOf`.
#[test]
fn every_streaming_method_has_a_progress_schema() {
    let covered = [PC, PD, PB, RB, RET, RRT, CAN, BRT, BSE, REM];
    let streams: BTreeSet<&str> = lcg_core::methods::METHODS
        .iter()
        .filter(|m| m.streams)
        .map(|m| m.name)
        .collect();
    assert_eq!(streams, covered.into_iter().collect::<BTreeSet<_>>());
    for m in covered {
        let s = schema(Kind::Progress, m);
        assert!(s["anyOf"].as_array().is_some_and(|a| !a.is_empty()), "{m}");
        assert_eq!(s["title"], format!("{m} progress frame"));
        assert!(s.get("definitions").is_some(), "{m}: no definitions");
    }
}

/// The transport heartbeat is only in the two cooperative methods' schemas.
#[test]
fn heartbeat_variant_only_for_cooperative_methods() {
    let beat = json!({"type": "progress", "phase": "heartbeat"});
    for m in [PC, PD, PB] {
        assert_valid(Kind::Progress, m, &beat);
    }
    for m in [RB, RET, RRT, CAN, BRT, BSE, REM] {
        assert_invalid(
            Kind::Progress,
            m,
            "a heartbeat (the transport sends none for non-cooperative methods)",
            &beat,
        );
    }
    // And it is exactly that shape.
    let mut v = beat.clone();
    set(&mut v, "/phase", json!("heart"));
    assert_invalid(Kind::Progress, PC, "a misspelt heartbeat", &v);
    let mut v = beat.clone();
    remove_key(&mut v, "", "type");
    assert_invalid(Kind::Progress, PD, "a heartbeat without type", &v);
}

/// The heartbeat as the transport writes it, and the open-schema policy.
#[test]
fn unexercised_literals() {
    assert!(!UNEXERCISED.is_empty());
    // lcg-service connection.rs, `serve_cooperative`.
    let heartbeat: Value =
        serde_json::from_str("{\"type\":\"progress\",\"phase\":\"heartbeat\"}\n")
            .expect("the literal the transport writes");
    assert_valid(Kind::Progress, PC, &heartbeat);
    assert_valid(Kind::Progress, PD, &heartbeat);
    // Frames carry extra keys harmlessly (open schemas).
    let mut v = json!({"type": "progress", "phase": "extract"});
    v["pad"] = json!("xxxxxxxxxxxxxxxx");
    assert_valid(Kind::Progress, PC, &v);
}

/// The periodic frames, as literals copied from the senders (handlers.rs `handle_reprocess_*`,
/// reprocess_relations.rs, canonicalize.rs, backfill.rs). The `*_periodic_frames` tests prove the
/// code emits them; this keeps the schemas honest in the default run.
#[test]
fn periodic_frame_literals() {
    let counted =
        |phase: &str| json!({"type": "progress", "processed": 5000, "total": 5100, "phase": phase});
    for (m, phases) in [
        (RET, &["classifying", "writing", "restamping"][..]),
        (RRT, &["classifying", "writing"][..]),
        (CAN, &["lexical", "embedding_fallback"][..]),
        (BRT, &["writing"][..]),
        (REM, &["embedding", "writing"][..]),
        (BSE, &["writing"][..]),
    ] {
        for p in phases {
            assert_valid(Kind::Progress, m, &counted(p));
        }
    }
    // The opening frames sent once before the counters.
    let opener = json!({"type": "progress", "phase": "writing", "total_mutations": 5100});
    for m in [RET, RRT, CAN, BRT, BSE] {
        assert_valid(Kind::Progress, m, &opener);
    }
    assert_valid(
        Kind::Progress,
        RET,
        &json!({"type": "progress", "phase": "restamping"}),
    );
    assert_valid(
        Kind::Progress,
        RET,
        &json!({"type": "progress", "phase": "classifying", "processed": 0, "total": 5100}),
    );
    // Phases are per method: canonicalize has no `classifying`, backfill no `lexical`.
    assert_invalid(
        Kind::Progress,
        CAN,
        "a phase of another method",
        &counted("classifying"),
    );
    assert_invalid(
        Kind::Progress,
        BRT,
        "a phase of another method",
        &counted("lexical"),
    );
    assert_invalid(
        Kind::Progress,
        RRT,
        "a phase of another method",
        &counted("restamping"),
    );
}
