// Tier 1c deletion tests: delete_by_source, delete_chunk_episode, clear_all.
//
// Each test exercises the IPC handler via handlers::dispatch() in-process.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Mutex};

use tokio_util::sync::CancellationToken;

use arc_swap::ArcSwapOption;
use lcg_core::{
    app_state::{AppState, OntologyDriftState},
    db::Db,
    dedup_adapter::PassthroughDedupAdapter,
    embedder::MockEmbedder,
    extractor::MockExtractor,
    handlers,
    ipc::IpcRequest,
    telemetry::{NoopSink, TelemetrySink},
    wal_group::DEFAULT_GROUP_ID,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::RwLock;

// ── helpers ───────────────────────────────────────────────────────────────────

fn make_db(dim: usize) -> (Arc<Db>, TempDir) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test.db");
    let db = Arc::new(Db::open(path.to_str().unwrap()).unwrap());
    {
        let conn = db.connect().unwrap();
        conn.init_schema(dim).unwrap();
        conn.create_vector_indexes().unwrap();
    }
    (db, dir)
}

fn make_state(db: Arc<Db>, db_path: &str) -> Arc<AppState> {
    let sink: Arc<dyn TelemetrySink> = Arc::new(NoopSink);
    Arc::new(AppState {
        db: ArcSwapOption::from(Some(db)),
        degraded_reason: Arc::new(Mutex::new(None)),
        embedder: Arc::new(MockEmbedder::new(4)),
        extractor: Arc::new(MockExtractor),
        dedup: Arc::new(PassthroughDedupAdapter),
        write_lock: Arc::new(RwLock::new(())),
        sink,
        db_path: db_path.to_string(),
        wal_root: None,
        wal_max_events_per_file: 10_000,
        wal_max_bytes_per_file: 5 * 1024 * 1024,
        embedding_model: "bge-base-en-v1.5".to_string(),
        wal_writers: Arc::new(Mutex::new(HashMap::new())),
        active_writes: Arc::new(AtomicUsize::new(0)),
        rebuild_jobs: Arc::new(Mutex::new(HashMap::new())),
        ingest_jobs: Default::default(),
        workspace_root: None,
        indices_built: Arc::new(AtomicBool::new(false)),
        cancel_token: CancellationToken::new(),
        cancelled_chunks: Arc::new(AtomicUsize::new(0)),
        ontology: None,
        ontology_drift: Arc::new(Mutex::new(OntologyDriftState::default())),
        group_ontologies: Arc::new(Mutex::new(HashMap::new())),
        search_stages: Default::default(),
        chunk_inflight: Default::default(),
        embedding_cache: std::sync::Arc::new(lcg_core::EmbeddingCache::new()),
    })
}

/// `wal_root` becomes `AppState.wal_root` (issue #378): a WAL root containing one subdirectory
/// per group_id. `wal_writers` starts empty — per-group writers are created lazily on first
/// write (FR-003), matching a fresh install.
fn make_state_with_wal(db: Arc<Db>, wal_root: std::path::PathBuf, db_path: &str) -> Arc<AppState> {
    let sink: Arc<dyn TelemetrySink> = Arc::new(NoopSink);
    Arc::new(AppState {
        db: ArcSwapOption::from(Some(db)),
        degraded_reason: Arc::new(Mutex::new(None)),
        embedder: Arc::new(MockEmbedder::new(4)),
        extractor: Arc::new(MockExtractor),
        dedup: Arc::new(PassthroughDedupAdapter),
        write_lock: Arc::new(RwLock::new(())),
        sink,
        db_path: db_path.to_string(),
        wal_root: Some(wal_root),
        wal_max_events_per_file: 10_000,
        wal_max_bytes_per_file: 5 * 1024 * 1024,
        embedding_model: "bge-base-en-v1.5".to_string(),
        wal_writers: Arc::new(Mutex::new(HashMap::new())),
        active_writes: Arc::new(AtomicUsize::new(0)),
        rebuild_jobs: Arc::new(Mutex::new(HashMap::new())),
        ingest_jobs: Default::default(),
        workspace_root: None,
        indices_built: Arc::new(AtomicBool::new(false)),
        cancel_token: CancellationToken::new(),
        cancelled_chunks: Arc::new(AtomicUsize::new(0)),
        ontology: None,
        ontology_drift: Arc::new(Mutex::new(OntologyDriftState::default())),
        group_ontologies: Arc::new(Mutex::new(HashMap::new())),
        search_stages: Default::default(),
        chunk_inflight: Default::default(),
        embedding_cache: std::sync::Arc::new(lcg_core::EmbeddingCache::new()),
    })
}

