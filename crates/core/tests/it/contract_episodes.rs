//! Issue #937 / ADR-0937: real responses of the episode and document methods must validate
//! against their committed result schemas in `contract/`, and a deliberately broken copy of each
//! must be rejected. Every response here comes from `handlers::dispatch` against a real `Db`.

use crate::common;

use common::{
    assert_invalid, assert_valid, call, remove_key, rename_key, result_of, set, svc, Svc,
};
use lcg_core::contract::Kind;
use serde_json::{json, Value};

/// Methods this file cannot drive, with the reason.
const UNEXERCISED: &[(&str, &str)] = &[];

const G: &str = "g1";

/// Calls `method`, asserts the response is a JSON-RPC result that is a JSON object and validates
/// against the committed schema, and returns the result.
async fn ok(s: &Svc, method: &str, params: Value) -> Value {
    let resp = call(s, method, params).await;
    let result = result_of(&resp);
    assert!(
        result.is_object(),
        "{method}: result is not an object: {result}"
    );
    assert_valid(Kind::Result, method, &result);
    result
}

/// Asserts that dropping `key` from the object at `ptr`, and renaming it, are both rejected.
fn breaks(method: &str, result: &Value, ptr: &str, key: &str) {
    let mut dropped = result.clone();
    remove_key(&mut dropped, ptr, key);
    assert_invalid(
        Kind::Result,
        method,
        &format!("`{key}` removed at {ptr:?}"),
        &dropped,
    );
    let mut renamed = result.clone();
    rename_key(&mut renamed, ptr, key, &format!("{key}_x"));
    assert_invalid(
        Kind::Result,
        method,
        &format!("`{key}` renamed at {ptr:?}"),
        &renamed,
    );
}

/// Asserts that replacing the value at `ptr` with `new` is rejected.
fn retyped(method: &str, result: &Value, ptr: &str, new: Value) {
    let mut bad = result.clone();
    set(&mut bad, ptr, new.clone());
    assert_invalid(
        Kind::Result,
        method,
        &format!("{ptr} = {new} (retyped)"),
        &bad,
    );
}

const DOC_V1: &str = "intro line\n\n# Alpha\n\nalpha body one\n\n# Beta\n\nbeta body one\n";
const DOC_V2: &str = "intro line\n\n# Alpha\n\nalpha body TWO\n\n# Beta\n\nbeta body one\n\n# Gamma\n\ngamma body new\n";
const DOC_V3: &str = "intro line\n\n# Alpha\n\nalpha body TWO\n\n# Gamma\n\ngamma body new\n";

async fn chunk(s: &Svc, group: &str, chunk_id: &str, source_file: &str, text: &str) -> Value {
    ok(
        s,
        "knowledge_process_chunk",
        json!({
            "group_id": group,
            "chunk_id": chunk_id,
            "source_file": source_file,
            "chunk_text": text,
        }),
    )
    .await
}

#[test]
fn unexercised_is_empty_or_documented() {
    for (m, why) in UNEXERCISED {
        assert!(!why.is_empty(), "{m}: UNEXERCISED needs a reason");
    }
}

