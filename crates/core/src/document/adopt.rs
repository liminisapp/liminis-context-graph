//! Resuming a document ingest after a partial deadline (issue #998, ADR-0998).
//!
//! A `knowledge_process_document` call that hits its deadline leaves the units it already
//! extracted **pending**: written, stamped with a revision that never commits. The next call used
//! to ignore them and extract everything again. This module decides when such a pending unit may
//! be **adopted** instead — taken over by the new revision with no extractor call — which is the
//! case exactly when every input that shaped its extraction is unchanged:
//!
//! * the unit text and its chunk hash, compared directly against the stored `content` and
//!   `chunk_hash` columns;
//! * everything else, folded into one hash stored on the episode as `extraction_fingerprint`
//!   (see [`fingerprint`]): the rendered document context (title, source path, origin, heading
//!   path, document map, part, table header), the ontology in force, the extraction model, the
//!   embedding identity, the release, the episode attributes and — only when the client supplied
//!   one — the `reference_time`.
//!
//! A pending row with no stored fingerprint (written before #998, or by an extractor that cannot
//! name its model) is never adopted.

use std::collections::HashMap;

use crate::app_state::AppState;
use crate::ontology::{self, Ontology};
use crate::sha256_hex::sha256_hex;

/// Bumped when the fingerprint's composition changes, so rows written under the old composition
/// are never adopted under the new one.
const FINGERPRINT_FORMAT: &str = "adopt-v1";

/// One pending document unit episode of an earlier, abandoned attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingEpisode {
    pub uuid: String,
    pub content: String,
    pub chunk_hash: String,
    /// `None` on a row with no recorded fingerprint: never adopted, still reclaimed.
    pub fingerprint: Option<String>,
    /// When the earlier attempt wrote it (microseconds since the epoch): the "most recent attempt"
    /// ordering key, since an abandoned attempt has no `DocRevision` row.
    pub ingested_at_us: i64,
}

/// The inputs of a unit's fingerprint that the ingest knows before any graph state is consulted.
pub struct UnitInputs<'a> {
    /// The rendered `<DOCUMENT_CONTEXT>` block ([`super::context::render`]).
    pub context: &'a str,
    /// The request's `attributes` JSON string, stamped on every episode row.
    pub attributes: &'a str,
    /// The request's `reference_time` **only when the client supplied one**. A default ("now")
    /// differs on every call, so folding it in would make a retry that omits it never adopt.
    pub explicit_reference_time: Option<&'a str>,
}

fn push_field(buf: &mut Vec<u8>, field: &str) {
    buf.extend_from_slice(&(field.len() as u64).to_be_bytes());
    buf.extend_from_slice(field.as_bytes());
}

/// The fingerprint parts that do not depend on the graph's current state, as one hash. Combine
/// with [`finalize`] once the ontology and extractor in force are known.
pub fn base_fingerprint(inputs: &UnitInputs<'_>) -> String {
    let mut buf = Vec::new();
    push_field(&mut buf, FINGERPRINT_FORMAT);
    push_field(&mut buf, env!("CARGO_PKG_VERSION"));
    push_field(&mut buf, inputs.context);
    push_field(&mut buf, inputs.attributes);
    match inputs.explicit_reference_time {
        Some(t) => {
            push_field(&mut buf, "ref:explicit");
            push_field(&mut buf, t);
        }
        None => push_field(&mut buf, "ref:default"),
    }
    sha256_hex(&buf)
}

/// Completes `base` with the ontology in force and the extraction and embedding identities of
/// `state`. `None` when the extractor cannot name its model: such a unit is never adoptable.
pub fn finalize(state: &AppState, base: &str, ontology: Option<&Ontology>) -> Option<String> {
    let identity = state.extractor.extraction_identity()?;
    Some(finalize_with(
        base,
        &ontology::content_hash(ontology),
        &identity,
        &state.embedding_model,
        state.embedder.dim() as i64,
        &state.embedder.instructions().document_prefix,
    ))
}

/// [`finalize`] with every input explicit (the pure core, unit-tested).
pub fn finalize_with(
    base: &str,
    ontology_hash: &str,
    extraction_identity: &str,
    embedding_model: &str,
    embedding_dim: i64,
    embedding_doc_prefix: &str,
) -> String {
    let mut buf = Vec::new();
    push_field(&mut buf, base);
    push_field(&mut buf, ontology_hash);
    push_field(&mut buf, extraction_identity);
    push_field(&mut buf, embedding_model);
    push_field(&mut buf, &embedding_dim.to_string());
    push_field(&mut buf, embedding_doc_prefix);
    sha256_hex(&buf)
}

type PoolKey = (String, String, String);

/// The adoptable pending units of one document, taken at most once each.
#[derive(Debug, Default)]
pub struct PendingPool {
    /// `(chunk_hash, content, fingerprint)` → candidates ordered oldest first, so `pop()` yields
    /// the most recent attempt's.
    by_key: HashMap<PoolKey, Vec<PendingEpisode>>,
    /// Every pending uuid seen, adoptable or not: the superset the reclaim set is drawn from.
    all: Vec<String>,
}

impl PendingPool {
    pub fn new(rows: Vec<PendingEpisode>) -> Self {
        let mut all: Vec<String> = rows.iter().map(|r| r.uuid.clone()).collect();
        all.sort();
        let mut by_key: HashMap<PoolKey, Vec<PendingEpisode>> = HashMap::new();
        for row in rows {
            let Some(fp) = row.fingerprint.clone() else {
                continue;
            };
            by_key
                .entry((row.chunk_hash.clone(), row.content.clone(), fp))
                .or_default()
                .push(row);
        }
        for candidates in by_key.values_mut() {
            candidates.sort_by(|a, b| {
                a.ingested_at_us
                    .cmp(&b.ingested_at_us)
                    .then_with(|| a.uuid.cmp(&b.uuid))
            });
        }
        Self { by_key, all }
    }

