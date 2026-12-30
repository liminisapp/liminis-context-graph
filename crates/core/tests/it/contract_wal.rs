//! Issue #937: real responses of the WAL / rebuild / recovery / lifecycle methods validate
//! against the committed `contract/<method>.schema.json`, and a broken copy of a real response is
//! rejected. Every response comes from `handlers::dispatch` against a real `Db` and a real WAL
//! directory (mock embedder and extractor).
//!
//! Covered: knowledge_build_indices, knowledge_dump_wal, knowledge_prepare_checkpoint,
//! knowledge_strip_wal_embeddings, knowledge_wal_mark_{create,list,delete},
//! knowledge_rebuild_from_wal (streaming real/dry, non-streaming dry, WAL-generation-reset preview,
//! background job started/already running, reset-triggered job), knowledge_rebuild_status
//! (running, completed, failed, not_found), knowledge_recover (each strategy, success and
//! failure, in degraded mode), knowledge_recover_full (healthy no-op, degraded recovery, failure)
//! and knowledge_close.
use crate::common;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{
    assert_invalid, assert_valid, call, remove_key, rename_key, result_of, set, svc, Svc,
};
use lcg_core::contract::Kind;
use lcg_core::rebuild_job::{JobStatus, RebuildJob};
use lcg_core::{handlers, ipc::IpcRequest};
use serde_json::{json, Value};

/// Methods whose every reachable shape is exercised below are not listed. These shapes cannot be
/// driven from an in-process test; their schemas were derived from the code instead.
const UNEXERCISED: &[(&str, &str)] = &[(
    "knowledge_recover (restart_required: true)",
    "the handler calls std::process::exit(0) 100ms after replying, which would kill the test \
     process; the shape is the same struct as the success case with restart_required flipped",
)];

const G: &str = "g1";

fn assert_object(method: &str, result: &Value) {
    assert!(
        result.is_object(),
        "{method}: result is not a JSON object: {result}"
    );
}

/// Calls `method`, asserts the result is an object that validates, and returns it.
async fn ok(s: &Svc, method: &str, params: Value) -> Value {
    let resp = call(s, method, params).await;
    let result = result_of(&resp);
    assert_object(method, &result);
    assert_valid(Kind::Result, method, &result);
    result
}

/// An open service with one episode ingested into group `g1` (so a WAL exists).
async fn seeded() -> Svc {
    let s = svc(true);
    let r = call(
        &s,
        "knowledge_add_episode",
        json!({"name": "e", "episode_body": "hello world", "group_id": G,
               "source_description": "contract_wal"}),
    )
    .await;
    result_of(&r);
    s
}

fn wal_dir(s: &Svc, group: &str) -> PathBuf {
    s.state.wal_root.clone().unwrap().join(group)
}

fn first_jsonl(dir: &PathBuf) -> PathBuf {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .expect("a .jsonl WAL file")
}

/// Streaming dispatch (what a client gets with `_progress_token`): the result plus the progress
/// frames that were emitted.
async fn call_streaming(s: &Svc, method: &str, params: Value) -> (Value, Vec<Value>) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let req = IpcRequest {
        jsonrpc: "2.0".into(),
        id: json!(1),
        method: method.into(),
        params,
    };
    let resp = handlers::dispatch(req, Arc::clone(&s.state), Some(tx)).await;
    let mut frames = Vec::new();
    while let Ok(f) = rx.try_recv() {
        frames.push(f);
    }
    (serde_json::to_value(resp).unwrap(), frames)
}

async fn ok_streaming(s: &Svc, params: Value) -> Value {
    let (resp, _) = call_streaming(s, "knowledge_rebuild_from_wal", params).await;
    let result = result_of(&resp);
    assert_object("knowledge_rebuild_from_wal", &result);
    assert_valid(Kind::Result, "knowledge_rebuild_from_wal", &result);
    result
}