#[tokio::test]
async fn process_document_commit_change_unchanged() {
    let s = svc(true);
    let m = "knowledge_process_document";

    // First revision: everything added, no previous revision.
    let first = ok(
        &s,
        m,
        json!({"group_id": G, "doc_id": "d1", "content": DOC_V1, "title": "T",
               "source_path": "notes/d1.md", "origin": "primary"}),
    )
    .await;
    assert_eq!(first["status"], "committed");
    assert!(first["previous_revision_id"].is_null());
    assert!(first["committed_at"].is_string());
    assert!(!first["chunks"].as_array().unwrap().is_empty());
    assert!(first["chunks"][0]["episode_uuids"].is_array());
    // Negative tests on the committed shape.
    breaks(m, &first, "", "revision_id");
    breaks(m, &first, "", "status");
    breaks(m, &first, "", "chunks");
    breaks(m, &first, "", "extraction_calls");
    breaks(m, &first, "", "duration_seconds");
    breaks(m, &first, "/chunks/0", "classification");
    breaks(m, &first, "/chunks/0", "episode_uuids");
    breaks(m, &first, "/chunks/0", "content_hash");
    // #976: the summed extraction counters, same names and shapes as `knowledge_process_chunk`.
    breaks(m, &first, "", "edges_literal_repointed");
    breaks(m, &first, "", "edges_group_collapsed");
    breaks(m, &first, "", "edges_dropped_malformed");
    breaks(m, &first, "", "edges_endpoint_duplicate_tie");
    breaks(m, &first, "", "dedup_paths");
    breaks(m, &first, "/dedup_paths", "short_name");
    breaks(m, &first, "/dedup_paths", "alias_ambiguous");
    breaks(m, &first, "/dedup_paths", "commit_rebind");
    breaks(m, &first, "/dedup_paths", "commit_rebind_ambiguous");
    retyped(m, &first, "/edges_group_flagged", json!("0"));
    retyped(m, &first, "/dedup_paths/exact_name", json!(1.5));
    retyped(m, &first, "/status", json!("pending"));
    retyped(m, &first, "/chunks/0/classification", json!("removed"));
    retyped(m, &first, "/extraction_calls", json!("3"));
    retyped(m, &first, "/committed_at", json!("2026-01-01 00:00:00"));

    // Second revision: one chunk changed, one added, one unchanged.
    let second = ok(
        &s,
        m,
        json!({"group_id": G, "doc_id": "d1", "content": DOC_V2, "title": "T",
               "source_path": "notes/d1.md", "origin": "primary"}),
    )
    .await;
    assert_eq!(second["status"], "committed");
    assert_eq!(second["previous_revision_id"], first["revision_id"]);
    assert!(!second["superseded_episode_uuids"]
        .as_array()
        .unwrap()
        .is_empty());
    let classes: Vec<&str> = second["chunks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["classification"].as_str().unwrap())
        .collect();
    for c in ["changed", "added", "unchanged"] {
        assert!(classes.contains(&c), "{c} missing in {classes:?}");
    }
    retyped(m, &second, "/previous_revision_id", json!(7));

    // Third revision: a chunk is dropped from the document.
    let third = ok(
        &s,
        m,
        json!({"group_id": G, "doc_id": "d1", "content": DOC_V3, "title": "T",
               "source_path": "notes/d1.md", "origin": "primary"}),
    )
    .await;
    assert!(!third["removed"].as_array().unwrap().is_empty(), "{third}");
    assert!(!third["retired_episode_uuids"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(third["removed"][0]["classification"], "removed");
    breaks(m, &third, "/removed/0", "episode_uuids");
    breaks(m, &third, "/removed/0", "name");
    breaks(m, &third, "/removed/0", "heading_path");
    breaks(m, &third, "", "retired_episode_uuids");
    retyped(m, &third, "/removed/0/classification", json!("added"));

    // Byte-identical resubmission with the same metadata: the unchanged no-op.
    let third = ok(
        &s,
        m,
        json!({"group_id": G, "doc_id": "d1", "content": DOC_V3, "title": "T",
               "source_path": "notes/d1.md", "origin": "primary"}),
    )
    .await;
    assert_eq!(third["status"], "unchanged");
    assert_eq!(third["extraction_calls"], 0);
    assert!(third.get("committed_at").is_none());
    // #976: every counter is present and 0 when nothing was extracted.
    assert_eq!(third["edges_literal_repointed"], 0);
    assert!(third["dedup_paths"]
        .as_object()
        .unwrap()
        .values()
        .all(|v| v == 0));
    breaks(m, &third, "", "edges_swapped");
    breaks(m, &third, "/dedup_paths", "short_name");
    breaks(m, &third, "", "chunks");
    retyped(m, &third, "/revision_id", Value::Null);

    // An explicit null on an omitted-only field is not what the handler emits.
    let mut with_null = third.clone();
    with_null["deadline_exceeded"] = Value::Null;
    assert_invalid(Kind::Result, m, "deadline_exceeded: null", &with_null);
}

#[tokio::test]
async fn preview_chunks_shape() {
    let s = svc(true);
    let m = "knowledge_preview_chunks";
    let r = ok(&s, m, json!({"content": DOC_V1})).await;
    assert!(r["chunk_count"].as_u64().unwrap() >= 3);
    assert!(!r["document_map"].as_array().unwrap().is_empty());
    breaks(m, &r, "", "chunks");
    breaks(m, &r, "", "chunk_count");
    breaks(m, &r, "", "document_map");
    breaks(m, &r, "", "byte_len");
    breaks(m, &r, "/chunks/0", "units");
    breaks(m, &r, "/chunks/0", "char_count");
    breaks(m, &r, "/chunks/0/units/0", "byte_end");
    breaks(m, &r, "/document_map/0", "level");
    retyped(m, &r, "/chunk_count", json!("3"));
    retyped(m, &r, "/chunks/0/heading_path", json!("Alpha"));
}

#[tokio::test]
async fn add_episode_and_delete_episode() {
    let s = svc(true);
    let add = "knowledge_add_episode";
    let r = ok(
        &s,
        add,
        json!({"group_id": G, "name": "ep", "episode_body": "Alice works at Acme.",
               "source_description": "free form", "reference_time": "2026-01-01T00:00:00Z"}),
    )
    .await;
    let uuid = r["episode_uuid"].as_str().unwrap().to_string();
    breaks(add, &r, "", "episode_uuid");
    retyped(add, &r, "/episode_uuid", json!(1));

    let del = "knowledge_delete_episode";
    let d = ok(&s, del, json!({"episode_uuid": uuid})).await;
    assert_eq!(d["status"], "deleted");
    breaks(del, &d, "", "status");
    retyped(del, &d, "/status", json!(true));
    // Deleting an unknown uuid still reports `deleted`.
    let again = ok(&s, del, json!({"episode_uuid": uuid})).await;
    assert_eq!(again["status"], "deleted");
}

#[tokio::test]
async fn get_episodes_unpaged_paged_and_projected() {
    let s = svc(true);
    let m = "knowledge_get_episodes";

    // Empty graph.
    let empty = ok(&s, m, json!({})).await;
    assert_eq!(empty["count"], 0);
    let empty_paged = ok(&s, m, json!({"cursor": ""})).await;
    assert!(empty_paged["next_cursor"].is_null());

    // A free-form episode, a chunk episode (source_file + chunk_id) and a document-mode episode.
    let added = ok(
        &s,
        "knowledge_add_episode",
        json!({"group_id": G, "name": "plain", "episode_body": "Alice works at Acme.",
               "source_description": "", "attributes": {"k": "v"},
               "reference_time": "2026-01-01T00:00:00Z", "doc_id": "plain-doc"}),
    )
    .await;
    chunk(&s, G, "c1", "src/a.md", "Alice works at Acme.").await;
    ok(
        &s,
        "knowledge_process_document",
        json!({"group_id": G, "doc_id": "d1", "content": DOC_V1, "source_path": "notes/d1.md"}),
    )
    .await;
    // Supersede the chunk episode so the superseded_* fields appear.
    ok(
        &s,
        "knowledge_mark_chunk_removed",
        json!({"group_ids": [G], "chunk_id": "c1"}),
    )
    .await;

    let all = ok(&s, m, json!({"group_id": G, "last_n": 50})).await;
    let eps = all["episodes"].as_array().unwrap();
    assert!(eps.len() >= 5, "{all}");
    assert!(all.get("next_cursor").is_none());
    assert!(eps.iter().any(|e| e.get("superseded_at").is_some()));
    assert!(eps.iter().any(|e| e.get("revision_id").is_some()));
    assert!(eps.iter().any(|e| e.get("source_file").is_some()));
    assert!(eps.iter().any(|e| e.get("doc_id").is_some()));
    // The free-form episode has no source_file / chunk_id.
    let plain = eps
        .iter()
        .find(|e| e["uuid"] == added["episode_uuid"])
        .unwrap();
    assert!(plain.get("source_file").is_none());

    breaks(m, &all, "/episodes/0", "uuid");
    breaks(m, &all, "/episodes/0", "content");
    breaks(m, &all, "/episodes/0", "created_at");
    breaks(m, &all, "/episodes/0", "source_description");
    breaks(m, &all, "/episodes/0", "entity_edges");
    breaks(m, &all, "", "count");
    breaks(m, &all, "", "episodes");
    retyped(
        m,
        &all,
        "/episodes/0/created_at",
        json!("2026-01-01T00:00:00Z"),
    );
    retyped(m, &all, "/episodes/0/entity_edges", json!("u1"));
    retyped(m, &all, "/count", json!("2"));

    // Paged, not projected: full episodes plus next_cursor.
    let paged = ok(&s, m, json!({"group_id": G, "last_n": 2, "cursor": ""})).await;
    assert_eq!(paged["count"], 2);
    let cursor = paged["next_cursor"]
        .as_str()
        .expect("more pages")
        .to_string();
    let next = ok(&s, m, json!({"group_id": G, "last_n": 2, "cursor": cursor})).await;
    assert_eq!(next["count"], 2);

    // Projected.
    let proj = ok(
        &s,
        m,
        json!({"group_id": G, "fields": ["uuid", "created_at", "superseded_at", "heading_path"]}),
    )
    .await;
    assert!(proj["episodes"][0].get("content").is_none());
    assert!(proj["next_cursor"].is_null());
    breaks(m, &proj, "", "next_cursor");
    retyped(m, &proj, "/next_cursor", json!(5));
    retyped(m, &proj, "/episodes/0/uuid", json!(3));
    retyped(m, &proj, "/episodes/0/created_at", json!("yesterday"));

    // Name prefix pages too.
    let pre = ok(&s, m, json!({"group_id": G, "name_prefix": "plain"})).await;
    assert_eq!(pre["count"], 1);

    // Uuid filter, including the empty one.
    let one = ok(&s, m, json!({"uuids": [added["episode_uuid"]]})).await;
    assert_eq!(one["count"], 1);
    let none = ok(&s, m, json!({"uuids": []})).await;
    assert_eq!(none["count"], 0);
    let none_paged = ok(&s, m, json!({"uuids": [], "fields": ["uuid"]})).await;
    assert!(none_paged["next_cursor"].is_null());
}

#[tokio::test]
async fn delete_by_source_and_chunk_episode_with_orphans() {
    let s = svc(true);
    let by_source = "knowledge_delete_by_source";
    let by_chunk = "knowledge_delete_chunk_episode";

    chunk(&s, G, "c1", "src/a.md", "Alice works at Acme.").await;
    let r = ok(
        &s,
        by_source,
        json!({"group_ids": [G], "source_file": "src/a.md"}),
    )
    .await;
    assert_eq!(r["deleted_count"], 1);
    assert!(r["orphaned_entity_count"].as_u64().unwrap() > 0);
    assert_eq!(r["pruned_entity_count"], 0);
    breaks(by_source, &r, "", "deleted_uuids");
    breaks(by_source, &r, "", "deleted_count");
    breaks(by_source, &r, "", "orphaned_entity_uuids");
    breaks(by_source, &r, "", "pruned_edge_count");
    breaks(by_source, &r, "", "source_file");
    retyped(by_source, &r, "/deleted_count", json!("1"));
    retyped(by_source, &r, "/deleted_uuids", json!("u"));

    // Nothing left to delete.
    let none = ok(
        &s,
        by_source,
        json!({"group_ids": [G], "source_file": "src/a.md", "prune_orphans": true}),
    )
    .await;
    assert_eq!(none["deleted_count"], 0);

    // With pruning: the orphans are deleted too.
    chunk(&s, G, "c2", "src/b.md", "Alice works at Acme.").await;
    let pruned = ok(
        &s,
        by_chunk,
        json!({"group_ids": [G], "chunk_id": "c2", "prune_orphans": true}),
    )
    .await;
    assert_eq!(pruned["deleted_count"], 1);
    assert!(pruned["pruned_entity_count"].as_u64().unwrap() > 0);
    assert!(pruned["pruned_edge_count"].as_u64().unwrap() > 0);
    breaks(by_chunk, &pruned, "", "chunk_id");
    breaks(by_chunk, &pruned, "", "deleted_uuids");
    breaks(by_chunk, &pruned, "", "orphaned_entity_count");
    breaks(by_chunk, &pruned, "", "pruned_entity_count");
    retyped(by_chunk, &pruned, "/success", json!("yes"));

    // Without pruning.
    chunk(&s, G, "c3", "src/c.md", "Alice works at Acme.").await;
    let plain = ok(&s, by_chunk, json!({"group_ids": [G], "chunk_id": "c3"})).await;
    assert_eq!(plain["pruned_entity_count"], 0);
    assert_eq!(plain["deleted_count"], 1);
}

#[tokio::test]
async fn mark_chunk_removed_and_repeat() {
    let s = svc(true);
    let m = "knowledge_mark_chunk_removed";
    chunk(&s, G, "c1", "src/a.md", "Alice works at Acme.").await;
    let r = ok(&s, m, json!({"group_ids": [G], "chunk_id": "c1"})).await;
    assert_eq!(r["superseded_count"], 1);
    breaks(m, &r, "", "superseded_uuids");
    breaks(m, &r, "", "superseded_count");
    breaks(m, &r, "", "superseded_at");
    breaks(m, &r, "", "chunk_id");
    retyped(m, &r, "/superseded_at", Value::Null);
    retyped(m, &r, "/superseded_at", json!("2026-01-01 00:00:00"));
    retyped(m, &r, "/superseded_count", json!(1.5));

    // Idempotent repeat: nothing superseded, the instant is still reported.
    let again = ok(&s, m, json!({"group_ids": [G], "chunk_id": "c1"})).await;
    assert_eq!(again["superseded_count"], 0);
    assert!(again["superseded_at"].is_string());
}

#[tokio::test]
async fn supersede_document_records_then_already_recorded() {
    let s = svc(true);
    let m = "knowledge_supersede_document";
    for (name, doc) in [("old", "doc-old"), ("new", "doc-new")] {
        ok(
            &s,
            "knowledge_add_episode",
            json!({"group_id": G, "name": name, "episode_body": "Alice works at Acme.",
                   "doc_id": doc}),
        )
        .await;
    }
    let params = json!({"group_id": G, "superseding_doc_id": "doc-new",
                        "superseded_doc_id": "doc-old", "effective_at": "2026-02-01T10:00:00+02:00"});
    let r = ok(&s, m, params.clone()).await;
    assert_eq!(r["already_recorded"], false);
    assert_eq!(r["superseded_count"], 1);
    assert!(r["effective_at"].as_str().unwrap().ends_with('Z'));
    breaks(m, &r, "", "already_recorded");
    breaks(m, &r, "", "recorded_at");
    breaks(m, &r, "", "effective_at");
    breaks(m, &r, "", "superseded_uuids");
    breaks(m, &r, "", "superseding_doc_id");
    retyped(m, &r, "/already_recorded", json!("no"));
    retyped(m, &r, "/recorded_at", json!("2026-01-01 00:00:00"));

    let again = ok(&s, m, params).await;
    assert_eq!(again["already_recorded"], true);
    assert_eq!(again["superseded_count"], 0);
    assert_eq!(again["superseded_uuids"], json!([]));
    assert_eq!(again["recorded_at"], r["recorded_at"]);
}

#[tokio::test]
async fn retire_document_effective_and_noop() {
    let s = svc(true);
    let m = "knowledge_retire_document";
    ok(
        &s,
        "knowledge_add_episode",
        json!({"group_id": G, "name": "e", "episode_body": "Alice works at Acme.",
               "doc_id": "doc-r"}),
    )
    .await;
    // A future effective_at: the retirement is scheduled.
    let r = ok(
        &s,
        m,
        json!({"group_id": G, "doc_id": "doc-r", "effective_at": "2099-01-01T00:00:00Z"}),
    )
    .await;
    assert_eq!(r["superseded_count"], 1);
    assert!(r["superseded_at"].is_string());
    assert!(r["effective_at"].is_string());
    assert!(r["existing_retirement_at"].is_null());
    breaks(m, &r, "", "superseded_at");
    breaks(m, &r, "", "effective_at");
    breaks(m, &r, "", "existing_retirement_at");
    breaks(m, &r, "", "superseded_uuids");
    breaks(m, &r, "", "doc_id");
    retyped(m, &r, "/superseded_at", json!("2099-01-01 00:00:00"));
    retyped(m, &r, "/superseded_count", json!("1"));

    // Repeat with no effective_at: a retirement scheduled for later is moved earlier, to now.
    let moved = ok(&s, m, json!({"group_id": G, "doc_id": "doc-r"})).await;
    assert_eq!(moved["superseded_count"], 1);
    assert!(moved["effective_at"].is_null());
    assert!(moved["existing_retirement_at"].is_null());

    // And again: now a no-op reporting the retirement already in effect.
    let noop = ok(&s, m, json!({"group_id": G, "doc_id": "doc-r"})).await;
    assert_eq!(noop["superseded_count"], 0);
    assert!(noop["superseded_at"].is_null());
    assert!(noop["existing_retirement_at"].is_string());
    breaks(m, &noop, "", "existing_retirement_at");
    retyped(
        m,
        &noop,
        "/existing_retirement_at",
        json!("2026-01-01 00:00:00"),
    );

    // Retire without effective_at on a fresh document.
    ok(
        &s,
        "knowledge_add_episode",
        json!({"group_id": G, "name": "e2", "episode_body": "Alice works at Acme.",
               "doc_id": "doc-r2"}),
    )
    .await;
    let now = ok(&s, m, json!({"group_id": G, "doc_id": "doc-r2"})).await;
    assert_eq!(now["superseded_count"], 1);
    assert!(now["effective_at"].is_null());
}

#[tokio::test]
async fn stamp_origin_dry_run_and_real() {
    let s = svc(true);
    let m = "knowledge_stamp_origin";
    ok(
        &s,
        "knowledge_add_episode",
        json!({"group_id": G, "name": "e", "episode_body": "Alice works at Acme.",
               "source_description": "wiki/page.md:c1", "doc_id": "wiki-doc"}),
    )
    .await;
    ok(
        &s,
        "knowledge_add_episode",
        json!({"group_id": G, "name": "e2", "episode_body": "Bob works at Acme.",
               "source_description": "wiki/other.md:c1"}),
    )
    .await;
    let rules = json!([{"origin": "derived", "source_path_prefix": "wiki/"}]);

    let dry = ok(
        &s,
        m,
        json!({"group_id": G, "rules": rules, "dry_run": true}),
    )
    .await;
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["changed"], 2);
    assert_eq!(dry["truncated"], false);
    let changes = dry["changes"].as_array().unwrap();
    assert!(changes.iter().any(|c| c["doc_id"].is_null()));
    assert!(changes.iter().any(|c| c["doc_id"] == "wiki-doc"));
    breaks(m, &dry, "", "changes");
    breaks(m, &dry, "", "matched");
    breaks(m, &dry, "", "truncated");
    breaks(m, &dry, "", "dry_run");
    breaks(m, &dry, "/changes/0", "from");
    breaks(m, &dry, "/changes/0", "to");
    breaks(m, &dry, "/changes/0", "doc_id");
    retyped(m, &dry, "/changes/0/to", json!("wiki"));
    retyped(m, &dry, "/changed", json!("2"));

    let real = ok(&s, m, json!({"group_id": G, "rules": rules})).await;
    assert_eq!(real["dry_run"], false);
    assert_eq!(real["changed"], 2);
    // Idempotent: everything is now at its target.
    let repeat = ok(&s, m, json!({"group_id": G, "rules": rules})).await;
    assert_eq!(repeat["changed"], 0);
    assert_eq!(repeat["unchanged"], 2);
    assert_eq!(repeat["changes"], json!([]));
}

#[tokio::test]
async fn move_document_dry_run_and_real() {
    let s = svc(true);
    let m = "knowledge_move_document";
    ok(
        &s,
        "knowledge_process_document",
        json!({"group_id": G, "doc_id": "old-id", "content": DOC_V1,
               "source_path": "notes/old.md"}),
    )
    .await;

    // Identity by doc_id only.
    let dry = ok(
        &s,
        m,
        json!({"group_id": G, "dry_run": true,
               "moves": [{"from": {"doc_id": "old-id"}, "to": {"doc_id": "new-id"}}]}),
    )
    .await;
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["moved"], 1);
    assert!(dry["episodes_rekeyed"].as_u64().unwrap() > 0);
    assert_eq!(dry["moves"][0]["from"], json!({"doc_id": "old-id"}));
    breaks(m, &dry, "", "moves");
    breaks(m, &dry, "", "episodes_rekeyed");
    breaks(m, &dry, "", "moved");
    breaks(m, &dry, "", "dry_run");
    breaks(m, &dry, "/moves/0", "from");
    breaks(m, &dry, "/moves/0", "episodes");
    breaks(m, &dry, "/moves/0", "chunk_ids_rewritten");
    retyped(m, &dry, "/moves/0/from", json!("old-id"));
    retyped(m, &dry, "/moves/0/episodes", json!("2"));

    let real = ok(
        &s,
        m,
        json!({"group_id": G,
               "moves": [{"from": {"doc_id": "old-id"}, "to": {"doc_id": "new-id"}}]}),
    )
    .await;
    assert_eq!(real["dry_run"], false);

    // Identity by doc_id and source path, rewriting chunk ids.
    let both = ok(
        &s,
        m,
        json!({"group_id": G,
               "moves": [{"from": {"doc_id": "new-id", "source_path": "notes/old.md"},
                          "to": {"doc_id": "newer-id", "source_path": "notes/new.md"},
                          "chunk_id_prefix": {"from": "old-id::", "to": "newer-id::"}}]}),
    )
    .await;
    assert!(both["moves"][0]["chunk_ids_rewritten"].as_u64().unwrap() > 0);
    assert_eq!(
        both["moves"][0]["to"],
        json!({"doc_id": "newer-id", "source_path": "notes/new.md"})
    );
}

#[tokio::test]
async fn delete_by_group_dry_run_real_and_unbound_impacts() {
    let s = svc(true);
    let m = "knowledge_delete_by_group";
    chunk(&s, G, "c1", "src/a.md", "Alice works at Acme.").await;
    chunk(&s, "g2", "c2", "src/b.md", "Alice works at Acme.").await;

    let dry = ok(&s, m, json!({"group_ids": [G, "g2"], "dry_run": true})).await;
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["groups"].as_array().unwrap().len(), 2);
    assert_eq!(dry["applied_seq_reset"], false);
    breaks(m, &dry, "", "groups");
    breaks(m, &dry, "", "unbound_impacts");
    breaks(m, &dry, "", "applied_seq_reset");
    breaks(m, &dry, "", "dry_run");
    breaks(m, &dry, "/groups/0", "entities");
    breaks(m, &dry, "/groups/0", "episodes");
    breaks(m, &dry, "/groups/0", "edges");
    breaks(m, &dry, "/groups/0", "group_id");
    retyped(m, &dry, "/groups", json!({"g1": 1}));
    retyped(m, &dry, "/groups/0/episodes", json!("1"));

    let real = ok(&s, m, json!({"group_ids": [G], "confirm": true})).await;
    assert_eq!(real["dry_run"], false);
    assert_eq!(real["groups"][0]["episodes"], 1);
    // An unknown group purges nothing.
    let empty = ok(&s, m, json!({"group_ids": ["nope"], "confirm": true})).await;
    assert_eq!(empty["groups"][0]["entities"], 0);

    // A shape with an unbound impact validates (and one with a broken entry does not).
    let mut with_impact = real.clone();
    with_impact["unbound_impacts"] = json!([{"group_id": "g2", "pointer_count": 3}]);
    assert_valid(Kind::Result, m, &with_impact);
    let mut bad = with_impact.clone();
    rename_key(&mut bad, "/unbound_impacts/0", "pointer_count", "count");
    assert_invalid(
        Kind::Result,
        m,
        "unbound_impacts[0].pointer_count renamed",
        &bad,
    );
}