fn req(id: i64, method: &str, params: Value) -> IpcRequest {
    IpcRequest {
        jsonrpc: "2.0".to_string(),
        id: json!(id),
        method: method.to_string(),
        params,
    }
}

async fn dispatch_val(id: i64, method: &str, params: Value, state: Arc<AppState>) -> Value {
    let resp = handlers::dispatch(req(id, method, params), state, None).await;
    serde_json::to_value(resp).unwrap()
}

fn assert_ok(v: &Value, id: i64) {
    assert_eq!(v["jsonrpc"], "2.0", "jsonrpc wrong: {v}");
    assert_eq!(v["id"], id, "id mismatch: {v}");
    assert!(v.get("result").is_some(), "expected result, got: {v}");
    assert!(v.get("error").is_none(), "unexpected error: {v}");
}

fn assert_err(v: &Value, id: i64) {
    assert_eq!(v["jsonrpc"], "2.0", "jsonrpc wrong: {v}");
    assert_eq!(v["id"], id, "id mismatch: {v}");
    assert!(v.get("error").is_some(), "expected error field: {v}");
}

/// Issue #858: an identical resubmission is a no-op, so each submission gets distinct text; a
/// repeat of a `chunk_id` here is then a genuine correction, as these tests intend.
fn next_submission() -> usize {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
}

async fn process_chunk(id: i64, chunk_id: &str, source_file: &str, state: Arc<AppState>) -> Value {
    dispatch_val(
        id,
        "knowledge_process_chunk",
        json!({
            "chunk_text": format!("Alice works at Acme Corp. (submission {})", next_submission()),
            "chunk_id": chunk_id,
            "source_file": source_file,
            "reference_time": "2024-01-01T00:00:00Z",
        }),
        state,
    )
    .await
}

async fn status_counts(id: i64, state: Arc<AppState>) -> (u64, u64, u64) {
    let v = dispatch_val(id, "knowledge_status", json!({}), state).await;
    let r = &v["result"];
    (
        r["entity_count"].as_u64().unwrap_or(0),
        r["episode_count"].as_u64().unwrap_or(0),
        r["relationship_count"].as_u64().unwrap_or(0),
    )
}

/// Adds an episode directly via `knowledge_add_episode`, naming both `name` (matched by
/// `knowledge_delete_chunk_episode`) and `source_description` (matched by
/// `knowledge_delete_by_source`) explicitly, so cross-group fixtures can share either value
/// across groups without going through `process_chunk` (which always lands in
/// `DEFAULT_GROUP_ID`).
async fn add_episode(
    id: i64,
    name: &str,
    source_description: &str,
    group_id: &str,
    state: Arc<AppState>,
) -> Value {
    dispatch_val(
        id,
        "knowledge_add_episode",
        json!({
            "name": name,
            "episode_body": "Alice works at Acme Corp.",
            "source": "text",
            "source_description": source_description,
            "reference_time": "2024-01-01T00:00:00Z",
            "group_id": group_id,
        }),
        state,
    )
    .await
}

async fn episode_count_in_group(id: i64, group_id: &str, state: Arc<AppState>) -> u64 {
    let v = dispatch_val(
        id,
        "knowledge_get_episodes",
        json!({"group_id": group_id, "last_n": 100}),
        state,
    )
    .await;
    v["result"]["count"].as_u64().unwrap_or(0)
}

// ── delete_by_source ──────────────────────────────────────────────────────────

#[tokio::test]
async fn delete_by_source_basic() {
    let (db, _dir) = make_db(4);
    let state = make_state(db, "test.db");

    // Index 2 chunks under docs/a.md and 1 under docs/b.md
    assert_ok(
        &process_chunk(1, "chunk-a1", "docs/a.md", Arc::clone(&state)).await,
        1,
    );
    assert_ok(
        &process_chunk(2, "chunk-a2", "docs/a.md", Arc::clone(&state)).await,
        2,
    );
    assert_ok(
        &process_chunk(3, "chunk-b1", "docs/b.md", Arc::clone(&state)).await,
        3,
    );

    let (_, ep_before, _) = status_counts(4, Arc::clone(&state)).await;
    assert_eq!(ep_before, 3, "expected 3 episodes before delete");

    let v = dispatch_val(
        5,
        "knowledge_delete_by_source",
        json!({"source_file": "docs/a.md", "group_ids": [DEFAULT_GROUP_ID]}),
        Arc::clone(&state),
    )
    .await;
    assert_ok(&v, 5);
    assert_eq!(v["result"]["success"], true, "{v}");
    assert_eq!(v["result"]["deleted_count"], 2, "expected 2 deleted: {v}");
    let uuids = v["result"]["deleted_uuids"].as_array().unwrap();
    assert_eq!(uuids.len(), 2, "expected 2 deleted_uuids: {v}");

    let (_, ep_after, _) = status_counts(6, Arc::clone(&state)).await;
    assert_eq!(ep_after, 1, "docs/b.md episode must survive");
}