/// Polls `knowledge_rebuild_status` until the job leaves `running`; validates every poll.
async fn wait_for_job(s: &Svc, job_id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let st = ok(s, "knowledge_rebuild_status", json!({"job_id": job_id})).await;
        if st["status"] != "running" {
            return st;
        }
        assert!(Instant::now() < deadline, "rebuild job hung: {st}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Appends WAL lines that fail at execution and one that is not JSON.
fn append_bad_lines(path: &PathBuf) {
    let mut txt = std::fs::read_to_string(path).unwrap();
    for i in 0..3 {
        txt.push_str(&format!(
            "{{\"seq\":{},\"ts\":\"2026-05-22T00:00:00.000000+00:00\",\"db\":\"\",\
             \"cypher\":\"CREATE (n:Nope {{uuid: 'x{i}'}})\",\"params\":{{}}}}\n",
            100 + i
        ));
    }
    txt.push_str("not json\n");
    std::fs::write(path, txt).unwrap();
}

// ── knowledge_build_indices ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn build_indices() {
    let s = svc(true);
    let r = ok(&s, "knowledge_build_indices", json!({})).await;
    assert_eq!(r["indices_built"], true);

    let mut bad = r.clone();
    remove_key(&mut bad, "", "indices_built");
    assert_invalid(
        Kind::Result,
        "knowledge_build_indices",
        "no indices_built",
        &bad,
    );
    let mut bad = r.clone();
    set(&mut bad, "/indices_built", json!("yes"));
    assert_invalid(
        Kind::Result,
        "knowledge_build_indices",
        "string indices_built",
        &bad,
    );
    let mut bad = r;
    rename_key(&mut bad, "", "status", "state");
    assert_invalid(Kind::Result, "knowledge_build_indices", "no status", &bad);
}

// ── knowledge_prepare_checkpoint ────────────────────────────────────────────────────────────

#[tokio::test]
async fn prepare_checkpoint() {
    let s = svc(true);
    let empty = ok(&s, "knowledge_prepare_checkpoint", json!({})).await;
    assert_eq!(empty["files_total"], 0);

    let s = seeded().await;
    let r = ok(&s, "knowledge_prepare_checkpoint", json!({})).await;
    assert!(r["files_total"].as_u64().unwrap() >= 1, "{r}");

    let mut bad = r.clone();
    remove_key(&mut bad, "", "files_flushed");
    assert_invalid(
        Kind::Result,
        "knowledge_prepare_checkpoint",
        "no files_flushed",
        &bad,
    );
    let mut bad = r.clone();
    set(&mut bad, "/files_total", json!("1"));
    assert_invalid(
        Kind::Result,
        "knowledge_prepare_checkpoint",
        "string files_total",
        &bad,
    );
    let mut bad = r;
    remove_key(&mut bad, "", "success");
    assert_invalid(
        Kind::Result,
        "knowledge_prepare_checkpoint",
        "no success",
        &bad,
    );
}

// ── knowledge_dump_wal ──────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn dump_wal() {
    let s = seeded().await;
    // An explicit target_dir inside the temp dir: the default lands beside the workspace.
    let target = s.dir.path().join("dump");
    let r = ok(
        &s,
        "knowledge_dump_wal",
        json!({"target_dir": target.to_str().unwrap()}),
    )
    .await;
    assert!(r["nodes_dumped"].as_u64().unwrap() > 0, "{r}");
    assert_eq!(r["files_written"], 1);

    // Group-scoped dump of a group with no data.
    let target2 = s.dir.path().join("dump2");
    let r2 = ok(
        &s,
        "knowledge_dump_wal",
        json!({"target_dir": target2.to_str().unwrap(), "group_id": "nobody"}),
    )
    .await;
    assert_eq!(r2["nodes_dumped"], 0);

    let mut bad = r.clone();
    remove_key(&mut bad, "", "nodes_dumped");
    assert_invalid(Kind::Result, "knowledge_dump_wal", "no nodes_dumped", &bad);
    let mut bad = r.clone();
    set(&mut bad, "/target_dir", json!(7));
    assert_invalid(
        Kind::Result,
        "knowledge_dump_wal",
        "numeric target_dir",
        &bad,
    );
    let mut bad = r;
    set(&mut bad, "/files_written", json!("1"));
    assert_invalid(
        Kind::Result,
        "knowledge_dump_wal",
        "string files_written",
        &bad,
    );
}

// ── knowledge_strip_wal_embeddings ──────────────────────────────────────────────────────────

fn wal_line_with_embedding(seq: u64, embedding: &str) -> String {
    format!(
        "{{\"seq\":{seq},\"ts\":\"2026-05-22T00:00:00.000000+00:00\",\"db\":\"\",\
         \"cypher\":\"MERGE (n:Entity {{uuid: 'u{seq}'}})\",\
         \"params\":{{\"name_embedding\":{embedding}}}}}\n"
    )
}