#[tokio::test]
async fn get_entities_by_source_with_and_without_matches() {
    let s = svc(true);
    let m = "knowledge_get_entities_by_source";
    chunk(&s, G, "c1", "src/a.md", "Alice works at Acme.").await;
    let r = ok(&s, m, json!({"source": "src/a.md", "group_ids": [G]})).await;
    assert_eq!(r["count"], 2);
    assert_eq!(r["nodes"].as_array().unwrap().len(), 2);
    let n = &r["nodes"][0];
    assert!(n["source_descriptions"][0]
        .as_str()
        .unwrap()
        .starts_with("src/a.md:"));
    breaks(m, &r, "", "nodes");
    breaks(m, &r, "", "count");
    breaks(m, &r, "", "source");
    for key in [
        "uuid",
        "name",
        "group_id",
        "labels",
        "kind",
        "created_at",
        "ingested_at",
        "summary",
        "attributes",
        "episode_uuids",
        "source_descriptions",
    ] {
        breaks(m, &r, "/nodes/0", key);
    }
    retyped(m, &r, "/nodes/0/labels", json!("Person"));
    retyped(m, &r, "/nodes/0/created_at", json!("2026-01-01T00:00:00Z"));
    retyped(m, &r, "/count", json!("2"));

    // No matching source: an empty (but well-formed) result.
    let none = ok(&s, m, json!({"source": "missing.md"})).await;
    assert_eq!(none["count"], 0);
    // num_results caps the list.
    let capped = ok(&s, m, json!({"source": "src/a.md", "num_results": 1})).await;
    assert_eq!(capped["count"], 1);
}

