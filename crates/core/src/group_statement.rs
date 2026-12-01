//! Group-statement clique detection (#957, ADR-0957).
//!
//! In ontology mode a statement about a group of people ("A, B, C and D
//! discussed X") is sometimes extracted as every pairwise person↔person edge,
//! all carrying the same fact text: n(n-1)/2 edges per sentence. This module is
//! the pure (no DB) detector shared by the commit path (`episode.rs`) and the
//! `lcg-eval graph-integrity` metric, so the two cannot drift.
//!
//! Detection is type-agnostic: it looks only at endpoint identity, relation and fact text, never at
//! entity type. The prompt rule and the motivating example are about people, but any three entities
//! (say three services) sharing one relation and one fact text, each also with an outside edge,
//! form a collapsible clique. ADR-0957 records this as an accepted trade-off.
//!
//! A **group clique** is a set of edges that share one relation type and one
//! normalised fact text and whose endpoints, taken as unordered pairs, cover
//! every pair of a set of at least [`MIN_PARTICIPANTS`] participants.

use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Minimum number of participants (and therefore edges) in a group clique.
pub const MIN_PARTICIPANTS: usize = 3;

/// Buckets with more distinct endpoints than this are skipped: clique search is
/// exponential in the worst case and a single episode never legitimately
/// produces a group statement over this many people.
pub const MAX_BUCKET_VERTICES: usize = 64;

/// Normalise a fact text for clique grouping: trim, case-fold, collapse
/// whitespace runs to a single space.
pub fn normalize_fact(fact: &str) -> String {
    fact.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// One resolved, non-self-loop edge of an episode.
#[derive(Debug, Clone)]
pub struct GroupEdge {
    /// Caller-defined index, echoed in [`GroupVerdicts`].
    pub idx: usize,
    pub a: String,
    pub b: String,
    pub relation: Option<String>,
    pub fact: String,
}

/// What to do with one edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupVerdict {
    /// Not part of a group clique: store unchanged.
    Keep,
    /// Group clique whose every participant has an outside-entity edge: drop.
    Collapse,
    /// Group clique without a full fallback: store with `group_statement=true`.
    Flag,
}

/// Per-edge verdicts keyed by [`GroupEdge::idx`]; absent means [`GroupVerdict::Keep`].
#[derive(Debug, Default, Clone)]
pub struct GroupVerdicts {
    map: HashMap<usize, GroupVerdict>,
}

impl GroupVerdicts {
    pub fn get(&self, idx: usize) -> GroupVerdict {
        self.map.get(&idx).copied().unwrap_or(GroupVerdict::Keep)
    }
}

fn pair_key<'a>(a: &'a str, b: &'a str) -> (&'a str, &'a str) {
    if a <= b {
        (a, b)
    } else {
        (b, a)
    }
}

/// Find the group cliques among `edges`, returning for each the edge indices
/// and participant set. Deterministic: largest clique first, ties broken by the
/// lexicographically smallest sorted participant list. Cliques claimed from one
/// bucket never share an unordered pair.
pub fn find_cliques(edges: &[GroupEdge]) -> Vec<(Vec<usize>, BTreeSet<String>)> {
    // Bucket by (relation, normalised fact). BTreeMap keeps iteration stable.
    let mut buckets: BTreeMap<(Option<&str>, String), Vec<&GroupEdge>> = BTreeMap::new();
    for e in edges {
        if e.a == e.b {
            continue;
        }
        buckets
            .entry((e.relation.as_deref(), normalize_fact(&e.fact)))
            .or_default()
            .push(e);
    }

    let mut out = Vec::new();
    for bucket in buckets.values() {
        if bucket.len() < MIN_PARTICIPANTS {
            continue;
        }
        // Adjacency over unordered pairs.
        let mut adj: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        let mut pair_edges: BTreeMap<(&str, &str), Vec<usize>> = BTreeMap::new();
        for e in bucket {
            adj.entry(e.a.as_str()).or_default().insert(e.b.as_str());
            adj.entry(e.b.as_str()).or_default().insert(e.a.as_str());
            pair_edges
                .entry(pair_key(&e.a, &e.b))
                .or_default()
                .push(e.idx);
        }
        if adj.len() > MAX_BUCKET_VERTICES || pair_edges.len() < MIN_PARTICIPANTS {
            continue;
        }

        loop {
            let best = largest_clique(&adj);
            if best.len() < MIN_PARTICIPANTS {
                break;
            }
            let mut idxs = Vec::new();
            for (i, x) in best.iter().enumerate() {
                for y in best.iter().skip(i + 1) {
                    if let Some(v) = pair_edges.get(&pair_key(x, y)) {
                        idxs.extend(v.iter().copied());
                    }
                    if let Some(s) = adj.get_mut(x) {
                        s.remove(y);
                    }
                    if let Some(s) = adj.get_mut(y) {
                        s.remove(x);
                    }
                }
            }
            idxs.sort_unstable();
            out.push((idxs, best.iter().map(|s| s.to_string()).collect()));
        }
    }
    out
}