#[tokio::test]
async fn delete_by_source_no_match() {
    let (db, _dir) = make_db(4);
    let state = make_state(db, "test.db");

    let v = dispatch_val(
        1,
        "knowledge_delete_by_source",
        json!({"source_file": "no-such-file.md", "group_ids": [DEFAULT_GROUP_ID]}),
        state,
    )
    .await;
    assert_ok(&v, 1);
    assert_eq!(v["result"]["success"], true, "{v}");
    assert_eq!(v["result"]["deleted_count"], 0, "{v}");
    let uuids = v["result"]["deleted_uuids"].as_array().unwrap();
    assert!(uuids.is_empty(), "{v}");
}

#[tokio::test]
async fn delete_by_source_missing_param() {
    let (db, _dir) = make_db(4);
    let state = make_state(db, "test.db");

    let v = dispatch_val(1, "knowledge_delete_by_source", json!({}), state).await;
    assert_err(&v, 1);
    let msg = v["error"]["message"].as_str().unwrap_or("");
    assert!(
        msg.contains("source_file"),
        "error should mention source_file: {v}"
    );
}

/// FR-001/FR-002, SC-004: an unscoped `knowledge_delete_by_source` call — group_ids omitted,
/// null, or `[]` — must be rejected with an error naming `group_ids`, and must not delete
/// anything in any group.
#[tokio::test]
async fn delete_by_source_requires_group_ids() {
    let (db, _dir) = make_db(4);
    let state = make_state(db, "test.db");

    assert_ok(
        &add_episode(1, "ep-a", "doc.md", "group-a", Arc::clone(&state)).await,
        1,
    );
    assert_ok(
        &add_episode(2, "ep-b", "doc.md", "group-b", Arc::clone(&state)).await,
        2,
    );

    for (id, params) in [
        (3, json!({"source_file": "doc.md"})),
        (4, json!({"source_file": "doc.md", "group_ids": null})),
        (5, json!({"source_file": "doc.md", "group_ids": []})),
    ] {
        let v = dispatch_val(id, "knowledge_delete_by_source", params, Arc::clone(&state)).await;
        assert_err(&v, id);
        let msg = v["error"]["message"].as_str().unwrap_or("");
        assert!(
            msg.contains("group_ids"),
            "error should mention group_ids: {v}"
        );
    }

    assert_eq!(
        episode_count_in_group(6, "group-a", Arc::clone(&state)).await,
        1,
        "group-a row must survive an unscoped call"
    );
    assert_eq!(
        episode_count_in_group(7, "group-b", Arc::clone(&state)).await,
        1,
        "group-b row must survive an unscoped call"
    );
}

/// FR-003/FR-007, SC-005: a scoped `knowledge_delete_by_source` call touches only the named
/// group's rows, both for a chunk episode of the source (matched on its stored `source_file`) and
/// a raw `add_episode` row whose `source_description` is exactly the source; a same-source row in
/// another group is untouched.
///
/// Issue #853 (ADR-0853) narrowed the match: an `add_episode` row whose free-form
/// `source_description` merely *starts with* `"doc.md:"` is no longer deleted, because its name
/// does not identify where the source file ends. This is the intended behaviour change, flagged
/// in the CHANGELOG; before #853 the prefix match also deleted it.
#[tokio::test]
async fn delete_by_source_scoped_to_one_group() {
    let (db, _dir) = make_db(4);
    let state = make_state(db, "test.db");

    // A chunk episode of the source in both groups.
    for (id, group) in [(1, "group-a"), (2, "group-b")] {
        let v = dispatch_val(
            id,
            "knowledge_process_chunk",
            json!({
                "chunk_text": "Alice works at Acme Corp.",
                "chunk_id": "section1",
                "source_file": "doc.md",
                "group_id": group,
                "reference_time": "2024-01-01T00:00:00Z",
            }),
            Arc::clone(&state),
        )
        .await;
        assert_ok(&v, id);
    }
    // An exact-description raw episode in both groups.
    assert_ok(
        &add_episode(3, "ep-a1", "doc.md", "group-a", Arc::clone(&state)).await,
        3,
    );
    assert_ok(
        &add_episode(4, "ep-b1", "doc.md", "group-b", Arc::clone(&state)).await,
        4,
    );
    // A raw episode whose description only starts with `doc.md:` (#853: not matched).
    assert_ok(
        &add_episode(5, "ep-a2", "doc.md:section2", "group-a", Arc::clone(&state)).await,
        5,
    );

    let v = dispatch_val(
        6,
        "knowledge_delete_by_source",
        json!({"source_file": "doc.md", "group_ids": ["group-a"]}),
        Arc::clone(&state),
    )
    .await;
    assert_ok(&v, 6);
    assert_eq!(
        v["result"]["deleted_count"], 2,
        "the chunk episode and the exact raw episode in group-a must be deleted: {v}"
    );

    assert_eq!(
        episode_count_in_group(7, "group-a", Arc::clone(&state)).await,
        1,
        "only the prefix-only raw episode survives in group-a (#853)"
    );
    assert_eq!(
        episode_count_in_group(8, "group-b", Arc::clone(&state)).await,
        2,
        "group-b rows must survive"
    );
}

