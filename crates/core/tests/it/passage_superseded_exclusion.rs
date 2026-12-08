//! Issue #1054 / ADR-1054: `knowledge_search_passages` leaves out passages whose episode is no
//! longer believed, in every mode, unless `include_superseded: true`; and every passage states
//! its `belief`.
//!
//! Episodes are inserted directly with chosen one-hot embeddings (see `passage_hybrid_search`),
//! so the ranking is fully determined and a superseded twin can be made to outrank its successor.

use serde_json::{json, Value};

use crate::passage_hybrid_search::{
    doc, embedder, ep, graded_query, make_state, one_hot, params, search, try_search, uuids, Ep, G,
};

const PAST: &str = "2026-01-01 00:00:00";
const FUTURE: &str = "2099-01-01 00:00:00";

/// `old` (superseded by `new`, matching the query better) and `new`, both about `quokkaplex`.
fn revised(superseded_at: &'static str) -> [Ep; 2] {
    let mut old = doc("old", "d", "primary", "quokkaplex decision: use plan A", 0);
    old.superseded = Some((superseded_at, "episode", "new", "revision"));
    let new = doc(
        "new",
        "d",
        "primary",
        "quokkaplex decision: use plan B after the rollout review",
        1,
    );
    [old, new]
}

fn with(mut p: Value, key: &str, v: Value) -> Value {
    p[key] = v;
    p
}

/// The request shapes of AC1: vector and hybrid, with the belief rules on and off, with and
/// without `queries`.
fn shapes() -> Vec<(String, Value)> {
    let mut out = Vec::new();
    for mode in ["vector", "hybrid"] {
        for belief in [true, false] {
            let base = with(params("quokkaplex", mode), "belief_aware", json!(belief));
            out.push((format!("{mode} belief_aware={belief}"), base.clone()));
            out.push((
                format!("{mode} belief_aware={belief} queries"),
                with(base, "queries", json!(["quokkaplex rollout"])),
            ));
        }
    }
    out
}

fn embedder_for_all() -> std::sync::Arc<dyn lcg_core::embedder::Embedder> {
    embedder(&[
        ("quokkaplex", graded_query()),
        ("quokkaplex rollout", graded_query()),
    ])
}

#[tokio::test]
async fn default_search_returns_only_the_current_text_in_every_mode() {
    let (state, _db, _d) = make_state(embedder_for_all(), &revised(PAST));
    for (label, p) in shapes() {
        let got = search(&state, p).await;
        assert_eq!(uuids(&got), vec!["new"], "{label}");
        assert_eq!(got[0]["belief"], json!("current"), "{label}");
        for k in ["superseded_at", "superseded_by", "supersession_reason"] {
            assert!(got[0].get(k).is_none(), "{label}: current has {k}");
        }
    }
}

#[tokio::test]
async fn include_superseded_returns_both_with_provenance_and_ranks_the_old_below() {
    let (state, _db, _d) = make_state(embedder_for_all(), &revised(PAST));
    for (label, p) in shapes() {
        let got = search(&state, with(p, "include_superseded", json!(true))).await;
        // The stale rule (demote below the successor) is a belief-aware ranking rule: without it
        // the first-stage order stands (see the next test).
        if label.contains("belief_aware=true") {
            assert_eq!(uuids(&got), vec!["new", "old"], "{label}");
        } else {
            let mut ids = uuids(&got);
            ids.sort();
            assert_eq!(ids, vec!["new", "old"], "{label}");
        }
        let by = |u: &str| got.iter().find(|x| x["uuid"] == u).unwrap().clone();
        let (new, old) = (by("new"), by("old"));
        assert_eq!(new["belief"], json!("current"), "{label}");
        assert_eq!(old["belief"], json!("superseded"), "{label}");
        assert_eq!(old["superseded_at"], json!(PAST), "{label}");
        assert_eq!(old["superseded_by"], json!("new"), "{label}");
        assert_eq!(old["supersession_reason"], json!("revision"), "{label}");
        assert!(new.get("superseded_at").is_none(), "{label}");
    }
}

#[tokio::test]
async fn include_superseded_without_belief_rules_returns_both_undemoted() {
    // `belief_aware: false` + `include_superseded: true`: marked, but ordered by the first stage.
    let (state, _db, _d) = make_state(embedder_for_all(), &revised(PAST));
    for mode in ["vector", "hybrid"] {
        let p = with(
            with(params("quokkaplex", mode), "belief_aware", json!(false)),
            "include_superseded",
            json!(true),
        );
        let got = search(&state, p).await;
        assert_eq!(uuids(&got), vec!["old", "new"], "{mode}");
        assert_eq!(got[0]["belief"], json!("superseded"), "{mode}");
        assert_eq!(got[1]["belief"], json!("current"), "{mode}");
    }
}