#[tokio::test]
async fn clear_all_validates_last() {
    let s = svc(true);
    let m = "knowledge_clear_all";
    chunk(&s, G, "c1", "src/a.md", "Alice works at Acme.").await;
    let r = ok(&s, m, json!({"confirm": true})).await;
    assert_eq!(r["success"], true);
    breaks(m, &r, "", "success");
    breaks(m, &r, "", "message");
    retyped(m, &r, "/success", json!("true"));
    // With `preserve_wal` the same shape comes back.
    let kept = ok(&s, m, json!({"confirm": true, "preserve_wal": true})).await;
    assert_eq!(kept["success"], true);
}

/// Unknown params ride along as `warnings`, which every result schema accepts.
#[tokio::test]
async fn warnings_are_accepted_on_every_method_in_this_file() {
    let s = svc(true);
    let r = ok(
        &s,
        "knowledge_preview_chunks",
        json!({"content": "x", "bogus": 1}),
    )
    .await;
    assert!(r["warnings"].is_array());
    let mut bad = r.clone();
    bad["warnings"] = json!("not an array");
    assert_invalid(
        Kind::Result,
        "knowledge_preview_chunks",
        "warnings as a string",
        &bad,
    );

    // A union result carries `warnings` in each alternative.
    let paged = ok(
        &s,
        "knowledge_get_episodes",
        json!({"cursor": "", "bogus": 1}),
    )
    .await;
    assert!(paged["warnings"].is_array());
    let unpaged = ok(&s, "knowledge_get_episodes", json!({"bogus": 1})).await;
    assert!(unpaged["warnings"].is_array());
    let mut bad = unpaged.clone();
    bad["warnings"] = json!([1]);
    assert_invalid(
        Kind::Result,
        "knowledge_get_episodes",
        "non-string warnings entry",
        &bad,
    );
}