#[tokio::test]
async fn strip_wal_embeddings() {
    let s = seeded().await;
    let dir = wal_dir(&s, "gs");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("a.jsonl"),
        wal_line_with_embedding(0, "[0.5,0.5,0.5,0.5]"),
    )
    .unwrap();
    let bad_dir = wal_dir(&s, "gbad");
    std::fs::create_dir_all(&bad_dir).unwrap();
    std::fs::write(
        bad_dir.join("b.jsonl"),
        wal_line_with_embedding(0, "\"not-a-vector\""),
    )
    .unwrap();

    let dry = ok(
        &s,
        "knowledge_strip_wal_embeddings",
        json!({"dry_run": true, "group_id": "gs"}),
    )
    .await;
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["records_rewritten"], 1);

    let real = ok(
        &s,
        "knowledge_strip_wal_embeddings",
        json!({"group_id": "gs"}),
    )
    .await;
    assert_eq!(real["dry_run"], false);
    assert_eq!(real["files_rewritten"], 1);
    assert!(real["bytes_after"].as_u64() < real["bytes_before"].as_u64());

    // Whole WAL root: includes the malformed-vector file, reported per file in `errors`.
    let all = ok(&s, "knowledge_strip_wal_embeddings", json!({})).await;
    let errors = all["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{all}");
    assert!(errors[0]["path"].as_str().unwrap().ends_with("b.jsonl"));

    // Works while degraded (exempt from the guard) and with nothing to strip.
    let d = svc(false);
    let r = ok(&d, "knowledge_strip_wal_embeddings", json!({})).await;
    assert_eq!(r["files_processed"], 0);

    let mut bad = all.clone();
    remove_key(&mut bad, "", "errors");
    assert_invalid(
        Kind::Result,
        "knowledge_strip_wal_embeddings",
        "no errors",
        &bad,
    );
    let mut bad = all.clone();
    set(&mut bad, "/errors/0", json!("just a string"));
    assert_invalid(
        Kind::Result,
        "knowledge_strip_wal_embeddings",
        "string error entry",
        &bad,
    );
    let mut bad = real.clone();
    set(&mut bad, "/dry_run", json!("false"));
    assert_invalid(
        Kind::Result,
        "knowledge_strip_wal_embeddings",
        "string dry_run",
        &bad,
    );
    let mut bad = real;
    rename_key(&mut bad, "", "bytes_before", "bytes_prior");
    assert_invalid(
        Kind::Result,
        "knowledge_strip_wal_embeddings",
        "no bytes_before",
        &bad,
    );
}

// ── knowledge_wal_mark_* ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn wal_marks() {
    let s = seeded().await;

    // A mark at a real position.
    let created = ok(
        &s,
        "knowledge_wal_mark_create",
        json!({"name": "m1", "group_id": G}),
    )
    .await;
    assert!(created["seq"].is_u64(), "{created}");
    assert!(created["generation"].is_string(), "{created}");

    // A mark in a group whose position is 0 and which has no content: seq and generation null.
    {
        let db = s.state.db.load_full().unwrap();
        db.connect()
            .unwrap()
            .set_wal_position("g2", 0, None, None)
            .unwrap();
    }
    let null_mark = ok(
        &s,
        "knowledge_wal_mark_create",
        json!({"name": "empty", "group_id": "g2"}),
    )
    .await;
    assert!(null_mark["seq"].is_null(), "{null_mark}");
    assert!(null_mark["generation"].is_null(), "{null_mark}");

    let listed = ok(&s, "knowledge_wal_mark_list", json!({"group_id": G})).await;
    assert_eq!(listed["checkpoints"].as_array().unwrap().len(), 1);
    assert_eq!(listed["checkpoints"][0]["reachable"], true);

    let listed_null = ok(&s, "knowledge_wal_mark_list", json!({"group_id": "g2"})).await;
    let cp = &listed_null["checkpoints"][0];
    assert!(cp["seq"].is_null() && cp["wal_min_seq"].is_null(), "{cp}");

    // The default group has no checkpoints.
    let none = ok(&s, "knowledge_wal_mark_list", json!({})).await;
    assert_eq!(none["checkpoints"], json!([]));

    // A WAL generation reset makes the mark unreachable.
    let gen_file = wal_dir(&s, G).join(".wal-generation.json");
    std::fs::write(&gen_file, r#"{"generation":"another"}"#).unwrap();
    let stale = ok(&s, "knowledge_wal_mark_list", json!({"group_id": G})).await;
    assert_eq!(stale["checkpoints"][0]["reachable"], false);

    let deleted = ok(
        &s,
        "knowledge_wal_mark_delete",
        json!({"name": "m1", "group_id": G}),
    )
    .await;
    assert_eq!(deleted["name"], "m1");

    // list and delete work without an open database.
    let d = svc(false);
    let degraded_list = ok(&d, "knowledge_wal_mark_list", json!({})).await;
    assert_eq!(degraded_list["group_id"], "liminis");

    // negatives: create
    let mut bad = created.clone();
    remove_key(&mut bad, "", "seq");
    assert_invalid(Kind::Result, "knowledge_wal_mark_create", "no seq", &bad);
    let mut bad = created.clone();
    set(&mut bad, "/seq", json!("7"));
    assert_invalid(
        Kind::Result,
        "knowledge_wal_mark_create",
        "string seq",
        &bad,
    );
    let mut bad = created.clone();
    remove_key(&mut bad, "", "generation");
    assert_invalid(
        Kind::Result,
        "knowledge_wal_mark_create",
        "no generation",
        &bad,
    );
    let mut bad = created.clone();
    rename_key(&mut bad, "", "group_id", "group");
    assert_invalid(
        Kind::Result,
        "knowledge_wal_mark_create",
        "no group_id",
        &bad,
    );
    // negatives: list
    let mut bad = listed.clone();
    remove_key(&mut bad, "", "checkpoints");
    assert_invalid(
        Kind::Result,
        "knowledge_wal_mark_list",
        "no checkpoints",
        &bad,
    );
    let mut bad = listed.clone();
    remove_key(&mut bad, "/checkpoints/0", "reachable");
    assert_invalid(
        Kind::Result,
        "knowledge_wal_mark_list",
        "no reachable",
        &bad,
    );
    let mut bad = listed.clone();
    set(&mut bad, "/checkpoints/0/wal_max_seq", json!("high"));
    assert_invalid(
        Kind::Result,
        "knowledge_wal_mark_list",
        "string wal_max_seq",
        &bad,
    );
    let mut bad = listed;
    rename_key(&mut bad, "/checkpoints/0", "generation", "wal_generation");
    assert_invalid(
        Kind::Result,
        "knowledge_wal_mark_list",
        "renamed generation",
        &bad,
    );
    // negatives: delete
    let mut bad = deleted.clone();
    remove_key(&mut bad, "", "name");
    assert_invalid(Kind::Result, "knowledge_wal_mark_delete", "no name", &bad);
    let mut bad = deleted;
    set(&mut bad, "/success", json!("true"));
    assert_invalid(
        Kind::Result,
        "knowledge_wal_mark_delete",
        "string success",
        &bad,
    );
}