/// Largest clique (Bron–Kerbosch with pivoting); ties → smallest sorted list.
fn largest_clique<'a>(adj: &BTreeMap<&'a str, BTreeSet<&'a str>>) -> Vec<&'a str> {
    fn bk<'a>(
        adj: &BTreeMap<&'a str, BTreeSet<&'a str>>,
        r: &mut Vec<&'a str>,
        p: BTreeSet<&'a str>,
        x: BTreeSet<&'a str>,
        best: &mut Vec<&'a str>,
    ) {
        if p.is_empty() && x.is_empty() {
            if r.len() > best.len() || (r.len() == best.len() && *r < *best) {
                *best = r.clone();
            }
            return;
        }
        // Upper-bound prune: cannot beat the current best.
        if r.len() + p.len() < best.len() {
            return;
        }
        let pivot = p
            .iter()
            .chain(x.iter())
            .max_by_key(|u| adj.get(*u).map(|n| n.intersection(&p).count()).unwrap_or(0))
            .copied();
        let empty = BTreeSet::new();
        let pivot_n = pivot.and_then(|u| adj.get(u)).unwrap_or(&empty);
        let candidates: Vec<&str> = p.difference(pivot_n).copied().collect();
        let mut p = p;
        let mut x = x;
        for v in candidates {
            let nv = adj.get(v).unwrap_or(&empty);
            r.push(v);
            bk(
                adj,
                r,
                p.intersection(nv).copied().collect(),
                x.intersection(nv).copied().collect(),
                best,
            );
            r.pop();
            p.remove(v);
            x.insert(v);
        }
    }
    let mut best = Vec::new();
    let p: BTreeSet<&str> = adj
        .iter()
        .filter(|(_, n)| !n.is_empty())
        .map(|(k, _)| *k)
        .collect();
    bk(adj, &mut Vec::new(), p, BTreeSet::new(), &mut best);
    best.sort_unstable();
    best
}

/// Classify every edge: detect cliques, then collapse those whose every
/// participant has a fallback edge (any non-clique edge, any relation or
/// direction, to an entity outside the participant set) and flag the rest.
pub fn detect(edges: &[GroupEdge]) -> GroupVerdicts {
    let cliques = find_cliques(edges);
    let mut verdicts = GroupVerdicts::default();
    if cliques.is_empty() {
        return verdicts;
    }
    let in_clique: BTreeSet<usize> = cliques
        .iter()
        .flat_map(|(idxs, _)| idxs.iter().copied())
        .collect();
    for (idxs, participants) in &cliques {
        let covered = participants.iter().all(|p| {
            edges.iter().any(|e| {
                if e.a == e.b || in_clique.contains(&e.idx) {
                    return false;
                }
                let (me, other) = if &e.a == p {
                    (true, &e.b)
                } else if &e.b == p {
                    (true, &e.a)
                } else {
                    (false, &e.a)
                };
                me && !participants.contains(other)
            })
        });
        let v = if covered {
            GroupVerdict::Collapse
        } else {
            GroupVerdict::Flag
        };
        for i in idxs {
            verdicts.map.insert(*i, v);
        }
    }
    verdicts
}