// ── delete_chunk_episode ──────────────────────────────────────────────────────

#[tokio::test]
async fn delete_chunk_episode_basic() {
    let (db, _dir) = make_db(4);
    let state = make_state(db, "test.db");

    assert_ok(
        &process_chunk(1, "my-chunk", "file.txt", Arc::clone(&state)).await,
        1,
    );
    let (_, ep_before, _) = status_counts(2, Arc::clone(&state)).await;
    assert_eq!(ep_before, 1, "expected 1 episode before delete");

    let v = dispatch_val(
        3,
        "knowledge_delete_chunk_episode",
        json!({"chunk_id": "my-chunk", "group_ids": [DEFAULT_GROUP_ID]}),
        Arc::clone(&state),
    )
    .await;
    assert_ok(&v, 3);
    assert_eq!(v["result"]["success"], true, "{v}");
    assert_eq!(v["result"]["deleted_count"], 1, "{v}");

    let (_, ep_after, _) = status_counts(4, Arc::clone(&state)).await;
    assert_eq!(ep_after, 0, "episode should be gone");
}

#[tokio::test]
async fn delete_chunk_episode_all_revisions() {
    let (db, _dir) = make_db(4);
    let state = make_state(db, "test.db");

    // Process the same chunk_id twice — append-on-revision creates 2 episodes
    assert_ok(
        &process_chunk(1, "rev-chunk", "file.txt", Arc::clone(&state)).await,
        1,
    );
    assert_ok(
        &process_chunk(2, "rev-chunk", "file.txt", Arc::clone(&state)).await,
        2,
    );

    let (_, ep_before, _) = status_counts(3, Arc::clone(&state)).await;
    assert_eq!(ep_before, 2, "expected 2 episodes (2 revisions)");

    let v = dispatch_val(
        4,
        "knowledge_delete_chunk_episode",
        json!({"chunk_id": "rev-chunk", "group_ids": [DEFAULT_GROUP_ID]}),
        Arc::clone(&state),
    )
    .await;
    assert_ok(&v, 4);
    assert_eq!(
        v["result"]["deleted_count"], 2,
        "both revisions must be deleted: {v}"
    );

    let (_, ep_after, _) = status_counts(5, Arc::clone(&state)).await;
    assert_eq!(ep_after, 0, "all revisions should be gone");
}

#[tokio::test]
async fn delete_chunk_episode_no_match() {
    let (db, _dir) = make_db(4);
    let state = make_state(db, "test.db");

    let v = dispatch_val(
        1,
        "knowledge_delete_chunk_episode",
        json!({"chunk_id": "nonexistent-chunk", "group_ids": [DEFAULT_GROUP_ID]}),
        state,
    )
    .await;
    assert_ok(&v, 1);
    assert_eq!(v["result"]["success"], true, "{v}");
    assert_eq!(v["result"]["deleted_count"], 0, "{v}");
}

