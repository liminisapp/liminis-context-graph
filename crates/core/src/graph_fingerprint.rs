//! A graph fingerprint for equivalence checks (issue #1006, ADR-1006).
//!
//! Two graphs built from the same input in a different way — serially or through the ordered
//! batch method at N = 4 — are *equal* when they hold the same entities (name, kind, aliases,
//! summary), the same edges (source name, relation, target name, fact) and the same episodes
//! (name, content, document attribution, supersession state). Uuids and every timestamp are left
//! out on purpose: they differ between runs of the same input.
//!
//! A [`GraphSnapshot`] is built from the JSON the three read methods return
//! (`knowledge_get_nodes_by_group`, `knowledge_get_edges_by_group`, `knowledge_get_episodes`), so
//! the same code serves in-process tests (via `handlers::dispatch`) and the eval over the socket.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct EntityFp {
    pub name: String,
    pub kind: String,
    pub aliases: Vec<String>,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct EdgeFp {
    pub source: String,
    pub relation: String,
    pub target: String,
    pub fact: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct EpisodeFp {
    pub name: String,
    pub content: String,
    pub source_description: String,
    pub doc_id: String,
    pub origin: String,
    pub superseded: bool,
    pub supersession_reason: String,
    pub byte_start: i64,
    pub byte_end: i64,
}

/// The comparable content of a graph, each list sorted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphSnapshot {
    pub entities: Vec<EntityFp>,
    pub edges: Vec<EdgeFp>,
    pub episodes: Vec<EpisodeFp>,
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

/// Document-mode chunk names are minted as `<doc_id>::<12 hex>` per ingest (`mint_name`), so they
/// differ between two runs of the same input exactly like a uuid does: blank the suffix.
fn blank_minted(text: &str, doc_id: &str) -> String {
    if doc_id.is_empty() {
        return text.to_string();
    }
    let prefix = format!("{doc_id}::");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find(&prefix) {
        out.push_str(&rest[..i + prefix.len()]);
        let after = &rest[i + prefix.len()..];
        let hex = after.chars().take_while(|c| c.is_ascii_hexdigit()).count();
        if hex == 12 {
            out.push_str("<minted>");
            rest = &after[hex..];
        } else {
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn list<'a>(v: &'a Value, key: &str) -> Result<&'a Vec<Value>, String> {
    v.get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("read result has no `{key}` array"))
}

impl GraphSnapshot {
    /// Builds a snapshot from the results of `knowledge_get_nodes_by_group`,
    /// `knowledge_get_edges_by_group` and `knowledge_get_episodes` (each the JSON-RPC `result`).
    pub fn from_reads(nodes: &Value, edges: &Value, episodes: &Value) -> Result<Self, String> {
        let mut names: HashMap<String, String> = HashMap::new();
        let mut entities = Vec::new();
        for n in list(nodes, "nodes")? {
            names.insert(s(n, "uuid"), s(n, "name"));
            let mut aliases: Vec<String> = n
                .get("aliases")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            aliases.sort();
            entities.push(EntityFp {
                name: s(n, "name"),
                kind: s(n, "kind"),
                aliases,
                summary: s(n, "summary"),
            });
        }
        let mut out_edges = Vec::new();
        for e in list(edges, "edges")? {
            let name_of = |k: &str| {
                let id = s(e, k);
                names.get(&id).cloned().unwrap_or(id)
            };
            let relation = {
                let r = s(e, "relation_type");
                if r.is_empty() {
                    s(e, "name")
                } else {
                    r
                }
            };
            out_edges.push(EdgeFp {
                source: name_of("source_node_uuid"),
                relation,
                target: name_of("target_node_uuid"),
                fact: s(e, "fact"),
            });
        }
        let mut out_eps = Vec::new();
        for e in list(episodes, "episodes")? {
            let doc_id = s(e, "doc_id");
            out_eps.push(EpisodeFp {
                name: blank_minted(&s(e, "name"), &doc_id),
                content: s(e, "content"),
                source_description: blank_minted(&s(e, "source_description"), &doc_id),
                doc_id,
                origin: s(e, "origin"),
                superseded: e
                    .get("superseded_at")
                    .is_some_and(|v| !v.is_null() && v.as_str() != Some("")),
                supersession_reason: s(e, "supersession_reason"),
                byte_start: e.get("byte_start").and_then(Value::as_i64).unwrap_or(-1),
                byte_end: e.get("byte_end").and_then(Value::as_i64).unwrap_or(-1),
            });
        }
        entities.sort();
        out_edges.sort();
        out_eps.sort();
        Ok(GraphSnapshot {
            entities,
            edges: out_edges,
            episodes: out_eps,
        })
    }

    /// SHA-256 over the canonical (sorted) JSON of the snapshot.
    pub fn fingerprint(&self) -> String {
        crate::sha256_hex::sha256_hex(
            serde_json::to_string(self)
                .expect("snapshot serializes")
                .as_bytes(),
        )
    }

    /// `None` when the snapshots are equal, else a description of the first difference in each
    /// list (naming the item), for a test failure message or the eval's report.
    pub fn diff(&self, other: &GraphSnapshot) -> Option<String> {
        fn first<T: PartialEq + std::fmt::Debug>(what: &str, a: &[T], b: &[T]) -> Option<String> {
            if a == b {
                return None;
            }
            let i = a
                .iter()
                .zip(b)
                .position(|(x, y)| x != y)
                .unwrap_or(a.len().min(b.len()));
            Some(format!(
                "{what}: {} vs {} items; first difference at #{i}: {:?} vs {:?}",
                a.len(),
                b.len(),
                a.get(i),
                b.get(i)
            ))
        }
        let parts: Vec<String> = [
            first("entities", &self.entities, &other.entities),
            first("edges", &self.edges, &other.edges),
            first("episodes", &self.episodes, &other.episodes),
        ]
        .into_iter()
        .flatten()
        .collect();
        (!parts.is_empty()).then(|| parts.join("\n"))
    }

    /// Entity count, edge count and the number of entities sharing an exact (name, kind) with
    /// another — the live check's duplicate figure.
    pub fn summary_counts(&self) -> (usize, usize, usize) {
        let mut seen: HashMap<(&str, &str), usize> = HashMap::new();
        for e in &self.entities {
            *seen.entry((e.name.as_str(), e.kind.as_str())).or_default() += 1;
        }
        let dups = seen.values().filter(|&&c| c > 1).map(|&c| c - 1).sum();
        (self.entities.len(), self.edges.len(), dups)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn reads(fact: &str, uuid_a: &str) -> GraphSnapshot {
        GraphSnapshot::from_reads(
            &json!({"nodes": [
                {"uuid": uuid_a, "name": "Dana", "kind": "Person", "aliases": ["D", "Dee"], "summary": "s", "ingested_at": "t1"},
                {"uuid": "u2", "name": "Acme", "kind": "Organization", "aliases": [], "summary": ""},
            ]}),
            &json!({"edges": [
                {"source_node_uuid": uuid_a, "target_node_uuid": "u2", "relation_type": "WORKS_AT", "fact": fact, "ingested_at": "t1"},
            ]}),
            &json!({"episodes": [
                {"name": "n#0", "content": "c", "uuid": "e1", "superseded_at": null},
            ]}),
        )
        .unwrap()
    }

    #[test]
    fn uuids_and_timestamps_do_not_matter() {
        let a = reads("Dana works at Acme", "u1");
        let b = reads("Dana works at Acme", "zzz");
        assert_eq!(a, b);
        assert_eq!(a.fingerprint(), b.fingerprint());
        assert!(a.diff(&b).is_none());
        assert_eq!(a.summary_counts(), (2, 1, 0));
    }

    #[test]
    fn a_different_fact_is_named_in_the_diff() {
        let a = reads("Dana works at Acme", "u1");
        let b = reads("Dana left Acme", "u1");
        assert_ne!(a.fingerprint(), b.fingerprint());
        let d = a.diff(&b).unwrap();
        assert!(d.contains("edges") && d.contains("Dana left Acme"), "{d}");
    }

    #[test]
    fn minted_document_chunk_names_are_blanked() {
        assert_eq!(
            blank_minted("doc-1::2529681bf028", "doc-1"),
            "doc-1::<minted>"
        );
        assert_eq!(
            blank_minted("notes/doc.md:doc-1::0b50063ea37d", "doc-1"),
            "notes/doc.md:doc-1::<minted>"
        );
        // not a minted suffix: left alone
        assert_eq!(blank_minted("doc-1::short", "doc-1"), "doc-1::short");
        assert_eq!(blank_minted("note-0#0", ""), "note-0#0");
    }

    #[test]
    fn exact_name_duplicates_are_counted() {
        let snap = GraphSnapshot::from_reads(
            &json!({"nodes": [
                {"uuid": "1", "name": "Dana", "kind": "Person"},
                {"uuid": "2", "name": "Dana", "kind": "Person"},
            ]}),
            &json!({"edges": []}),
            &json!({"episodes": []}),
        )
        .unwrap();
        assert_eq!(snap.summary_counts(), (2, 0, 1));
    }
}