    /// Takes the most recent candidate matching the unit, or `None`. A taken candidate is gone,
    /// so no episode is adopted by two units; identical units each consume a distinct one.
    pub fn take(
        &mut self,
        chunk_hash: &str,
        content: &str,
        fingerprint: &str,
    ) -> Option<PendingEpisode> {
        let key = (
            chunk_hash.to_string(),
            content.to_string(),
            fingerprint.to_string(),
        );
        self.by_key.get_mut(&key)?.pop()
    }

    /// Every pending uuid the pool was built from, sorted.
    pub fn all_uuids(&self) -> &[String] {
        &self.all
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(uuid: &str, content: &str, fp: Option<&str>, at: i64) -> PendingEpisode {
        PendingEpisode {
            uuid: uuid.into(),
            content: content.into(),
            chunk_hash: "h".into(),
            fingerprint: fp.map(str::to_string),
            ingested_at_us: at,
        }
    }

    fn base(context: &str, attrs: &str, reference: Option<&str>) -> String {
        base_fingerprint(&UnitInputs {
            context,
            attributes: attrs,
            explicit_reference_time: reference,
        })
    }

    fn full(base: &str, onto: &str, model: &str) -> String {
        finalize_with(base, onto, model, "bge", 768, "")
    }

    #[test]
    fn fingerprint_is_stable_and_sensitive_to_every_input() {
        let b = base("ctx", "{}", None);
        let f = full(&b, "none", "anthropic:haiku");
        assert_eq!(f, full(&base("ctx", "{}", None), "none", "anthropic:haiku"));
        assert_ne!(
            f,
            full(&base("ctx2", "{}", None), "none", "anthropic:haiku")
        );
        assert_ne!(
            f,
            full(&base("ctx", "{\"a\":1}", None), "none", "anthropic:haiku")
        );
        assert_ne!(
            f,
            full(
                &base("ctx", "{}", Some("2026-01-01T00:00:00Z")),
                "none",
                "anthropic:haiku"
            )
        );
        assert_ne!(f, full(&b, "abc", "anthropic:haiku"));
        assert_ne!(f, full(&b, "none", "anthropic:sonnet"));
        assert_ne!(
            f,
            finalize_with(&b, "none", "anthropic:haiku", "other", 768, "")
        );
        assert_ne!(
            f,
            finalize_with(&b, "none", "anthropic:haiku", "bge", 384, "")
        );
        assert_ne!(
            f,
            finalize_with(&b, "none", "anthropic:haiku", "bge", 768, "doc: ")
        );
    }

    #[test]
    fn fields_are_length_prefixed_so_concatenations_do_not_collide() {
        assert_ne!(base("ab", "c", None), base("a", "bc", None));
    }

    #[test]
    fn explicit_reference_times_differ_but_defaults_agree() {
        assert_ne!(
            base("c", "{}", Some("2026-01-01T00:00:00Z")),
            base("c", "{}", Some("2026-01-02T00:00:00Z"))
        );
        assert_eq!(base("c", "{}", None), base("c", "{}", None));
    }

    #[test]
    fn pool_matches_on_hash_text_and_fingerprint() {
        let mut pool = PendingPool::new(vec![ep("a", "text", Some("fp"), 1)]);
        assert!(pool.take("other", "text", "fp").is_none());
        assert!(pool.take("h", "edited", "fp").is_none());
        assert!(pool.take("h", "text", "fp2").is_none());
        assert_eq!(pool.take("h", "text", "fp").unwrap().uuid, "a");
    }

    #[test]
    fn pool_never_adopts_a_row_without_a_fingerprint_but_still_lists_it() {
        let mut pool = PendingPool::new(vec![
            ep("old", "text", None, 5),
            ep("new", "x", Some("fp"), 6),
        ]);
        assert!(pool.take("h", "text", "").is_none());
        assert!(pool.take("h", "text", "fp").is_none());
        assert_eq!(pool.all_uuids(), ["new".to_string(), "old".to_string()]);
    }

    #[test]
    fn pool_takes_the_most_recent_attempt_first_and_each_candidate_once() {
        let mut pool = PendingPool::new(vec![
            ep("b", "t", Some("fp"), 20),
            ep("a", "t", Some("fp"), 10),
            ep("c", "t", Some("fp"), 30),
        ]);
        assert_eq!(pool.take("h", "t", "fp").unwrap().uuid, "c");
        assert_eq!(pool.take("h", "t", "fp").unwrap().uuid, "b");
        assert_eq!(pool.take("h", "t", "fp").unwrap().uuid, "a");
        assert!(pool.take("h", "t", "fp").is_none());
    }

    #[test]
    fn pool_breaks_timestamp_ties_by_uuid_deterministically() {
        let rows = vec![ep("a", "t", Some("fp"), 7), ep("b", "t", Some("fp"), 7)];
        let mut forward = PendingPool::new(rows.clone());
        let mut reversed = PendingPool::new(rows.into_iter().rev().collect());
        assert_eq!(forward.take("h", "t", "fp").unwrap().uuid, "b");
        assert_eq!(reversed.take("h", "t", "fp").unwrap().uuid, "b");
    }
}