/// FR-001/FR-002, SC-001: an unscoped `knowledge_delete_chunk_episode` call — group_ids
/// omitted, null, or `[]` — must be rejected with an error naming `group_ids`, and must not
/// delete anything in any group, even when the same `chunk_id` collides across groups.
#[tokio::test]
async fn delete_chunk_episode_requires_group_ids() {
    let (db, _dir) = make_db(4);
    let state = make_state(db, "test.db");

    assert_ok(
        &add_episode(
            1,
            "shared-chunk",
            "docs/shared.md",
            "group-a",
            Arc::clone(&state),
        )
        .await,
        1,
    );
    assert_ok(
        &add_episode(
            2,
            "shared-chunk",
            "docs/shared.md",
            "group-b",
            Arc::clone(&state),
        )
        .await,
        2,
    );

    for (id, params) in [
        (3, json!({"chunk_id": "shared-chunk"})),
        (4, json!({"chunk_id": "shared-chunk", "group_ids": null})),
        (5, json!({"chunk_id": "shared-chunk", "group_ids": []})),
    ] {
        let v = dispatch_val(
            id,
            "knowledge_delete_chunk_episode",
            params,
            Arc::clone(&state),
        )
        .await;
        assert_err(&v, id);
        let msg = v["error"]["message"].as_str().unwrap_or("");
        assert!(
            msg.contains("group_ids"),
            "error should mention group_ids: {v}"
        );
    }

    assert_eq!(
        episode_count_in_group(6, "group-a", Arc::clone(&state)).await,
        1,
        "group-a row must survive an unscoped call"
    );
    assert_eq!(
        episode_count_in_group(7, "group-b", Arc::clone(&state)).await,
        1,
        "group-b row must survive an unscoped call"
    );
}

/// FR-003/FR-006, SC-002: a scoped `knowledge_delete_chunk_episode` call touches only the
/// named group's row(s); a same-name row in another group is untouched.
#[tokio::test]
async fn delete_chunk_episode_scoped_to_one_group() {
    let (db, _dir) = make_db(4);
    let state = make_state(db, "test.db");

    assert_ok(
        &add_episode(
            1,
            "shared-chunk",
            "docs/shared.md",
            "group-a",
            Arc::clone(&state),
        )
        .await,
        1,
    );
    assert_ok(
        &add_episode(
            2,
            "shared-chunk",
            "docs/shared.md",
            "group-b",
            Arc::clone(&state),
        )
        .await,
        2,
    );

    let v = dispatch_val(
        3,
        "knowledge_delete_chunk_episode",
        json!({"chunk_id": "shared-chunk", "group_ids": ["group-a"]}),
        Arc::clone(&state),
    )
    .await;
    assert_ok(&v, 3);
    assert_eq!(v["result"]["deleted_count"], 1, "{v}");

    assert_eq!(
        episode_count_in_group(4, "group-a", Arc::clone(&state)).await,
        0,
        "group-a row must be gone"
    );
    assert_eq!(
        episode_count_in_group(5, "group-b", Arc::clone(&state)).await,
        1,
        "group-b row must survive"
    );
}

// ── clear_all ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn clear_all_rejected_without_confirm() {
    let (db, _dir) = make_db(4);
    let state = make_state(db, "test.db");

    // Populate with known content
    assert_ok(
        &process_chunk(1, "c1", "f.txt", Arc::clone(&state)).await,
        1,
    );
    let (_, ep_before, _) = status_counts(2, Arc::clone(&state)).await;
    assert_eq!(ep_before, 1, "need content to verify no-op");

    // Call without confirm
    let v = dispatch_val(
        3,
        "knowledge_clear_all",
        json!({"confirm": false}),
        Arc::clone(&state),
    )
    .await;
    assert_err(&v, 3);
    let msg = v["error"]["message"].as_str().unwrap_or("");
    assert!(
        msg.contains("confirm"),
        "error should mention 'confirm': {v}"
    );

    // DB unchanged
    let (_, ep_after, _) = status_counts(4, Arc::clone(&state)).await;
    assert_eq!(ep_after, 1, "DB must be unchanged after rejected clear_all");
}

#[tokio::test]
async fn clear_all_wipes_and_reinitializes() {
    let (db, dir) = make_db(4);
    let db_path = dir.path().join("test.db").to_str().unwrap().to_string();
    let state = make_state(db, &db_path);

    // Populate
    assert_ok(
        &process_chunk(1, "c1", "f.txt", Arc::clone(&state)).await,
        1,
    );
    let (_, ep_before, _) = status_counts(2, Arc::clone(&state)).await;
    assert_eq!(ep_before, 1, "need content before clear");

    // Clear
    let v = dispatch_val(
        3,
        "knowledge_clear_all",
        json!({"confirm": true}),
        Arc::clone(&state),
    )
    .await;
    assert_ok(&v, 3);
    assert_eq!(v["result"]["success"], true, "{v}");

    // All counts should be zero
    let (entities, episodes, edges) = status_counts(4, Arc::clone(&state)).await;
    assert_eq!(entities, 0, "entity_count must be 0 after clear_all");
    assert_eq!(episodes, 0, "episode_count must be 0 after clear_all");
    assert_eq!(edges, 0, "relationship_count must be 0 after clear_all");
}

