//! Issue #937: real results of the six streaming maintenance methods validate against their
//! committed result schemas (`contract/<method>.schema.json`), and a broken copy of each real
//! result is rejected. Every response comes from `handlers::dispatch` against a real `Db`.
//!
//! Variants driven: for every method an empty-graph run (dry and real) and a populated run (dry
//! and real); for the two `reprocess_*` methods also each `success: false` path (unknown scope,
//! missing ontology, classifier failure, nothing extractable).
use crate::common;

use std::collections::HashMap;
use std::sync::Arc;

use common::{
    assert_invalid, assert_valid, call, remove_key, rename_key, result_of, set, svc, Svc,
};
use futures::future::BoxFuture;
use lcg_core::contract::Kind;
use lcg_core::db::Db;
use lcg_core::extractor::{MockExtractor, UnconfiguredExtractor};
use lcg_core::index_lifecycle::{DbIndexDdl, IndexDdl, IndexKind};
use lcg_core::ontology::{EntityTypeDef, Ontology, OntologyMode, RelationTypeDef};
use lcg_core::reembed_missing::{reembed_missing_with_ddl, ReembedParams};
use lcg_core::zero_vector_record::ZeroKind;
use lcg_core::{
    EntityRow, EpisodicRow, Error, ExtractOptions, ExtractionOutcome, Extractor, RelatesToEdge,
};
use serde_json::{json, Value};
use uuid::Uuid;

/// Methods that cannot be driven in a test. None: all six are driven below.
const UNEXERCISED: &[(&str, &str)] = &[];

const G: &str = "g1";
const TS: &str = "2026-01-01 00:00:00";

// ── fixtures ─────────────────────────────────────────────────────────────────────────────

fn db(s: &Svc) -> Arc<Db> {
    s.state.db.load_full().expect("db open")
}

fn state_mut(s: &mut Svc) -> &mut lcg_core::app_state::AppState {
    Arc::get_mut(&mut s.state).expect("state is uniquely owned before the first call")
}

/// Classifies every entity as `entity_type` and every relation as `relation_type` (an empty
/// string abstains); delegates extraction to the mock.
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

fn entity_type(name: &str, parent: Option<&str>, extract: bool) -> EntityTypeDef {
    EntityTypeDef {
        name: name.to_string(),
        description: None,
        parent: parent.map(str::to_string),
        identity: false,
        extract,
        short_name_resolution: false,
    }
}

fn relation_type(
    name: &str,
    aliases: &[&str],
    keywords: &[&str],
    extract: bool,
) -> RelationTypeDef {
    RelationTypeDef {
        name: name.to_string(),
        description: Some(format!("{name} relation")),
        source_types: vec![],
        target_types: vec![],
        inverse_aliases: vec![],
        symmetric: false,
        aliases: aliases.iter().map(|s| s.to_string()).collect(),
        keywords: keywords.iter().map(|s| s.to_string()).collect(),
        extract,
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
            entity_type("Agent", None, true),
            entity_type("Person", Some("Agent"), true),
            entity_type("Organization", None, true),
        ],
        ancestor_map: ancestors,
        relation_types: vec![
            relation_type("AUTHORED", &["WROTE"], &["author", "writ"], true),
            relation_type("MANAGES", &[], &["manag"], true),
        ],
    })
}

/// An ontology whose only relation type is `extract: false`.
fn extract_false_ontology() -> Arc<Ontology> {
    let mut o = (*ontology()).clone();
    o.relation_types = vec![relation_type("EMPLOYS", &[], &[], false)];
    o.entity_types = vec![entity_type("Person", None, false)];
    o.ancestor_map = HashMap::from([("Person".to_string(), vec![])]);
    Arc::new(o)
}

/// An ontology declaring no relation types.
fn no_relations_ontology() -> Arc<Ontology> {
    let mut o = (*ontology()).clone();
    o.relation_types = vec![];
    Arc::new(o)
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

fn edge(src: &str, dst: &str, name: &str, fact: &str, rt: Option<&str>) -> RelatesToEdge {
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
        relation_type: rt.map(str::to_string),
        ..Default::default()
    }
}

