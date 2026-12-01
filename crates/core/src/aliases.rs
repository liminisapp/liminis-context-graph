//! Entity alias normalisation (#959, ADR-0959).
//!
//! An alias is an alternative name an entity answers to: recorded by
//! `knowledge_merge_entities` / `same_as` (the merged-away name) or supplied by the host via
//! `knowledge_assert_entity`. A short-name merge (#958) records none (#972). These two pure
//! functions are the single rule every writer and the resolver share, so a stored alias and a
//! lookup key can never disagree.

/// The comparison key for an alias or a name: trimmed, internal whitespace collapsed to single
/// spaces, Unicode-lowercased. Deliberately does *not* strip control characters, matching
/// `compute_lookup_key`'s treatment of primary names. Empty for a blank string.
pub fn alias_key(s: &str) -> String {
    s.split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The union of `existing` and `incoming` aliases for an entity called `own_name`.
///
/// Blank aliases and any alias whose key equals the entity's own name key are dropped; the rest
/// are de-duplicated by [`alias_key`]. Order is preserved (existing first, then incoming) and the
/// first-seen spelling wins; kept aliases are trimmed with internal whitespace collapsed.
pub fn union_aliases<S: AsRef<str>>(
    existing: &[String],
    incoming: &[S],
    own_name: &str,
) -> Vec<String> {
    let own = alias_key(own_name);
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut out: Vec<String> = Vec::new();
    let candidates = existing
        .iter()
        .map(String::as_str)
        .chain(incoming.iter().map(AsRef::as_ref));
    for a in candidates {
        let key = alias_key(a);
        if key.is_empty() || key == own || !seen.insert(key) {
            continue;
        }
        out.push(a.split_whitespace().collect::<Vec<_>>().join(" "));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_trims_collapses_and_lowercases() {
        assert_eq!(alias_key("  DaNa \t Whitfield "), "dana whitfield");
        assert_eq!(alias_key("   "), "");
        assert_eq!(alias_key("ÉLISE"), "élise");
    }

    #[test]
    fn union_drops_blank_and_own_name() {
        let out = union_aliases(
            &[],
            &["", "  ", "dana whitfield", " DANA  WHITFIELD ", "Dana"],
            "Dana Whitfield",
        );
        assert_eq!(out, vec!["Dana".to_string()]);
    }

    #[test]
    fn union_dedups_keeping_first_seen_spelling() {
        let existing = vec!["Dana".to_string()];
        let out = union_aliases(
            &existing,
            &["DANA", "D.  Whitfield", "d. whitfield"],
            "Dana Whitfield",
        );
        assert_eq!(out, vec!["Dana".to_string(), "D. Whitfield".to_string()]);
    }

    #[test]
    fn union_is_idempotent_and_order_preserving() {
        let first = union_aliases(&[], &["b", "a"], "x");
        let again = union_aliases(&first, &["A", "b"], "x");
        assert_eq!(first, again);
        assert_eq!(first, vec!["b".to_string(), "a".to_string()]);
    }

    #[test]
    fn union_dedups_within_existing() {
        let existing = vec!["Dana".to_string(), "dana".to_string()];
        let out = union_aliases::<&str>(&existing, &[], "Other");
        assert_eq!(out, vec!["Dana".to_string()]);
    }
}