#[tokio::test]
async fn clear_all_followed_by_process_chunk() {
    let (db, dir) = make_db(4);
    let db_path = dir.path().join("test.db").to_str().unwrap().to_string();
    let state = make_state(db, &db_path);

    // Clear the DB
    let clear = dispatch_val(
        1,
        "knowledge_clear_all",
        json!({"confirm": true}),
        Arc::clone(&state),
    )
    .await;
    assert_ok(&clear, 1);

    // Service must still accept new writes after clear
    let ingest = process_chunk(2, "post-clear-chunk", "fresh.txt", Arc::clone(&state)).await;
    assert_ok(&ingest, 2);
    assert_eq!(ingest["result"]["success"], true, "{ingest}");

    let (_, ep_count, _) = status_counts(3, Arc::clone(&state)).await;
    assert_eq!(ep_count, 1, "new episode should appear after clear_all");
}

#[tokio::test]
async fn clear_all_reinits_wal_writer() {
    // Regression test for #100, updated for issue #378's per-group writer map: post-Recreate
    // writes must still be captured in the WAL. Unlike the pre-378 eager re-init, the fix is now
    // lazy per-group creation (FR-003) — clear_all clears the whole wal_writers map and creates
    // nothing eagerly, but the very next write to any group must still create its writer and
    // capture the mutation, exactly as it would on a fresh install.
    let (db, dir) = make_db(4);
    let db_path = dir.path().join("test.db").to_str().unwrap().to_string();
    let wal_root = dir.path().join("wal");
    std::fs::create_dir_all(&wal_root).unwrap();
    let state = make_state_with_wal(db, wal_root.clone(), &db_path);

    let v = dispatch_val(
        1,
        "knowledge_clear_all",
        json!({"confirm": true}),
        Arc::clone(&state),
    )
    .await;
    assert_ok(&v, 1);

    // clear_all clears the whole map — nothing is eagerly recreated (issue #378).
    assert!(
        state.wal_writers.lock().unwrap().is_empty(),
        "wal_writers must be empty immediately after clear_all — lazy creation handles the rest"
    );

    // The next write must still lazily create a writer and capture the mutation (the #100 fix,
    // preserved under lazy per-group creation).
    let ingest = dispatch_val(
        2,
        "knowledge_add_episode",
        json!({
            "name": "post-clear-chunk",
            "episode_body": "Alice works at Acme Corp.",
            "source": "test",
            "source_description": "test/source",
            "reference_time": "2026-01-01 00:00:00",
            "group_id": "liminis"
        }),
        Arc::clone(&state),
    )
    .await;
    assert_ok(&ingest, 2);

    assert!(
        state.wal_writers.lock().unwrap().contains_key("liminis"),
        "wal_writers must contain a lazily-created 'liminis' writer after the post-clear write"
    );
    let liminis_dir = wal_root.join("liminis");
    let has_jsonl = std::fs::read_dir(&liminis_dir)
        .map(|rd| {
            rd.flatten()
                .any(|e| e.path().extension().and_then(|x| x.to_str()) == Some("jsonl"))
        })
        .unwrap_or(false);
    assert!(
        has_jsonl,
        "post-clear write must land on disk under the group's own WAL directory (#100 fix)"
    );
}

// ── clear_all × ontology drift records (issue #970, ADR-0970) ─────────────────

/// Ontology A (what the drift records were written under) and B (what is current).
const DRIFT_ONT_A: &str = "mode: open\nentity_types:\n  - name: Person\n";
const DRIFT_ONT_B: &str = "mode: open\nentity_types:\n  - name: Person\n  - name: Place\n";

fn drift_ontology(dir: &std::path::Path, yaml: &str) -> lcg_core::ontology::Ontology {
    let p = dir.join("ont.yaml");
    std::fs::write(&p, yaml).unwrap();
    lcg_core::ontology::load_ontology_from_path(&p, lcg_core::ontology::OntologyMode::Open).unwrap()
}

