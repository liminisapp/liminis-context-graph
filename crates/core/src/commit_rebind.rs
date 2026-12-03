//! Commit-time re-resolution of new entities (issue #1005, ADR-1005).
//!
//! Phase B resolves entities lock-free against committed state, so two ingests in flight that
//! mention the same *new* entity both classify it as new and Phase C would insert both
//! (ADR-0029's accepted TOCTOU race). Phase C already re-resolves edge endpoints under the write
//! lock; this module closes the same gap for entity *creation*, for the exact-name and alias
//! rules only (embedding candidates and the LLM judge are not repeated under the lock).
//!
//! [`recheck_inserts`] is a pure read: given the entities Phase B classed as new, it reports for
//! each whether a committed entity now holds the name (`Rebind`), several do (`Ambiguous`), or
//! none does. `episode.rs` then turns a `Rebind` into the ordinary merge-into-existing decision,
//! so MENTIONS, edge endpoints, provenance and the WAL all follow with no new statement shape.
//! Everything here runs under the write lock, so it must never call the LLM or the embedder.

use crate::db::{compute_lookup_key, Conn};
use crate::error::Error;
use crate::types::EntityRow;

/// What the commit-time re-check found for one entity Phase B classed as new.
#[derive(Debug, Clone)]
pub(crate) enum RebindOutcome {
    /// Not re-checked (Phase B already matched it) or no committed holder: insert as today.
    None,
    /// Exactly one live committed entity holds the name or alias: bind to it.
    Rebind(Box<EntityRow>),
    /// Several live committed entities hold it: insert as today. `alias_only` is true when the
    /// ambiguity is among alias holders with no primary-name holder — the case Phase B reports as
    /// `alias_ambiguous` and the caller must not count a second time.
    Ambiguous { alias_only: bool },
}

/// Equality is by outcome kind and the matched entity's uuid (`EntityRow` is not `PartialEq`).
impl PartialEq for RebindOutcome {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (RebindOutcome::None, RebindOutcome::None) => true,
            (RebindOutcome::Rebind(a), RebindOutcome::Rebind(b)) => a.uuid == b.uuid,
            (
                RebindOutcome::Ambiguous { alias_only: a },
                RebindOutcome::Ambiguous { alias_only: b },
            ) => a == b,
            _ => false,
        }
    }
}

/// One entity to re-check: its trimmed name and kind, as Phase B looked it up.
pub(crate) struct InsertCandidate<'a> {
    /// Index into the episode's entity list (and so into the decisions).
    pub index: usize,
    pub name: &'a str,
    pub kind: &'a str,
}