// ── knowledge_rebuild_from_wal / knowledge_rebuild_status ───────────────────────────────────

#[tokio::test]
async fn rebuild_dry_run_and_reset_preview() {
    let s = seeded().await;

    // Non-streaming dry run (from_seq > 0 sidesteps the "group already has data" guard).
    let dry = ok(
        &s,
        "knowledge_rebuild_from_wal",
        json!({"group_id": G, "dry_run": true, "from_seq": 1}),
    )
    .await;
    assert_eq!(dry["dry_run"], true);
    assert!(dry["mutations_replayed"].as_u64().unwrap() > 0, "{dry}");
    assert!(dry["cross_group_rebind"].is_null());
    assert!(dry.get("indices_built").is_none());

    // Streaming dry run.
    let sdry = ok_streaming(
        &s,
        json!({"group_id": G, "dry_run": true, "from_seq": 1, "to_seq": 5}),
    )
    .await;
    assert_eq!(sdry["to_seq"], 5);

    // WAL generation reset: the dry run reports it instead of replaying.
    let gen_file = wal_dir(&s, G).join(".wal-generation.json");
    let original = std::fs::read_to_string(&gen_file).unwrap();
    std::fs::write(&gen_file, r#"{"generation":"other-gen"}"#).unwrap();
    let preview = ok(
        &s,
        "knowledge_rebuild_from_wal",
        json!({"group_id": G, "dry_run": true}),
    )
    .await;
    assert_eq!(preview["reset_detected"], true);
    assert!(preview["message"].is_string());
    std::fs::write(&gen_file, original).unwrap();

    // negatives (sync dry run)
    for what in [
        "mutations_replayed",
        "failed_samples",
        "last_committed_seq",
        "generation",
        "cross_group_rebind",
        "reset_detected",
    ] {
        let mut bad = dry.clone();
        remove_key(&mut bad, "", what);
        assert_invalid(Kind::Result, "knowledge_rebuild_from_wal", what, &bad);
    }
    let mut bad = dry.clone();
    rename_key(
        &mut bad,
        "",
        "mutations_replayed",
        "mutations_replayed_so_far",
    );
    assert_invalid(
        Kind::Result,
        "knowledge_rebuild_from_wal",
        "mutations_replayed_so_far (a progress-frame name)",
        &bad,
    );
    let mut bad = dry.clone();
    set(&mut bad, "/from_seq", json!("1"));
    assert_invalid(
        Kind::Result,
        "knowledge_rebuild_from_wal",
        "string from_seq",
        &bad,
    );
    let mut bad = dry;
    set(&mut bad, "/failed_samples", json!({"cypher": "x"}));
    assert_invalid(
        Kind::Result,
        "knowledge_rebuild_from_wal",
        "object failed_samples",
        &bad,
    );
    // negatives (reset preview)
    let mut bad = preview.clone();
    remove_key(&mut bad, "", "message");
    assert_invalid(
        Kind::Result,
        "knowledge_rebuild_from_wal",
        "preview without message",
        &bad,
    );
    let mut bad = preview;
    remove_key(&mut bad, "", "previous_generation");
    assert_invalid(
        Kind::Result,
        "knowledge_rebuild_from_wal",
        "preview without previous_generation",
        &bad,
    );
}

#[tokio::test]
async fn rebuild_streaming_with_failures() {
    let s = seeded().await;
    append_bad_lines(&first_jsonl(&wal_dir(&s, G)));

    let r = ok_streaming(&s, json!({"group_id": G, "force_clear": true})).await;
    assert_eq!(r["failed_lines"], 3);
    assert_eq!(r["unparseable_lines"], 1);
    assert_eq!(r["failed_samples"].as_array().unwrap().len(), 3);
    assert!(r["fidelity_warning"].is_string(), "{r}");
    assert_eq!(r["indices_built"], true);
    assert!(r["cross_group_rebind"].is_object(), "{r}");
    assert!(r.get("dry_run").is_none());

    // Streaming also validates when nothing failed (fidelity_warning null, empty samples).
    let s2 = seeded().await;
    let clean = ok_streaming(&s2, json!({"group_id": G, "force_clear": true})).await;
    assert!(clean["fidelity_warning"].is_null());
    assert_eq!(clean["failed_samples"], json!([]));

    let mut bad = r.clone();
    remove_key(&mut bad, "", "wal_files_processed");
    assert_invalid(
        Kind::Result,
        "knowledge_rebuild_from_wal",
        "no wal_files_processed",
        &bad,
    );
    let mut bad = r.clone();
    set(&mut bad, "/failed_samples/0/count", json!("1"));
    assert_invalid(
        Kind::Result,
        "knowledge_rebuild_from_wal",
        "string sample count",
        &bad,
    );
    let mut bad = r.clone();
    remove_key(&mut bad, "/failed_samples/0", "error");
    assert_invalid(
        Kind::Result,
        "knowledge_rebuild_from_wal",
        "sample without error",
        &bad,
    );
    let mut bad = r.clone();
    remove_key(&mut bad, "/cross_group_rebind", "bound");
    assert_invalid(
        Kind::Result,
        "knowledge_rebuild_from_wal",
        "rebind without bound",
        &bad,
    );
    let mut bad = r.clone();
    set(&mut bad, "/indices_built", json!("true"));
    assert_invalid(
        Kind::Result,
        "knowledge_rebuild_from_wal",
        "string indices_built",
        &bad,
    );
    let mut bad = r;
    set(&mut bad, "/fidelity_warning", json!(0.33));
    assert_invalid(
        Kind::Result,
        "knowledge_rebuild_from_wal",
        "numeric fidelity_warning",
        &bad,
    );
}

#[tokio::test]
async fn rebuild_background_job_and_status() {
    let s = seeded().await;
    append_bad_lines(&first_jsonl(&wal_dir(&s, G)));

    let started = ok(
        &s,
        "knowledge_rebuild_from_wal",
        json!({"group_id": G, "force_clear": true}),
    )
    .await;
    assert_eq!(started["status"], "running");
    let job_id = started["job_id"].as_str().unwrap().to_string();

    // A second call while the job runs acknowledges the same job. Whether the
    // job is still running when the call lands depends on scheduling (the
    // seeded WAL is tiny), so the test accepts both outcomes (#966):
    //  - first job still `running` after the call returned: status only moves
    //    forward, so it was running for the whole call and the server must
    //    have acknowledged it with the same `job_id`;
    //  - first job already terminal: a new job with a new `job_id` is correct
    //    server behaviour; wait for it so it cannot outlive the test.
    // The deterministic "ack while running" check is
    // `rebuild_status_running_failed_and_not_found`, which inserts a synthetic
    // Running job.
    let again = ok(
        &s,
        "knowledge_rebuild_from_wal",
        json!({"group_id": G, "force_clear": true}),
    )
    .await;
    let again_id = again["job_id"]
        .as_str()
        .expect("second rebuild call returns a job_id")
        .to_string();
    let first_after = ok(&s, "knowledge_rebuild_status", json!({"job_id": job_id})).await;
    if first_after["status"] == "running" {
        assert_eq!(
            again_id, job_id,
            "first job {job_id} was still running after the second call, \
             which must acknowledge it, but it returned job {again_id}: {again}"
        );
    } else if again_id != job_id {
        let second = wait_for_job(&s, &again_id).await;
        assert_eq!(
            second["status"], "completed",
            "second job {again_id} (started after first job {job_id} finished): {second}"
        );
    }

    let done = wait_for_job(&s, &job_id).await;
    assert_eq!(done["status"], "completed", "{done}");
    let result = &done["result"];
    assert_eq!(result["dry_run"], false);
    assert!(
        result.get("success").is_none(),
        "job result has no `success`"
    );
    assert_eq!(result["failed_lines"], 3);
    assert_eq!(result["indices_built"], true);
    assert!(result["cross_group_rebind"].is_object());
    assert_eq!(done["mutations_replayed"], result["mutations_replayed"]);
    assert!(done["error"].is_null());

    // negatives (completed job)
    let mut bad = done.clone();
    remove_key(&mut bad, "", "job_id");
    assert_invalid(Kind::Result, "knowledge_rebuild_status", "no job_id", &bad);
    let mut bad = done.clone();
    remove_key(&mut bad, "", "elapsed_seconds");
    assert_invalid(
        Kind::Result,
        "knowledge_rebuild_status",
        "no elapsed_seconds",
        &bad,
    );
    let mut bad = done.clone();
    set(&mut bad, "/status", json!("finished"));
    assert_invalid(
        Kind::Result,
        "knowledge_rebuild_status",
        "unknown status",
        &bad,
    );
    let mut bad = done.clone();
    set(&mut bad, "/start_time", json!("2026-11-30 04:15:34"));
    assert_invalid(
        Kind::Result,
        "knowledge_rebuild_status",
        "zone-less start_time",
        &bad,
    );
    let mut bad = done.clone();
    remove_key(&mut bad, "", "error");
    assert_invalid(Kind::Result, "knowledge_rebuild_status", "no error", &bad);
    let mut bad = done.clone();
    remove_key(&mut bad, "/result", "mutations_replayed");
    assert_invalid(
        Kind::Result,
        "knowledge_rebuild_status",
        "result without counter",
        &bad,
    );
    let mut bad = done.clone();
    remove_key(&mut bad, "/result", "dry_run");
    assert_invalid(
        Kind::Result,
        "knowledge_rebuild_status",
        "result without dry_run",
        &bad,
    );
    let mut bad = done;
    set(&mut bad, "/wal_files_total", json!("1"));
    assert_invalid(
        Kind::Result,
        "knowledge_rebuild_status",
        "string wal_files_total",
        &bad,
    );
    // negatives (job started)
    let mut bad = started.clone();
    remove_key(&mut bad, "", "job_id");
    assert_invalid(
        Kind::Result,
        "knowledge_rebuild_from_wal",
        "ack without job_id",
        &bad,
    );
    let mut bad = started;
    remove_key(&mut bad, "", "status");
    assert_invalid(
        Kind::Result,
        "knowledge_rebuild_from_wal",
        "ack without status",
        &bad,
    );
}

#[tokio::test]
async fn rebuild_job_after_wal_generation_reset() {
    let s = seeded().await;
    let gen_file = wal_dir(&s, G).join(".wal-generation.json");
    std::fs::write(&gen_file, r#"{"generation":"reset-gen"}"#).unwrap();

    // Without a dry run the reset forces a purge and full replay (no force_clear needed).
    let started = ok(&s, "knowledge_rebuild_from_wal", json!({"group_id": G})).await;
    let job_id = started["job_id"].as_str().unwrap().to_string();
    let done = wait_for_job(&s, &job_id).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["result"]["reset_detected"], true);
    assert_eq!(done["result"]["generation"], "reset-gen");
    assert!(done["result"]["previous_generation"].is_string());
}

#[tokio::test]
async fn rebuild_status_running_failed_and_not_found() {
    let s = svc(true);

    let nf = ok(&s, "knowledge_rebuild_status", json!({"job_id": "nope"})).await;
    assert_eq!(nf, json!({"status": "not_found"}));

    {
        let mut jobs = s.state.rebuild_jobs.lock().unwrap();
        jobs.insert("run".into(), RebuildJob::new("run".into()));
        let mut failed = RebuildJob::new("bad".into());
        failed.status = JobStatus::Failed;
        failed.error = Some("Task panicked: boom".into());
        jobs.insert("bad".into(), failed);
    }
    let running = ok(&s, "knowledge_rebuild_status", json!({"job_id": "run"})).await;
    assert_eq!(running["status"], "running");
    assert!(running["result"].is_null() && running["error"].is_null());
    let failed = ok(&s, "knowledge_rebuild_status", json!({"job_id": "bad"})).await;
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["error"], "Task panicked: boom");

    // A rebuild requested while a job runs acknowledges that job (the registry holds "run").
    let wal = wal_dir(&s, "liminis");
    std::fs::create_dir_all(&wal).unwrap();
    std::fs::write(
        wal.join("a.jsonl"),
        wal_line_with_embedding(0, "[1.0,0.0,0.0,0.0]"),
    )
    .unwrap();
    let ack = ok(&s, "knowledge_rebuild_from_wal", json!({"from_seq": 1})).await;
    assert_eq!(ack["job_id"], "run");

    // Missing job_id is a JSON-RPC error, not a result.
    let resp = call(&s, "knowledge_rebuild_status", json!({})).await;
    assert!(resp.get("error").is_some(), "{resp}");

    let mut bad = nf.clone();
    set(&mut bad, "/status", json!("missing"));
    assert_invalid(
        Kind::Result,
        "knowledge_rebuild_status",
        "unknown status",
        &bad,
    );
    let mut bad = running.clone();
    remove_key(&mut bad, "", "result");
    assert_invalid(Kind::Result, "knowledge_rebuild_status", "no result", &bad);
    let mut bad = failed.clone();
    set(&mut bad, "/error", json!(5));
    assert_invalid(
        Kind::Result,
        "knowledge_rebuild_status",
        "numeric error",
        &bad,
    );
    let mut bad = failed;
    set(&mut bad, "/mutations_replayed", json!(-1));
    assert_invalid(
        Kind::Result,
        "knowledge_rebuild_status",
        "negative counter",
        &bad,
    );
}