/// A state over `root` whose workspace ontology is B and whose in-memory drift flag is seeded
/// from the on-disk record, exactly as `AppState::from_env` does at startup.
fn make_ws_state(db: Arc<Db>, root: &std::path::Path, db_path: &str) -> Arc<AppState> {
    let ontology = lcg_core::ontology::load_ontology(Some(root)).expect("workspace ontology");
    let (drifted, drift_summary) =
        lcg_core::ontology_sidecar::compute_drift(Some(root), Some(&ontology), false);
    let sink: Arc<dyn TelemetrySink> = Arc::new(NoopSink);
    Arc::new(AppState {
        db: ArcSwapOption::from(Some(db)),
        degraded_reason: Arc::new(Mutex::new(None)),
        embedder: Arc::new(MockEmbedder::new(4)),
        extractor: Arc::new(MockExtractor),
        dedup: Arc::new(PassthroughDedupAdapter),
        write_lock: Arc::new(RwLock::new(())),
        sink,
        db_path: db_path.to_string(),
        wal_root: None,
        wal_max_events_per_file: 10_000,
        wal_max_bytes_per_file: 5 * 1024 * 1024,
        embedding_model: "bge-base-en-v1.5".to_string(),
        wal_writers: Arc::new(Mutex::new(HashMap::new())),
        active_writes: Arc::new(AtomicUsize::new(0)),
        rebuild_jobs: Arc::new(Mutex::new(HashMap::new())),
        ingest_jobs: Default::default(),
        workspace_root: Some(root.to_path_buf()),
        indices_built: Arc::new(AtomicBool::new(false)),
        cancel_token: CancellationToken::new(),
        cancelled_chunks: Arc::new(AtomicUsize::new(0)),
        ontology: Some(Arc::new(ontology)),
        ontology_drift: Arc::new(Mutex::new(OntologyDriftState {
            drifted,
            drift_summary,
        })),
        group_ontologies: Arc::new(Mutex::new(HashMap::new())),
        search_stages: Default::default(),
        chunk_inflight: Default::default(),
        embedding_cache: std::sync::Arc::new(lcg_core::EmbeddingCache::new()),
    })
}

const DRIFT_GROUPS: [&str; 2] = ["grp-1", "grp-2"];

struct DriftFixture {
    root: TempDir,
    _db_dir: TempDir,
    state: Arc<AppState>,
}

/// Workspace ontology B on disk; the workspace record and one record per group written under A,
/// so drift is real. Asserts the precondition (drift reported) so no test passes trivially.
async fn drifted_fixture() -> DriftFixture {
    let root = TempDir::new().unwrap();
    std::fs::create_dir_all(root.path().join(".lcg")).unwrap();
    std::fs::write(root.path().join(".lcg").join("ontology.yaml"), DRIFT_ONT_B).unwrap();
    let scratch = TempDir::new().unwrap();
    let a = drift_ontology(scratch.path(), DRIFT_ONT_A);
    lcg_core::ontology_sidecar::write_sidecar(root.path(), Some(&a)).unwrap();
    for g in DRIFT_GROUPS {
        lcg_core::ontology_sidecar::write_group_sidecar(root.path(), g, Some(&a)).unwrap();
    }

    let (db, db_dir) = make_db(4);
    let db_path = db_dir.path().join("test.db").to_str().unwrap().to_string();
    let state = make_ws_state(db, root.path(), &db_path);
    for g in DRIFT_GROUPS {
        state.resolve_ontology(g);
    }
    let st = ws_status(&state).await;
    assert_eq!(st["ontology"]["drifted"], true, "precondition: {st}");
    let groups = st["group_ontology_drift"].as_array().unwrap();
    assert_eq!(groups.len(), 2, "precondition: {st}");
    assert!(
        groups.iter().all(|d| d["drifted"] == true),
        "precondition: {st}"
    );
    DriftFixture {
        root,
        _db_dir: db_dir,
        state,
    }
}

async fn ws_status(state: &Arc<AppState>) -> Value {
    dispatch_val(1, "knowledge_status", json!({}), Arc::clone(state)).await["result"].clone()
}

async fn clear(state: &Arc<AppState>, preserve_wal: bool) {
    let v = dispatch_val(
        2,
        "knowledge_clear_all",
        json!({"confirm": true, "preserve_wal": preserve_wal}),
        Arc::clone(state),
    )
    .await;
    assert_ok(&v, 2);
    assert_eq!(v["result"]["success"], true, "{v}");
}

fn assert_no_drift(st: &Value, ctx: &str) {
    assert_eq!(st["ontology"]["drifted"], false, "{ctx}: {st}");
    for d in st["group_ontology_drift"].as_array().unwrap() {
        assert_eq!(d["drifted"], false, "{ctx}: {st}");
    }
}