/// Alice, Bob (untyped) and Acme (kind `Organization`), plus three untyped edges (a mappable
/// alias, a co-occurrence noise name, an unmatched name).
fn seed(s: &Svc) {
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
        None,
    ))
    .unwrap();
    conn.insert_relates_to_edge(&edge(
        &alice.uuid,
        &acme.uuid,
        "ALICE → ACME",
        "Alice and Acme co-occur",
        None,
    ))
    .unwrap();
    conn.insert_relates_to_edge(&edge(
        &bob.uuid,
        &acme.uuid,
        "IS_RELATED_TO_CONCEPT_DELTA",
        "Bob is related to Acme",
        None,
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

/// Dispatches `method`, asserts the result is a JSON object that validates, returns it.
async fn run(s: &Svc, method: &str, p: Value) -> Value {
    let resp = call(s, method, p).await;
    let result = result_of(&resp);
    assert!(
        result.is_object(),
        "{method}: result is not an object: {result}"
    );
    assert_valid(Kind::Result, method, &result);
    result
}

// ── knowledge_reprocess_entity_types ─────────────────────────────────────────────────────

const RET: &str = "knowledge_reprocess_entity_types";

#[tokio::test(flavor = "multi_thread")]
async fn reprocess_entity_types_empty_graph() {
    let s = svc(true);
    let dry = run(&s, RET, params(json!({"dry_run": true}))).await;
    assert_eq!(dry["would_reclassify_count"], 0);
    assert!(dry.get("kind_disagreements").is_none(), "{dry}");

    let real = run(&s, RET, params(json!({}))).await;
    assert_eq!(real["success"], true);
    assert_eq!(real["reclassified_count"], 0);
    assert!(real.get("restamped_count").is_none(), "{real}");
}

#[tokio::test(flavor = "multi_thread")]
async fn reprocess_entity_types_failures() {
    // Unknown scope: no group_id in the failure.
    let s = svc(true);
    let r = run(&s, RET, params(json!({"scope": "bogus"}))).await;
    assert_eq!(r["success"], false);
    assert!(r.get("group_id").is_none(), "{r}");

    // A scope that needs an ontology, none configured.
    let r = run(&s, RET, params(json!({"scope": "all"}))).await;
    assert_eq!(r["success"], false);
    assert!(r["error"].as_str().unwrap().contains("ontology"), "{r}");

    // Ontology with no extractable entity type.
    let mut s = svc(true);
    state_mut(&mut s).ontology = Some(extract_false_ontology());
    let r = run(&s, RET, params(json!({"scope": "off_ontology"}))).await;
    assert_eq!(r["success"], false);

    // Classifier failure mid-run carries group_id.
    let mut s = svc(true);
    state_mut(&mut s).extractor = Arc::new(UnconfiguredExtractor);
    seed(&s);
    let r = run(&s, RET, params(json!({}))).await;
    assert_eq!(r["success"], false);
    assert_eq!(r["group_id"], G, "{r}");
}

#[tokio::test(flavor = "multi_thread")]
async fn reprocess_entity_types_dry_run_and_applied() {
    let mut s = svc(true);
    state_mut(&mut s).ontology = Some(ontology());
    state_mut(&mut s).extractor = classifier("Person", "AUTHORED");
    seed(&s);

    let dry = run(&s, RET, params(json!({"dry_run": true, "scope": "all"}))).await;
    assert_eq!(dry["would_reclassify_count"], 3, "{dry}");
    assert!(dry["plan"][0]["old_type"].is_null(), "{dry}");
    // #936: partial-failure counters are on every success-shaped response (0 when nothing failed).
    assert_eq!(dry["failed_count"], 0, "{dry}");
    assert_eq!(dry["failed_batches"], 0, "{dry}");
    // Acme's kind is Organization but the classifier says Person.
    assert_eq!(
        dry["kind_disagreements"].as_array().unwrap().len(),
        1,
        "{dry}"
    );

    let applied = run(&s, RET, params(json!({"scope": "all"}))).await;
    assert_eq!(applied["success"], true);
    assert_eq!(applied["reclassified_count"], 3, "{applied}");
    assert_eq!(applied["failed_count"], 0, "{applied}");
    assert_eq!(applied["failed_batches"], 0, "{applied}");
    // Person has an ancestor, so the re-stamp phase ran.
    assert!(applied["restamped_count"].is_u64(), "{applied}");
    assert!(applied["kind_disagreements"].is_array(), "{applied}");

    // Re-run with the same verdict: everything is already typed, so the plan is empty.
    let same = run(&s, RET, params(json!({"dry_run": true, "scope": "all"}))).await;
    assert_eq!(same["would_reclassify_count"], 0, "{same}");

    // A different verdict retypes the already-typed entities: `old_type` is now a string.
    state_mut(&mut s).extractor = classifier("Organization", "AUTHORED");
    let again = run(&s, RET, params(json!({"dry_run": true, "scope": "all"}))).await;
    assert!(
        again["would_reclassify_count"].as_u64().unwrap() >= 1,
        "{again}"
    );
    assert!(again["plan"][0]["old_type"].is_string(), "{again}");

    // Mock classifier abstains: nothing changes, `unchanged_count` carries the entities.
    let s = svc(true);
    seed(&s);
    let abstain = run(&s, RET, params(json!({}))).await;
    assert_eq!(abstain["unchanged_count"], 2, "{abstain}");
    assert_eq!(abstain["restamped_count"], 0, "{abstain}");
}

#[tokio::test(flavor = "multi_thread")]
async fn reprocess_entity_types_negative() {
    let mut s = svc(true);
    state_mut(&mut s).ontology = Some(ontology());
    state_mut(&mut s).extractor = classifier("Person", "AUTHORED");
    seed(&s);
    let dry = run(&s, RET, params(json!({"dry_run": true, "scope": "all"}))).await;
    let applied = run(&s, RET, params(json!({"scope": "all"}))).await;
    let failed = run(&s, RET, params(json!({"scope": "bogus"}))).await;

    let mut v = dry.clone();
    rename_key(&mut v, "", "plan", "plans");
    assert_invalid(Kind::Result, RET, "plan renamed", &v);
    let mut v = dry.clone();
    set(&mut v, "/would_reclassify_count", json!("3"));
    assert_invalid(Kind::Result, RET, "a string count", &v);
    let mut v = dry.clone();
    remove_key(&mut v, "/plan/0", "old_type");
    assert_invalid(Kind::Result, RET, "plan item without old_type", &v);

    let mut v = dry.clone();
    remove_key(&mut v, "", "failed_count");
    assert_invalid(Kind::Result, RET, "dry-run failed_count dropped (#936)", &v);
    let mut v = applied.clone();
    remove_key(&mut v, "", "failed_batches");
    assert_invalid(
        Kind::Result,
        RET,
        "applied failed_batches dropped (#936)",
        &v,
    );
    let mut v = applied.clone();
    set(&mut v, "/failed_count", json!("0"));
    assert_invalid(Kind::Result, RET, "a string failed_count (#936)", &v);

    let mut v = applied.clone();
    remove_key(&mut v, "", "unchanged_count");
    assert_invalid(Kind::Result, RET, "unchanged_count dropped", &v);
    let mut v = applied.clone();
    set(&mut v, "/success", json!(false));
    assert_invalid(Kind::Result, RET, "success:false on an applied result", &v);

    let mut v = failed.clone();
    remove_key(&mut v, "", "error");
    assert_invalid(Kind::Result, RET, "failure without error", &v);
    let mut v = failed.clone();
    set(&mut v, "/success", json!(true));
    assert_invalid(Kind::Result, RET, "success:true on a failure", &v);
}

// ── knowledge_reprocess_relation_types ───────────────────────────────────────────────────

const RRT: &str = "knowledge_reprocess_relation_types";

#[tokio::test(flavor = "multi_thread")]
async fn reprocess_relation_types_empty_graph() {
    let mut s = svc(true);
    state_mut(&mut s).ontology = Some(ontology());
    let dry = run(&s, RRT, params(json!({"dry_run": true}))).await;
    assert_eq!(dry["breakdown"], json!({}));
    let real = run(&s, RRT, params(json!({}))).await;
    assert_eq!(real["success"], true);
    assert_eq!(real["breakdown"], json!({}));
}

#[tokio::test(flavor = "multi_thread")]
async fn reprocess_relation_types_failures() {
    // Unknown scope.
    let s = svc(true);
    let r = run(&s, RRT, params(json!({"scope": "bogus"}))).await;
    assert_eq!(r["success"], false);
    // No ontology.
    let r = run(&s, RRT, params(json!({}))).await;
    assert_eq!(r["success"], false);
    assert!(r["error"].as_str().unwrap().contains("ontology"), "{r}");

    // Ontology without relation types.
    let mut s = svc(true);
    state_mut(&mut s).ontology = Some(no_relations_ontology());
    let r = run(&s, RRT, params(json!({}))).await;
    assert_eq!(r["success"], false);

    // Only `extract: false` relation types.
    let mut s = svc(true);
    state_mut(&mut s).ontology = Some(extract_false_ontology());
    let r = run(&s, RRT, params(json!({}))).await;
    assert_eq!(r["success"], false);
    assert!(r.get("group_id").is_none(), "{r}");

    // Classifier failure mid-run carries group_id.
    let mut s = svc(true);
    state_mut(&mut s).ontology = Some(ontology());
    state_mut(&mut s).extractor = Arc::new(UnconfiguredExtractor);
    seed(&s);
    let r = run(&s, RRT, params(json!({}))).await;
    assert_eq!(r["success"], false);
    assert_eq!(r["group_id"], G, "{r}");
}

#[tokio::test(flavor = "multi_thread")]
async fn reprocess_relation_types_dry_run_and_applied() {
    let mut s = svc(true);
    state_mut(&mut s).ontology = Some(ontology());
    state_mut(&mut s).extractor = classifier("Person", "AUTHORED");
    seed(&s);

    let dry = run(&s, RRT, params(json!({"dry_run": true}))).await;
    assert_eq!(dry["would_reclassify_count"], 3, "{dry}");
    assert_eq!(dry["breakdown"], json!({"AUTHORED": 3}));
    assert!(dry["plan"][0]["old_type"].is_null(), "{dry}");
    assert_eq!(dry["failed_count"], 0, "{dry}");
    assert_eq!(dry["failed_batches"], 0, "{dry}");

    let applied = run(&s, RRT, params(json!({}))).await;
    assert_eq!(applied["success"], true);
    assert_eq!(applied["reclassified_count"], 3, "{applied}");
    assert_eq!(applied["failed_count"], 0, "{applied}");
    assert_eq!(applied["failed_batches"], 0, "{applied}");
    assert_eq!(applied["breakdown"], json!({"AUTHORED": 3}));

    // scope all re-runs over already-typed edges: nothing changes.
    let again = run(&s, RRT, params(json!({"scope": "all"}))).await;
    assert_eq!(again["reclassified_count"], 0, "{again}");
    assert_eq!(again["unchanged_count"], 3, "{again}");

    // The abstaining mock writes the UNCLASSIFIED sentinel.
    let mut s = svc(true);
    state_mut(&mut s).ontology = Some(ontology());
    seed(&s);
    let abstain = run(&s, RRT, params(json!({}))).await;
    assert_eq!(
        abstain["breakdown"],
        json!({"UNCLASSIFIED": 3}),
        "{abstain}"
    );
    // And off_ontology re-selects them; the plan is empty because the verdict is unchanged.
    let off = run(
        &s,
        RRT,
        params(json!({"dry_run": true, "scope": "off_ontology"})),
    )
    .await;
    assert_eq!(off["would_reclassify_count"], 0, "{off}");
    assert_eq!(off["breakdown"], json!({}));
}

#[tokio::test(flavor = "multi_thread")]
async fn reprocess_relation_types_negative() {
    let mut s = svc(true);
    state_mut(&mut s).ontology = Some(ontology());
    state_mut(&mut s).extractor = classifier("Person", "AUTHORED");
    seed(&s);
    let dry = run(&s, RRT, params(json!({"dry_run": true}))).await;
    let applied = run(&s, RRT, params(json!({}))).await;
    let failed = run(&s, RRT, params(json!({"scope": "bogus"}))).await;

    let mut v = dry.clone();
    remove_key(&mut v, "", "breakdown");
    assert_invalid(Kind::Result, RRT, "breakdown dropped", &v);
    let mut v = dry.clone();
    rename_key(&mut v, "/plan/0", "edge_id", "edge_uuid");
    assert_invalid(Kind::Result, RRT, "plan edge_id renamed", &v);
    let mut v = dry.clone();
    set(&mut v, "/breakdown/AUTHORED", json!("3"));
    assert_invalid(Kind::Result, RRT, "a string breakdown count", &v);

    let mut v = applied.clone();
    remove_key(&mut v, "", "group_id");
    assert_invalid(Kind::Result, RRT, "group_id dropped", &v);
    let mut v = applied.clone();
    set(&mut v, "/reclassified_count", json!(-1));
    assert_invalid(Kind::Result, RRT, "a negative count", &v);

    let mut v = failed.clone();
    set(&mut v, "/error", json!(7));
    assert_invalid(Kind::Result, RRT, "a non-string error", &v);
}

// ── knowledge_canonicalize_relations ─────────────────────────────────────────────────────

const CAN: &str = "knowledge_canonicalize_relations";

/// An ontology that declares edge direction, so `by_type` is populated.
fn directed_ontology() -> Arc<Ontology> {
    let mut o = (*ontology()).clone();
    for rt in o.relation_types.iter_mut() {
        if rt.name == "AUTHORED" {
            rt.source_types = vec!["Person".to_string()];
            rt.target_types = vec!["Organization".to_string()];
        }
    }
    Arc::new(o)
}

#[tokio::test(flavor = "multi_thread")]
async fn canonicalize_relations_empty_graph() {
    let mut s = svc(true);
    state_mut(&mut s).ontology = Some(ontology());
    let dry = run(&s, CAN, params(json!({"dry_run": true}))).await;
    assert_eq!(dry["total_edges"], 0);
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["by_type"], json!({}));
    assert!(dry.get("embedding_warning").is_none(), "{dry}");
    let real = run(&s, CAN, params(json!({}))).await;
    assert_eq!(real["dry_run"], false);
    assert_eq!(real["mapped_pct"], 0.0);
}

#[tokio::test(flavor = "multi_thread")]
async fn canonicalize_relations_dry_run_and_applied() {
    let mut s = svc(true);
    state_mut(&mut s).ontology = Some(ontology());
    seed(&s);
    let dry = run(&s, CAN, params(json!({"dry_run": true}))).await;
    assert_eq!(dry["total_edges"], 3, "{dry}");
    assert_eq!(dry["mapped_count"], 1, "{dry}");
    assert_eq!(dry["noise_count"], 1, "{dry}");
    assert_eq!(dry["residual_count"], 1, "{dry}");
    assert!(dry["mapped_pct"].is_number(), "{dry}");

    let applied = run(&s, CAN, params(json!({}))).await;
    assert_eq!(applied["dry_run"], false);
    assert_eq!(applied["mapped_count"], 1, "{applied}");
}

#[tokio::test(flavor = "multi_thread")]
async fn canonicalize_relations_embedding_warning_and_direction() {
    // No type has a description gloss, so the embedding fallback is skipped with a warning
    // (real run only).
    let mut o = (*ontology()).clone();
    for rt in o.relation_types.iter_mut() {
        rt.description = None;
    }
    let mut s = svc(true);
    state_mut(&mut s).ontology = Some(Arc::new(o));
    seed(&s);
    let r = run(&s, CAN, params(json!({}))).await;
    assert!(r["embedding_warning"].is_string(), "{r}");

    // A declared signature fills `by_type`: Alice(Person) -WROTE-> Bob(Person) is checked.
    let mut s = svc(true);
    state_mut(&mut s).ontology = Some(directed_ontology());
    {
        let db = db(&s);
        let conn = db.connect().unwrap();
        let mut alice = entity("Alice", "Person");
        alice.labels = vec!["Entity".into(), "Agent".into(), "Person".into()];
        let acme = entity("Acme", "Organization");
        conn.insert_entity(&alice).unwrap();
        conn.insert_entity(&acme).unwrap();
        // Reversed: the organization "wrote" the person, so the endpoints are swapped.
        conn.insert_relates_to_edge(&edge(&acme.uuid, &alice.uuid, "WROTE", "Acme wrote", None))
            .unwrap();
    }
    let dry = run(&s, CAN, params(json!({"dry_run": true}))).await;
    let by_type = dry["by_type"].as_object().unwrap();
    assert!(by_type.contains_key("AUTHORED"), "{dry}");
    let applied = run(&s, CAN, params(json!({}))).await;
    assert_eq!(applied["swapped_count"], dry["swapped_count"], "{applied}");
}

#[tokio::test(flavor = "multi_thread")]
async fn canonicalize_relations_negative() {
    let mut s = svc(true);
    state_mut(&mut s).ontology = Some(ontology());
    seed(&s);
    let real = run(&s, CAN, params(json!({}))).await;

    let mut v = real.clone();
    remove_key(&mut v, "", "by_type");
    assert_invalid(Kind::Result, CAN, "by_type dropped", &v);
    let mut v = real.clone();
    rename_key(&mut v, "", "mapped_count", "mapped");
    assert_invalid(Kind::Result, CAN, "mapped_count renamed", &v);
    let mut v = real.clone();
    set(&mut v, "/dry_run", json!("false"));
    assert_invalid(Kind::Result, CAN, "a string dry_run", &v);
    let mut v = real.clone();
    set(&mut v, "/residual_pct", json!("33"));
    assert_invalid(Kind::Result, CAN, "a string pct", &v);
    let mut v = real.clone();
    set(&mut v, "/by_type", json!({"AUTHORED": {"checked": 1}}));
    assert_invalid(Kind::Result, CAN, "an incomplete by_type entry", &v);
}

// ── knowledge_backfill_relation_types ────────────────────────────────────────────────────

const BRT: &str = "knowledge_backfill_relation_types";

#[tokio::test(flavor = "multi_thread")]
async fn backfill_relation_types_variants() {
    let s = svc(true);
    let empty = run(&s, BRT, params(json!({}))).await;
    assert_eq!(empty["total_edges"], 0);
    assert_eq!(empty["backfilled"], 0);

    seed(&s);
    let dry = run(&s, BRT, params(json!({"dry_run": true}))).await;
    assert_eq!(dry["total_edges"], 3, "{dry}");
    assert_eq!(dry["backfilled"], 3, "{dry}");
    assert_eq!(dry["dry_run"], true);
    let real = run(&s, BRT, params(json!({}))).await;
    assert_eq!(real["dry_run"], false);
    assert_eq!(real["backfilled"], 3, "{real}");

    // Idempotent: nothing left to backfill.
    let again = run(&s, BRT, params(json!({}))).await;
    assert_eq!(again["backfilled"], 0, "{again}");

    let mut v = real.clone();
    remove_key(&mut v, "", "total_edges");
    assert_invalid(Kind::Result, BRT, "total_edges dropped", &v);
    let mut v = real.clone();
    set(&mut v, "/backfilled", json!(1.5));
    assert_invalid(Kind::Result, BRT, "a fractional count", &v);
    let mut v = real.clone();
    set(&mut v, "/group_id", json!(null));
    assert_invalid(Kind::Result, BRT, "a null group_id", &v);
    let mut v = real.clone();
    rename_key(&mut v, "", "dry_run", "dryRun");
    assert_invalid(Kind::Result, BRT, "dry_run renamed", &v);
}

// ── knowledge_backfill_summary_embeddings ────────────────────────────────────────────────

const BSE: &str = "knowledge_backfill_summary_embeddings";

#[tokio::test(flavor = "multi_thread")]
async fn backfill_summary_embeddings_variants() {
    let s = svc(true);
    let empty = run(&s, BSE, params(json!({}))).await;
    assert_eq!(empty["total_entities"], 0);
    let empty_dry = run(&s, BSE, params(json!({"dry_run": true}))).await;
    assert_eq!(empty_dry["dry_run"], true);

    seed(&s);
    let dry = run(&s, BSE, params(json!({"dry_run": true}))).await;
    assert_eq!(dry["total_entities"], 3, "{dry}");
    assert_eq!(dry["backfilled"], 3, "{dry}");
    let real = run(&s, BSE, params(json!({}))).await;
    assert_eq!(real["dry_run"], false);
    assert_eq!(real["backfilled"], 3, "{real}");

    let mut v = real.clone();
    remove_key(&mut v, "", "total_entities");
    assert_invalid(Kind::Result, BSE, "total_entities dropped", &v);
    let mut v = real.clone();
    rename_key(&mut v, "", "backfilled", "embedded");
    assert_invalid(Kind::Result, BSE, "backfilled renamed", &v);
    let mut v = real.clone();
    set(&mut v, "/dry_run", json!(0));
    assert_invalid(Kind::Result, BSE, "a numeric dry_run", &v);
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

/// One recorded zero-vector row of each kind in group `G`, plus one stale record entry (a name row
/// whose entity does not exist), and the indexes built.
fn seed_zero_rows(s: &Svc) {
    let db = db(s);
    let conn = db.connect().unwrap();
    let zero = vec![0.0f32; 4];
    for (uuid, name) in [("e1", "alpha name"), ("e2", "beta name")] {
        let mut e = entity(name, "Entity");
        e.uuid = uuid.to_string();
        e.name_embedding = zero.clone();
        e.summary_embedding = zero.clone();
        e.summary = format!("{name} summary");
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
    let mut r = edge("e1", "e2", "REL", "alpha relates to beta", None);
    r.uuid = "r1".to_string();
    r.fact_embedding = zero;
    conn.insert_relates_to_edge(&r).unwrap();
    record(&db, G, ZeroKind::Name, "e1");
    record(&db, G, ZeroKind::Summary, "e1");
    record(&db, G, ZeroKind::Content, "ep1");
    record(&db, G, ZeroKind::Fact, "r1");
    record(&db, G, ZeroKind::Name, "gone");
    conn.build_indices_and_constraints().unwrap();
    s.state
        .indices_built
        .store(true, std::sync::atomic::Ordering::SeqCst);
}

/// A service with HashEmbedder (the mock embedder returns all-zero vectors, which a repair rejects)
/// and the zero-vector fixture seeded.
fn zero_rows_svc() -> Svc {
    let mut s = svc(true);
    state_mut(&mut s).embedder = Arc::new(lcg_core::embedder::HashEmbedder::new(4));
    seed_zero_rows(&s);
    s
}

/// An index DDL whose rebuild of one kind fails.
struct FailingCreate {
    real: DbIndexDdl,
    kind: IndexKind,
}

impl IndexDdl for FailingCreate {
    fn drop_index(&self, kind: IndexKind) -> Result<(), Error> {
        self.real.drop_index(kind)
    }
    fn create_index(&self, kind: IndexKind) -> Result<(), Error> {
        if kind == self.kind {
            return Err(Error::Ipc("injected rebuild failure".to_string()));
        }
        self.real.create_index(kind)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn reembed_missing_variants() {
    // Empty graph, dry and real: every kind is reported, with zeroes.
    let s = svc(true);
    let empty = run(&s, REM, params(json!({}))).await;
    assert_eq!(empty["kinds"]["fact"]["candidates"], 0, "{empty}");
    let empty_dry = run(&s, REM, params(json!({"dry_run": true}))).await;
    assert_eq!(empty_dry["dry_run"], true);

    let s = zero_rows_svc();
    let dry = run(&s, REM, params(json!({"dry_run": true}))).await;
    assert_eq!(dry["kinds"]["name"]["candidates"], 2, "{dry}");
    assert_eq!(dry["kinds"]["name"]["skipped_no_source"], 1, "{dry}");
    assert_eq!(dry["kinds"]["name"]["reembedded"], 0, "{dry}");

    // A kinds subset: the others are still reported, as zeroes.
    let fact_only = run(&s, REM, params(json!({"kinds": ["fact"]}))).await;
    assert_eq!(fact_only["kinds"]["fact"]["reembedded"], 1, "{fact_only}");
    assert_eq!(fact_only["kinds"]["name"]["candidates"], 0, "{fact_only}");

    let real = run(&s, REM, params(json!({}))).await;
    assert_eq!(real["kinds"]["name"]["reembedded"], 1, "{real}");
    assert_eq!(real["kinds"]["summary"]["reembedded"], 1, "{real}");
    assert_eq!(real["kinds"]["content"]["reembedded"], 1, "{real}");
    assert!(real.get("cancelled").is_none(), "{real}");
    assert!(real.get("index_rebuild_errors").is_none(), "{real}");

    // A cancelled run reports `cancelled: true`.
    let s = zero_rows_svc();
    s.state.cancel_token.cancel();
    let cancelled = run(&s, REM, params(json!({}))).await;
    assert_eq!(cancelled["cancelled"], true, "{cancelled}");

    // A failed index rebuild is reported in `index_rebuild_errors` (driven through the entry point
    // that takes an injectable DDL; the handler passes the real one).
    let s = zero_rows_svc();
    let ddl: Arc<dyn IndexDdl> = Arc::new(FailingCreate {
        real: DbIndexDdl::new(db(&s)),
        kind: IndexKind::Fact,
    });
    let failed = reembed_missing_with_ddl(
        Arc::clone(&s.state),
        ReembedParams {
            group_id: G.to_string(),
            kinds: ZeroKind::ALL.to_vec(),
            dry_run: false,
            retry_policy: None,
        },
        None,
        Some(ddl),
    )
    .await
    .unwrap();
    assert_valid(Kind::Result, REM, &failed);
    assert_eq!(
        failed["index_rebuild_errors"][0]["kind"], "fact",
        "{failed}"
    );

    // Negative cases on the full real result.
    let mut v = real.clone();
    remove_key(&mut v, "/kinds", "content");
    assert_invalid(Kind::Result, REM, "a kind missing from kinds", &v);
    let mut v = real.clone();
    rename_key(&mut v, "/kinds/name", "reembedded", "repaired");
    assert_invalid(Kind::Result, REM, "reembedded renamed", &v);
    let mut v = real.clone();
    set(&mut v, "/kinds/fact/failed", json!("0"));
    assert_invalid(Kind::Result, REM, "a string count", &v);
    let mut v = real.clone();
    remove_key(&mut v, "", "dry_run");
    assert_invalid(Kind::Result, REM, "dry_run dropped", &v);
    let mut v = failed.clone();
    set(&mut v, "/index_rebuild_errors/0", json!({"kind": "fact"}));
    assert_invalid(
        Kind::Result,
        REM,
        "an index_rebuild_errors entry without error",
        &v,
    );
}

// ── coverage ─────────────────────────────────────────────────────────────────────────────

#[test]
fn every_method_is_covered() {
    let covered = [RET, RRT, CAN, BRT, BSE, REM];
    for m in covered {
        assert!(Kind::Result.applies_to(m), "{m} is not a dispatched method");
    }
    assert!(UNEXERCISED.is_empty());
}