/// Number of edges that belong to a group clique (the `lcg-eval` metric: what
/// is stored, so no fallback test).
pub fn clique_edge_count(edges: &[GroupEdge]) -> usize {
    find_cliques(edges).iter().map(|(idxs, _)| idxs.len()).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(idx: usize, a: &str, b: &str, rel: &str, fact: &str) -> GroupEdge {
        GroupEdge {
            idx,
            a: a.into(),
            b: b.into(),
            relation: Some(rel.into()),
            fact: fact.into(),
        }
    }

    fn clique4(rel: &str, fact: &str, start: usize) -> Vec<GroupEdge> {
        let names = ["a", "b", "c", "d"];
        let mut v = Vec::new();
        let mut i = start;
        for x in 0..4 {
            for y in (x + 1)..4 {
                v.push(e(i, names[x], names[y], rel, fact));
                i += 1;
            }
        }
        v
    }

    #[test]
    fn normalize_trims_folds_and_collapses() {
        assert_eq!(normalize_fact("  Hello \t World\n "), "hello world");
    }

    #[test]
    fn four_clique_with_fallback_collapses() {
        let mut edges = clique4("DISCUSSED", "They discussed X", 0);
        for (i, p) in ["a", "b", "c", "d"].iter().enumerate() {
            edges.push(e(
                10 + i,
                p,
                "topic",
                "DISCUSSED",
                &format!("{p} discussed X"),
            ));
        }
        let v = detect(&edges);
        for i in 0..6 {
            assert_eq!(v.get(i), GroupVerdict::Collapse);
        }
        for i in 10..14 {
            assert_eq!(v.get(i), GroupVerdict::Keep);
        }
    }

    #[test]
    fn four_clique_without_fallback_is_flagged() {
        let edges = clique4("DISCUSSED", "They discussed X", 0);
        let v = detect(&edges);
        for i in 0..6 {
            assert_eq!(v.get(i), GroupVerdict::Flag);
        }
    }

    // A topic edge that reuses the clique's fact text joins the bucket: the topic becomes a fifth
    // participant of a K5 with no outside edge, so the whole set is flagged, never dropped
    // (ADR-0957 Consequences).
    #[test]
    fn topic_edge_sharing_the_clique_fact_makes_the_topic_a_participant() {
        let mut edges = clique4("DISCUSSED", "They discussed the budget", 0);
        for (i, p) in ["a", "b", "c", "d"].iter().enumerate() {
            edges.push(e(
                10 + i,
                p,
                "topic",
                "DISCUSSED",
                "They discussed the budget",
            ));
        }
        let v = detect(&edges);
        for i in (0..6).chain(10..14) {
            assert_eq!(v.get(i), GroupVerdict::Flag, "edge {i}");
        }
    }

    #[test]
    fn partial_fallback_is_flagged() {
        let mut edges = clique4("DISCUSSED", "f", 0);
        for (i, p) in ["a", "b", "c"].iter().enumerate() {
            edges.push(e(10 + i, p, "topic", "DISCUSSED", "x"));
        }
        let v = detect(&edges);
        assert_eq!(v.get(0), GroupVerdict::Flag);
    }

    #[test]
    fn fallback_to_another_participant_does_not_count() {
        // Edges between participants (different fact) are not outside entities.
        let mut edges = clique4("DISCUSSED", "f", 0);
        edges.push(e(10, "a", "b", "REPORTS_TO", "a reports to b"));
        let v = detect(&edges);
        assert_eq!(v.get(0), GroupVerdict::Flag);
        assert_eq!(v.get(10), GroupVerdict::Keep);
    }

    #[test]
    fn triangle_qualifies() {
        let edges = vec![
            e(0, "a", "b", "R", "f"),
            e(1, "b", "c", "R", "f"),
            e(2, "a", "c", "R", "f"),
        ];
        let v = detect(&edges);
        assert_eq!(v.get(0), GroupVerdict::Flag);
        assert_eq!(v.get(1), GroupVerdict::Flag);
        assert_eq!(v.get(2), GroupVerdict::Flag);
    }

    #[test]
    fn two_person_pair_left_alone() {
        let edges = vec![e(0, "a", "b", "R", "f"), e(1, "b", "a", "R", "f")];
        assert!(find_cliques(&edges).is_empty());
        assert_eq!(detect(&edges).get(0), GroupVerdict::Keep);
    }

    #[test]
    fn three_edge_path_left_alone() {
        let edges = vec![
            e(0, "a", "b", "R", "f"),
            e(1, "b", "c", "R", "f"),
            e(2, "c", "d", "R", "f"),
        ];
        assert!(find_cliques(&edges).is_empty());
    }

    #[test]
    fn opposite_directions_are_one_pair_and_all_members() {
        let edges = vec![
            e(0, "a", "b", "R", "f"),
            e(1, "b", "a", "R", "f"),
            e(2, "b", "c", "R", "f"),
            e(3, "c", "a", "R", "f"),
        ];
        let v = detect(&edges);
        for i in 0..4 {
            assert_eq!(v.get(i), GroupVerdict::Flag);
        }
    }

    #[test]
    fn different_relation_or_fact_never_merge() {
        let edges = vec![
            e(0, "a", "b", "R1", "f"),
            e(1, "b", "c", "R2", "f"),
            e(2, "a", "c", "R1", "g"),
        ];
        assert!(find_cliques(&edges).is_empty());
    }

    #[test]
    fn case_and_whitespace_variants_group() {
        let edges = vec![
            e(0, "a", "b", "R", "They  met"),
            e(1, "b", "c", "R", " they met "),
            e(2, "a", "c", "R", "THEY MET"),
        ];
        assert_eq!(find_cliques(&edges).len(), 1);
    }

    #[test]
    fn complete_graph_plus_extras_only_clique_edges_affected() {
        let mut edges = clique4("R", "f", 0);
        edges.push(e(10, "d", "e", "R", "f")); // extra, same bucket, not in clique
        let v = detect(&edges);
        assert_eq!(v.get(0), GroupVerdict::Flag);
        assert_eq!(v.get(10), GroupVerdict::Keep);
    }

    #[test]
    fn two_cliques_in_one_bucket_are_independent() {
        let mut edges = vec![
            e(0, "a", "b", "R", "f"),
            e(1, "b", "c", "R", "f"),
            e(2, "a", "c", "R", "f"),
            e(3, "x", "y", "R", "f"),
            e(4, "y", "z", "R", "f"),
            e(5, "x", "z", "R", "f"),
        ];
        // Only the a/b/c triangle has a fallback for every member.
        edges.push(e(6, "a", "t", "O", "1"));
        edges.push(e(7, "b", "t", "O", "2"));
        edges.push(e(8, "c", "t", "O", "3"));
        let v = detect(&edges);
        for i in 0..3 {
            assert_eq!(v.get(i), GroupVerdict::Collapse);
        }
        for i in 3..6 {
            assert_eq!(v.get(i), GroupVerdict::Flag);
        }
    }

    #[test]
    fn overlapping_cliques_do_not_justify_each_other() {
        // Two triangles sharing vertex b under different facts: each one's
        // edges are clique members, so they are not fallbacks for the other.
        let edges = vec![
            e(0, "a", "b", "R", "f"),
            e(1, "b", "c", "R", "f"),
            e(2, "a", "c", "R", "f"),
            e(3, "b", "d", "R", "g"),
            e(4, "d", "e", "R", "g"),
            e(5, "b", "e", "R", "g"),
        ];
        let v = detect(&edges);
        for i in 0..6 {
            assert_eq!(v.get(i), GroupVerdict::Flag);
        }
    }

    #[test]
    fn self_loops_ignored() {
        let edges = vec![
            e(0, "a", "a", "R", "f"),
            e(1, "a", "b", "R", "f"),
            e(2, "b", "b", "R", "f"),
        ];
        assert!(find_cliques(&edges).is_empty());
    }

    #[test]
    fn none_relation_is_its_own_bucket() {
        let mk = |i, a: &str, b: &str| GroupEdge {
            idx: i,
            a: a.into(),
            b: b.into(),
            relation: None,
            fact: "f".into(),
        };
        let edges = vec![mk(0, "a", "b"), mk(1, "b", "c"), mk(2, "a", "c")];
        assert_eq!(clique_edge_count(&edges), 3);
    }

    #[test]
    fn clique_edge_count_counts_members() {
        assert_eq!(clique_edge_count(&clique4("R", "f", 0)), 6);
    }
}