// ── knowledge_recover ───────────────────────────────────────────────────────────────────────

/// Creates an initialised database file at the service's `db_path` (the "checkpoint").
fn make_checkpoint(db_path: &str) {
    let db = lcg_core::Db::open(db_path).unwrap();
    db.connect().unwrap().init_schema(4).unwrap();
}

#[tokio::test]
async fn recover_strategies_in_degraded_mode() {
    // drop_lbug_wal: no checkpoint file -> reported failure (success: false + error).
    let s = svc(false);
    let failed = ok(
        &s,
        "knowledge_recover",
        json!({"strategy": "drop_lbug_wal"}),
    )
    .await;
    assert_eq!(failed["success"], false);
    assert!(failed["error"].is_string());
    assert_eq!(failed["restart_required"], false);

    // drop_lbug_wal: with a checkpoint -> success.
    let s = svc(false);
    make_checkpoint(&s.state.db_path);
    let dropped = ok(
        &s,
        "knowledge_recover",
        json!({"strategy": "drop_lbug_wal"}),
    )
    .await;
    assert_eq!(dropped["success"], true, "{dropped}");
    assert!(dropped.get("error").is_none());

    // rebuild_from_workspace_wal: an empty WAL root rebuilds an empty graph.
    let s = svc(false);
    let rebuilt = ok(
        &s,
        "knowledge_recover",
        json!({"strategy": "rebuild_from_workspace_wal"}),
    )
    .await;
    assert_eq!(rebuilt["success"], true, "{rebuilt}");

    // restore_from_backup: no backup -> failure; with a `.pre-*-backup` -> success.
    let s = svc(false);
    let no_backup = ok(
        &s,
        "knowledge_recover",
        json!({"strategy": "restore_from_backup"}),
    )
    .await;
    assert_eq!(no_backup["success"], false);
    assert!(no_backup["error"].as_str().unwrap().contains("backup"));
    let s = svc(false);
    make_checkpoint(&s.state.db_path);
    std::fs::copy(
        &s.state.db_path,
        format!("{}.pre-test-backup", s.state.db_path),
    )
    .unwrap();
    std::fs::remove_file(&s.state.db_path).unwrap();
    let restored = ok(
        &s,
        "knowledge_recover",
        json!({"strategy": "restore_from_backup"}),
    )
    .await;
    assert_eq!(restored["success"], true, "{restored}");

    // An unknown or missing strategy is a JSON-RPC error.
    let s = svc(false);
    let resp = call(&s, "knowledge_recover", json!({"strategy": "nope"})).await;
    assert!(resp.get("error").is_some(), "{resp}");
    let resp = call(&s, "knowledge_recover", json!({})).await;
    assert!(resp.get("error").is_some(), "{resp}");

    // negatives
    let mut bad = dropped.clone();
    remove_key(&mut bad, "", "restart_required");
    assert_invalid(
        Kind::Result,
        "knowledge_recover",
        "no restart_required",
        &bad,
    );
    let mut bad = dropped.clone();
    remove_key(&mut bad, "", "strategy");
    assert_invalid(Kind::Result, "knowledge_recover", "no strategy", &bad);
    let mut bad = dropped;
    set(&mut bad, "/success", json!("true"));
    assert_invalid(Kind::Result, "knowledge_recover", "string success", &bad);
    let mut bad = failed;
    set(&mut bad, "/error", json!(["x"]));
    assert_invalid(Kind::Result, "knowledge_recover", "array error", &bad);
}