/// Re-resolves `candidates` against the committed graph of `group_id`, in one batched
/// `lookup_key IN [...]` query plus, lazily and at most once, the group's alias-bearing entities.
///
/// Returns one outcome per candidate, in order. Reads committed state only — never this
/// episode's own inserts, because the caller runs it before the first insert — so two same-name
/// entities within one extraction behave exactly as before.
///
/// Rules mirror Phase B (`resolve_phase_b`): group- and kind-scoped, case-insensitive, primary
/// name first and aliases only when no primary holder exists; a `Merged` tombstone is followed to
/// its survivor, kept only when the survivor has the same kind; `Merged` rows never hold aliases.
pub(crate) fn recheck_inserts(
    conn: &Conn,
    group_id: &str,
    candidates: &[InsertCandidate<'_>],
) -> Result<Vec<RebindOutcome>, Error> {
    let mut outcomes = vec![RebindOutcome::None; candidates.len()];
    let live: Vec<(usize, &InsertCandidate<'_>)> = candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| !c.name.trim().is_empty())
        .collect();
    if live.is_empty() {
        return Ok(outcomes);
    }

    let mut keys: Vec<String> = live
        .iter()
        .map(|(_, c)| compute_lookup_key(group_id, c.kind, c.name))
        .collect();
    keys.sort();
    keys.dedup();
    let rows = conn.entities_by_lookup_keys(&keys)?;
    let mut by_key: std::collections::HashMap<String, Vec<EntityRow>> =
        std::collections::HashMap::new();
    for row in rows {
        // Rebuilt from the row, not read from the column: a row whose stored key is stale
        // (raw-Cypher rename) must not match under a name it no longer has.
        let key = compute_lookup_key(&row.group_id, &row.kind, &row.name);
        by_key.entry(key).or_default().push(row);
    }

    let mut alias_index: Option<crate::episode::AliasIndex> = None;
    for (slot, cand) in live {
        let key = compute_lookup_key(group_id, cand.kind, cand.name);
        // Distinct live primary holders (tombstones followed to a same-kind survivor).
        let mut holders: Vec<EntityRow> = Vec::new();
        for row in by_key.get(&key).map(Vec::as_slice).unwrap_or(&[]) {
            if row.group_id != group_id || row.kind != cand.kind {
                continue;
            }
            let live_row = if row.labels.iter().any(|l| l == "Merged") {
                match crate::cross_group::follow_merged_into_chain(conn, group_id, row.clone())? {
                    Some(survivor) if survivor.kind == cand.kind => survivor,
                    _ => continue,
                }
            } else {
                row.clone()
            };
            if !holders.iter().any(|h| h.uuid == live_row.uuid) {
                holders.push(live_row);
            }
        }
        if !holders.is_empty() {
            outcomes[slot] = match holders.len() {
                1 => RebindOutcome::Rebind(Box::new(holders.remove(0))),
                _ => RebindOutcome::Ambiguous { alias_only: false },
            };
            continue;
        }

        // Alias step: only when no primary name matched, as in Phase B.
        let akey = crate::aliases::alias_key(cand.name.trim());
        if akey.is_empty() {
            continue;
        }
        if alias_index.is_none() {
            alias_index = Some(crate::episode::build_alias_index(
                conn.entities_with_aliases(group_id)?,
            ));
        }
        if let Some(found) = alias_index
            .as_ref()
            .and_then(|idx| idx.get(&(cand.kind.to_string(), akey)))
        {
            outcomes[slot] = match found.as_slice() {
                [only] => RebindOutcome::Rebind(Box::new(only.clone())),
                _ => RebindOutcome::Ambiguous { alias_only: true },
            };
        }
    }
    Ok(outcomes)
}

/// What a rebind writes to the matched entity's summary — without an LLM or an embedder call
/// (ADR-0543). `Some((summary, embedding))` writes both in the existing single `SET` statement;
/// `None` links only (summary and embedding untouched).
///
/// Only an incoming summary that is used verbatim can be written: its embedding was computed in
/// Phase A for exactly that text. Anything needing consolidation (both sides carry text) would
/// need a fresh embedding that cannot be computed under the lock, and a summary-only `SET` would
/// leave a stale `summary_embedding`, so it links only.
pub(crate) fn rebind_summary_write(
    current: &str,
    incoming: &str,
    incoming_embedding: &[f32],
) -> Option<(String, Vec<f32>)> {
    use crate::summary_merge::{decide_consolidation, ConsolidationPlan};
    match decide_consolidation(current, incoming) {
        ConsolidationPlan::UseIncoming(s) if s == incoming && !incoming_embedding.is_empty() => {
            Some((s, incoming_embedding.to_vec()))
        }
        ConsolidationPlan::UseIncoming(_)
        | ConsolidationPlan::Keep
        | ConsolidationPlan::Consolidate => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    fn open() -> (tempfile::TempDir, Db) {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Db::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        db.connect().unwrap().init_schema(4).unwrap();
        (dir, db)
    }

    fn entity(uuid: &str, name: &str, group: &str, kind: &str, aliases: &[&str]) -> EntityRow {
        EntityRow {
            uuid: uuid.into(),
            name: name.into(),
            group_id: group.into(),
            kind: kind.into(),
            labels: vec!["Entity".into()],
            created_at: "2026-01-01T00:00:00Z".into(),
            name_embedding: vec![0.0; 4],
            summary_embedding: vec![0.0; 4],
            aliases: aliases.iter().map(|s| s.to_string()).collect(),
            attributes: "{}".into(),
            ..Default::default()
        }
    }

    fn cand<'a>(index: usize, name: &'a str, kind: &'a str) -> InsertCandidate<'a> {
        InsertCandidate { index, name, kind }
    }

    #[test]
    fn no_holder_is_none() {
        let (_d, db) = open();
        let conn = db.connect().unwrap();
        let out = recheck_inserts(&conn, "g", &[cand(0, "Quill Project", "Entity")]).unwrap();
        assert_eq!(out, vec![RebindOutcome::None]);
    }

    #[test]
    fn empty_candidates_is_empty() {
        let (_d, db) = open();
        let conn = db.connect().unwrap();
        assert!(recheck_inserts(&conn, "g", &[]).unwrap().is_empty());
    }

    #[test]
    fn single_holder_rebinds_case_insensitively() {
        let (_d, db) = open();
        let conn = db.connect().unwrap();
        conn.insert_entity(&entity("u1", "Quill Project", "g", "Entity", &[]))
            .unwrap();
        let out = recheck_inserts(&conn, "g", &[cand(0, "  quill PROJECT ", "Entity")]).unwrap();
        match &out[0] {
            RebindOutcome::Rebind(row) => assert_eq!(row.uuid, "u1"),
            other => panic!("expected rebind, got {other:?}"),
        }
    }

    #[test]
    fn two_holders_are_ambiguous() {
        let (_d, db) = open();
        let conn = db.connect().unwrap();
        conn.insert_entity(&entity("u1", "Quill Project", "g", "Entity", &[]))
            .unwrap();
        conn.insert_entity(&entity("u2", "quill project", "g", "Entity", &[]))
            .unwrap();
        let out = recheck_inserts(&conn, "g", &[cand(0, "Quill Project", "Entity")]).unwrap();
        assert_eq!(out, vec![RebindOutcome::Ambiguous { alias_only: false }]);
    }

    #[test]
    fn other_group_and_other_kind_never_match() {
        let (_d, db) = open();
        let conn = db.connect().unwrap();
        conn.insert_entity(&entity("u1", "Quill Project", "other", "Entity", &[]))
            .unwrap();
        conn.insert_entity(&entity("u2", "Quill Project", "g", "Project", &[]))
            .unwrap();
        let out = recheck_inserts(&conn, "g", &[cand(0, "Quill Project", "Entity")]).unwrap();
        assert_eq!(out, vec![RebindOutcome::None]);
    }

    #[test]
    fn alias_holder_rebinds_and_two_alias_holders_are_alias_only_ambiguous() {
        let (_d, db) = open();
        let conn = db.connect().unwrap();
        conn.insert_entity(&entity(
            "u1",
            "Quill Project",
            "g",
            "Entity",
            &["Q Project"],
        ))
        .unwrap();
        let out = recheck_inserts(&conn, "g", &[cand(0, "q project", "Entity")]).unwrap();
        match &out[0] {
            RebindOutcome::Rebind(row) => assert_eq!(row.uuid, "u1"),
            other => panic!("expected rebind, got {other:?}"),
        }
        conn.insert_entity(&entity("u2", "Quill Two", "g", "Entity", &["Q Project"]))
            .unwrap();
        let out = recheck_inserts(&conn, "g", &[cand(0, "Q Project", "Entity")]).unwrap();
        assert_eq!(out, vec![RebindOutcome::Ambiguous { alias_only: true }]);
    }

    #[test]
    fn merged_tombstone_without_survivor_is_not_a_holder() {
        let (_d, db) = open();
        let conn = db.connect().unwrap();
        let mut tomb = entity("u1", "Quill Project", "g", "Entity", &[]);
        tomb.labels.push("Merged".into());
        conn.insert_entity(&tomb).unwrap();
        let out = recheck_inserts(&conn, "g", &[cand(0, "Quill Project", "Entity")]).unwrap();
        assert_eq!(out, vec![RebindOutcome::None]);
    }

    #[test]
    fn only_some_of_several_candidates_match() {
        let (_d, db) = open();
        let conn = db.connect().unwrap();
        conn.insert_entity(&entity("u1", "Quill Project", "g", "Entity", &[]))
            .unwrap();
        let out = recheck_inserts(
            &conn,
            "g",
            &[
                cand(0, "Fresh Thing", "Entity"),
                cand(1, "Quill Project", "Entity"),
            ],
        )
        .unwrap();
        assert_eq!(out[0], RebindOutcome::None);
        assert!(matches!(out[1], RebindOutcome::Rebind(_)));
    }

    #[test]
    fn summary_write_only_for_verbatim_incoming() {
        let emb = vec![1.0f32; 4];
        // Empty stored summary: incoming is used verbatim, with its Phase A embedding.
        assert_eq!(
            rebind_summary_write("", "new fact", &emb),
            Some(("new fact".to_string(), emb.clone()))
        );
        // Incoming already contained: nothing to write.
        assert_eq!(
            rebind_summary_write("a new fact here", "new fact", &emb),
            None
        );
        // Both sides carry text: would need an LLM + embedder, so link only.
        assert_eq!(
            rebind_summary_write("old text", "different text", &emb),
            None
        );
        // No embedding available (zero-length): never write a summary without its vector.
        assert_eq!(rebind_summary_write("", "new fact", &[]), None);
    }

    /// Lock-time cost of the re-check for a ~40-entity chunk of all-new names (the worst case: no
    /// early exit, the alias index is loaded) against a graph with 2,000 entities, 500 of them
    /// alias-bearing. The re-check is the whole delta Phase C pays (ADR-1005). Run with
    /// `cargo test --release -p lcg-core --lib commit_rebind::tests::perf -- --ignored --nocapture`.
    #[test]
    #[ignore = "timing measurement, not a correctness test"]
    fn perf_recheck_forty_new_entities() {
        let (_d, db) = open();
        let conn = db.connect().unwrap();
        for i in 0..2000 {
            let aliases: Vec<String> = if i % 4 == 0 {
                vec![format!("alias {i}")]
            } else {
                vec![]
            };
            let alias_refs: Vec<&str> = aliases.iter().map(String::as_str).collect();
            conn.insert_entity(&entity(
                &format!("u{i}"),
                &format!("Existing {i}"),
                "g",
                "Entity",
                &alias_refs,
            ))
            .unwrap();
        }
        let names: Vec<String> = (0..40).map(|i| format!("Brand New {i}")).collect();
        let cands: Vec<InsertCandidate<'_>> = names
            .iter()
            .enumerate()
            .map(|(index, n)| cand(index, n, "Entity"))
            .collect();
        let median = |mut v: Vec<std::time::Duration>| {
            v.sort();
            v[v.len() / 2]
        };
        let mut batched = Vec::new();
        let mut per_name = Vec::new();
        for _ in 0..15 {
            let t = std::time::Instant::now();
            let out = recheck_inserts(&conn, "g", &cands).unwrap();
            batched.push(t.elapsed());
            assert!(out.iter().all(|o| *o == RebindOutcome::None));
            let t = std::time::Instant::now();
            for c in &cands {
                conn.get_entity_by_name_ci(c.name, "g", c.kind).unwrap();
            }
            per_name.push(t.elapsed());
        }
        eprintln!(
            "recheck_inserts (batched + alias index), 40 entities / 2000-entity graph: median {:?}; \
             40 single get_entity_by_name_ci probes: median {:?}",
            median(batched),
            median(per_name)
        );
    }
}