#[tokio::test]
async fn a_pending_future_supersession_is_still_returned_as_current() {
    let (state, _db, _d) = make_state(embedder_for_all(), &revised(FUTURE));
    for (label, p) in shapes() {
        let got = search(&state, p).await;
        assert_eq!(uuids(&got), vec!["old", "new"], "{label}");
        for passage in &got {
            assert_eq!(passage["belief"], json!("current"), "{label}");
            assert!(passage.get("superseded_at").is_none(), "{label}");
        }
    }
}

#[tokio::test]
async fn num_results_current_passages_come_back_when_superseded_ones_rank_higher() {
    // Seven superseded passages all closer to the query than the two current ones; the old
    // 3×num_results pool (6) would hold none of the current ones.
    let names: [&'static str; 7] = ["s0", "s1", "s2", "s3", "s4", "s5", "s6"];
    let mut eps: Vec<Ep> = Vec::new();
    for n in names {
        let mut e = ep(n, "quokkaplex stale text", 0);
        e.superseded = Some((PAST, "episode", "cur-a", "revision"));
        eps.push(e);
    }
    eps.push(ep("cur-a", "quokkaplex current text one", 1));
    eps.push(ep("cur-b", "quokkaplex current text two", 2));
    let (state, _db, _d) = make_state(embedder(&[("quokkaplex", graded_query())]), &eps);
    for mode in ["vector", "hybrid"] {
        for belief in [true, false] {
            let p = with(
                with(params("quokkaplex", mode), "num_results", json!(2)),
                "belief_aware",
                json!(belief),
            );
            let got = search(&state, p).await;
            let mut ids = uuids(&got);
            ids.sort();
            assert_eq!(ids, vec!["cur-a", "cur-b"], "{mode} belief_aware={belief}");
        }
    }
}

#[tokio::test]
async fn an_uncommitted_document_revision_is_not_believed() {
    let mut pending = ep("pending", "quokkaplex pending revision text", 0);
    pending.revision = Some(("rev-1", None));
    let mut committed = ep("committed", "quokkaplex committed revision text", 1);
    committed.revision = Some(("rev-0", Some("2026-01-01 00:00:00")));
    let (state, _db, _d) = make_state(
        embedder(&[("quokkaplex", graded_query())]),
        &[pending, committed],
    );
    for mode in ["vector", "hybrid"] {
        let got = search(&state, params("quokkaplex", mode)).await;
        assert_eq!(uuids(&got), vec!["committed"], "{mode}");
        let all = search(
            &state,
            with(
                params("quokkaplex", mode),
                "include_superseded",
                json!(true),
            ),
        )
        .await;
        let p = all.iter().find(|x| x["uuid"] == "pending").unwrap();
        assert_eq!(p["belief"], json!("superseded"), "{mode}");
        // Never superseded by anything: no supersession fields to report.
        assert!(p.get("superseded_at").is_none(), "{mode}");
    }
}

#[tokio::test]
async fn a_removed_chunk_is_excluded_and_carries_its_reason_when_included() {
    let mut gone = ep("gone", "quokkaplex removed note", 0);
    gone.superseded = Some((PAST, "", "", "chunk_removed"));
    let (state, _db, _d) = make_state(
        embedder(&[("quokkaplex", graded_query())]),
        &[gone, ep("kept", "quokkaplex kept note", 1)],
    );
    for mode in ["vector", "hybrid"] {
        assert_eq!(
            uuids(&search(&state, params("quokkaplex", mode)).await),
            vec!["kept"],
            "{mode}"
        );
        let all = search(
            &state,
            with(
                params("quokkaplex", mode),
                "include_superseded",
                json!(true),
            ),
        )
        .await;
        let g = all.iter().find(|x| x["uuid"] == "gone").unwrap();
        assert_eq!(g["supersession_reason"], json!("chunk_removed"), "{mode}");
        assert!(g.get("superseded_by").is_none(), "{mode}");
    }
}

#[tokio::test]
async fn only_superseded_match_returns_nothing_by_default() {
    let mut only = ep("only", "quokkaplex lonely note", 0);
    only.superseded = Some((PAST, "episode", "elsewhere", "revision"));
    let (state, _db, _d) = make_state(embedder(&[("quokkaplex", graded_query())]), &[only]);
    for mode in ["vector", "hybrid"] {
        assert!(search(&state, params("quokkaplex", mode)).await.is_empty());
    }
}

#[tokio::test]
async fn a_derived_page_citing_a_superseded_note_is_returned_unanchored() {
    // The stale primary note is gone from the candidate set, so the derived page is not ranked
    // below it any more and the live primary note is the only anchor left.
    let mut old_src = doc("old-src", "src", "primary", "quokkaplex plan A", 0);
    old_src.superseded = Some((PAST, "episode", "new-src", "revision"));
    let eps = [
        old_src,
        doc("new-src", "src", "primary", "quokkaplex plan B", 2),
        doc(
            "page",
            "page",
            "derived",
            "quokkaplex summary of [[src]]",
            1,
        ),
    ];
    let (state, _db, _d) = make_state(embedder(&[("quokkaplex", graded_query())]), &eps);
    for mode in ["vector", "hybrid"] {
        let got = uuids(&search(&state, params("quokkaplex", mode)).await);
        assert!(!got.contains(&"old-src".to_string()), "{mode}: {got:?}");
        assert!(got.contains(&"page".to_string()), "{mode}: {got:?}");
        assert!(got.contains(&"new-src".to_string()), "{mode}: {got:?}");
    }
}

#[tokio::test]
async fn every_passage_carries_belief_with_or_without_belief_rules() {
    let (state, _db, _d) = make_state(
        embedder(&[("quokkaplex", graded_query())]),
        &[ep("a", "quokkaplex a", 0), ep("b", "quokkaplex b", 1)],
    );
    for mode in ["vector", "hybrid"] {
        for belief in [true, false] {
            let p = with(params("quokkaplex", mode), "belief_aware", json!(belief));
            for passage in search(&state, p).await {
                assert_eq!(passage["belief"], json!("current"), "{mode} {belief}");
            }
        }
    }
}

#[tokio::test]
async fn include_superseded_must_be_a_boolean_and_null_means_the_default() {
    let (state, _db, _d) = make_state(embedder_for_all(), &revised(PAST));
    for bad in [json!("yes"), json!(1), json!([true])] {
        let v = try_search(
            &state,
            with(
                params("quokkaplex", "vector"),
                "include_superseded",
                bad.clone(),
            ),
        )
        .await;
        assert!(v.get("error").is_some(), "{bad} accepted: {v}");
    }
    let got = search(
        &state,
        with(
            params("quokkaplex", "vector"),
            "include_superseded",
            Value::Null,
        ),
    )
    .await;
    assert_eq!(uuids(&got), vec!["new"]);
}

#[tokio::test]
async fn the_probe_excludes_at_the_query_instant_and_keeps_a_future_supersession() {
    // `superseded_at == t` is no longer believed at `t` (ADR-0705: at or before); one microsecond
    // earlier it still is.
    let eps = [
        {
            let mut e = ep("at", "quokkaplex at", 0);
            e.superseded = Some(("2026-06-01 00:00:00", "episode", "x", "revision"));
            e
        },
        ep("live", "quokkaplex live", 1),
    ];
    let (_state, db, _d) = make_state(embedder(&[]), &eps);
    let conn = db.connect().unwrap();
    let t = 1_780_272_000_000_000_i64; // 2026-06-01T00:00:00Z
    let believed = |at: Option<i64>| -> Vec<String> {
        let mut v: Vec<String> = conn
            .vector_search_episodic_origins(&one_hot(0), Some(&[G]), 10, None, at)
            .unwrap()
            .into_iter()
            .map(|p| p.uuid)
            .collect();
        v.sort();
        v
    };
    assert_eq!(believed(None), vec!["at", "live"]);
    assert_eq!(believed(Some(t)), vec!["live"]);
    assert_eq!(believed(Some(t - 1)), vec!["at", "live"]);
    let fts = |at: Option<i64>| -> Vec<String> {
        let mut v: Vec<String> = conn
            .fts_search_episodic("quokkaplex", Some(&[G]), None, 10, at)
            .unwrap()
            .into_iter()
            .map(|(u, _)| u)
            .collect();
        v.sort();
        v
    };
    assert_eq!(fts(None), vec!["at", "live"]);
    assert_eq!(fts(Some(t)), vec!["live"]);
}