#[tokio::test]
async fn clear_all_recreate_reports_no_drift_immediately() {
    let f = drifted_fixture().await;
    clear(&f.state, false).await;

    let st = ws_status(&f.state).await;
    assert_eq!(st["ontology"]["drifted"], false, "{st}");
    assert_eq!(
        st["group_ontology_drift"].as_array().unwrap().len(),
        0,
        "{st}"
    );
}

#[tokio::test]
async fn clear_all_recreate_rewrites_records_rather_than_deleting() {
    let f = drifted_fixture().await;
    clear(&f.state, false).await;

    let b = lcg_core::ontology::load_ontology(Some(f.root.path())).unwrap();
    let want = lcg_core::ontology::content_hash(Some(&b));
    let ws = lcg_core::ontology_sidecar::read_sidecar(f.root.path()).expect("workspace record");
    assert_eq!(ws.hash, want);
    for g in DRIFT_GROUPS {
        let rec = lcg_core::ontology_sidecar::read_group_sidecar(f.root.path(), g)
            .unwrap_or_else(|| panic!("record for {g} must still exist"));
        assert_eq!(rec.hash, want, "{g}");
    }
}

#[tokio::test]
async fn clear_all_recreate_no_drift_after_restart() {
    let f = drifted_fixture().await;
    clear(&f.state, false).await;

    // Simulated restart: a fresh state over the same workspace root, drift seeded from disk.
    let (db2, db2_dir) = make_db(4);
    let db2_path = db2_dir.path().join("test.db").to_str().unwrap().to_string();
    let restarted = make_ws_state(db2, f.root.path(), &db2_path);
    let st = ws_status(&restarted).await;
    assert_eq!(st["ontology"]["drifted"], false, "{st}");
    assert_eq!(
        st["group_ontology_drift"].as_array().unwrap().len(),
        0,
        "{st}"
    );
    for g in DRIFT_GROUPS {
        restarted.resolve_ontology(g);
    }
    let st = ws_status(&restarted).await;
    assert_eq!(st["group_ontology_drift"].as_array().unwrap().len(), 2);
    assert_no_drift(&st, "after restart + resolve");
}

#[tokio::test]
async fn clear_all_recreate_no_drift_after_assert_entity() {
    let f = drifted_fixture().await;
    clear(&f.state, false).await;

    let v = dispatch_val(
        3,
        "knowledge_assert_entity",
        json!({"name": "Acme Corp", "group_id": "grp-1", "summary": "s"}),
        Arc::clone(&f.state),
    )
    .await;
    assert_ok(&v, 3);

    let st = ws_status(&f.state).await;
    assert_no_drift(&st, "after assert_entity");

    // And a restart after the assert (data now present in the scope) still reports none.
    let (db2, db2_dir) = make_db(4);
    let db2_path = db2_dir.path().join("test.db").to_str().unwrap().to_string();
    let restarted = make_ws_state(db2, f.root.path(), &db2_path);
    assert_no_drift(&ws_status(&restarted).await, "restart after assert");
}

#[tokio::test]
async fn clear_all_preserve_wal_keeps_reporting_drift() {
    let f = drifted_fixture().await;
    clear(&f.state, true).await;

    let st = ws_status(&f.state).await;
    assert_eq!(st["ontology"]["drifted"], true, "{st}");
    // The records are untouched, so a group resolved afterwards still drifts.
    f.state.resolve_ontology("grp-1");
    let st = ws_status(&f.state).await;
    let g1 = st["group_ontology_drift"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["group_id"] == "grp-1")
        .cloned()
        .expect("grp-1 resolved");
    assert_eq!(g1["drifted"], true, "{st}");
}

#[cfg(unix)]
#[tokio::test]
async fn clear_all_recreate_succeeds_when_a_record_cannot_be_written() {
    let f = drifted_fixture().await;
    // Replace grp-1's record with a directory: the atomic rename onto it must fail.
    let rec = lcg_core::ontology_sidecar::group_sidecar_path(f.root.path(), "grp-1").unwrap();
    std::fs::remove_file(&rec).unwrap();
    std::fs::create_dir(&rec).unwrap();

    clear(&f.state, false).await;

    // The other group's record was still rewritten, and the workspace flag is clear.
    let b = lcg_core::ontology::load_ontology(Some(f.root.path())).unwrap();
    let rec2 = lcg_core::ontology_sidecar::read_group_sidecar(f.root.path(), "grp-2").unwrap();
    assert_eq!(rec2.hash, lcg_core::ontology::content_hash(Some(&b)));
    assert_eq!(ws_status(&f.state).await["ontology"]["drifted"], false);
}