// ── knowledge_recover_full ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn recover_full() {
    // Healthy: idempotent no-op.
    let s = svc(true);
    let noop = ok(&s, "knowledge_recover_full", json!({})).await;
    assert_eq!(noop["recovery_needed"], false);

    // Degraded: checkpoint drop + replay + reindex.
    let s = svc(false);
    let done = ok(&s, "knowledge_recover_full", json!({})).await;
    assert_eq!(done["success"], true, "{done}");
    assert_eq!(done["recovery_needed"], true);
    assert_eq!(done["indexes_rebuilt"], true);

    #[cfg(unix)]
    {
        // Degraded and the database path cannot be (re)created: reported failure. The database file
        // is garbage (so opening fails) inside a read-only directory (so the fallback cannot delete
        // it). Skipped silently when permissions are not enforced (e.g. running as root).
        let s = svc(false);
        let garbage = PathBuf::from(&s.state.db_path);
        std::fs::write(&garbage, b"this is not a database").unwrap();
        let parent = garbage.parent().unwrap().to_path_buf();
        let perms = std::fs::metadata(&parent).unwrap().permissions();
        let mut ro = perms.clone();
        std::os::unix::fs::PermissionsExt::set_mode(&mut ro, 0o555);
        std::fs::set_permissions(&parent, ro).unwrap();
        let resp = call(&s, "knowledge_recover_full", json!({})).await;
        std::fs::set_permissions(&parent, perms).unwrap();
        let failed = result_of(&resp);
        assert_object("knowledge_recover_full", &failed);
        assert_valid(Kind::Result, "knowledge_recover_full", &failed);
        if failed["success"] == false {
            assert!(failed["error"].is_string());
            let mut bad = failed.clone();
            remove_key(&mut bad, "", "error");
            assert_invalid(
                Kind::Result,
                "knowledge_recover_full",
                "failure without error",
                &bad,
            );
        } else {
            eprintln!("permissions not enforced; recover_full failure shape not reached");
        }
    }

    for (name, v) in [("noop", &noop), ("done", &done)] {
        for what in [
            "recovery_needed",
            "episodes_before",
            "mutations_replayed",
            "episodes_after",
            "indexes_rebuilt",
        ] {
            let mut bad = v.clone();
            remove_key(&mut bad, "", what);
            assert_invalid(
                Kind::Result,
                "knowledge_recover_full",
                &format!("{name} - {what}"),
                &bad,
            );
        }
    }
    let mut bad = done.clone();
    set(&mut bad, "/episodes_after", json!("0"));
    assert_invalid(
        Kind::Result,
        "knowledge_recover_full",
        "string episodes_after",
        &bad,
    );
    let mut bad = done;
    rename_key(
        &mut bad,
        "",
        "mutations_replayed",
        "mutations_replayed_so_far",
    );
    assert_invalid(
        Kind::Result,
        "knowledge_recover_full",
        "mutations_replayed_so_far",
        &bad,
    );
}

// ── knowledge_close ─────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn close() {
    for open in [true, false] {
        let s = svc(open);
        let r = ok(&s, "knowledge_close", json!({})).await;
        assert_eq!(r, json!({"status": "closed"}));
        if open {
            let mut bad = r.clone();
            remove_key(&mut bad, "", "status");
            assert_invalid(Kind::Result, "knowledge_close", "no status", &bad);
            let mut bad = r;
            set(&mut bad, "/status", json!(true));
            assert_invalid(Kind::Result, "knowledge_close", "boolean status", &bad);
        }
    }
}

#[test]
fn unexercised_shapes_are_documented() {
    assert!(!UNEXERCISED.is_empty());
    for (what, why) in UNEXERCISED {
        assert!(!what.is_empty() && !why.is_empty());
    }
}
