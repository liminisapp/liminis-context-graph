//! Short-name resolution planning (#958, ADR-0958).
//!
//! Within one episode, a person named in full once and by first name afterwards is extracted as
//! two entities ("Dana Whitfield" and "Dana"). Nothing downstream ties them together — the names embed
//! too far apart to become dedup candidates. This module holds the **pure** matching rule: given
//! the entities extracted from one episode it decides which short names resolve to which longer
//! name, and which are left alone because the choice is ambiguous.
//!
//! The rule is deliberately conservative — a wrong merge corrupts the graph, a missed one is the
//! status quo:
//!
//! * names compare case-insensitively after trimming and collapsing whitespace;
//! * whole tokens only (`"Dana"` matches `"Dana W."`; `"Da"` does not; `"Dana W."` does not match
//!   `"Dana Walsh"`), and the short name must have strictly fewer tokens;
//! * the pair must share the same type, and the short name's type must have opted in;
//! * exactly one *distinct* longer name qualifies, otherwise the short name is ambiguous;
//! * every pair is evaluated against the original list, so the result never depends on the
//!   order the model emitted the entities in.
//!
//! The planner knows nothing about edges, summaries or the database; `episode.rs` applies the
//! plan. It is kept standalone so part B of #952 (entity aliases) can reuse the token matching.

/// Lowercased, whitespace-collapsed tokens of `name`. Punctuation stays attached to its token
/// (`"A."` and `"A"` are different tokens). Empty for a blank name.
pub fn name_tokens(name: &str) -> Vec<String> {
    name.split_whitespace().map(str::to_lowercase).collect()
}

/// The comparison key for a name: its tokens joined by single spaces.
pub fn normalize_mention(name: &str) -> String {
    name_tokens(name).join(" ")
}

/// True when `short` is a strict whole-token prefix of `long`: strictly fewer tokens, and every
/// token equal. Both are token lists from [`name_tokens`].
pub fn is_whole_token_prefix(short: &[String], long: &[String]) -> bool {
    !short.is_empty() && short.len() < long.len() && long[..short.len()] == *short
}

/// What to do with an episode's entities. Indices refer to the input slice.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ShortNamePlan {
    /// `(short_idx, target_idx)`: resolve the short-name entity into the target. `target_idx` is
    /// the first entity carrying the target's normalized name.
    pub merges: Vec<(usize, usize)>,
    /// Short-name entities left alone because two or more distinct longer names qualify, or
    /// because the short name is also carried by an entity of another type (edges name entities
    /// only by name, so their endpoints could not be attributed — see ADR-0958).
    pub ambiguous: Vec<usize>,
}

/// Plans short-name merges for one episode.
///
/// `entities` is `(normalized_type, name)` per extracted entity; `enabled` says whether a type
/// has opted in to short-name resolution.
pub fn plan_short_name_merges(
    entities: &[(String, String)],
    enabled: impl Fn(&str) -> bool,
) -> ShortNamePlan {
    let tokens: Vec<Vec<String>> = entities.iter().map(|(_, n)| name_tokens(n)).collect();
    let mut plan = ShortNamePlan::default();

    for (i, (ty, _)) in entities.iter().enumerate() {
        if tokens[i].is_empty() || !enabled(ty) {
            continue;
        }
        // Distinct candidate names (normalized) -> first entity index carrying that name.
        let mut candidates: Vec<(String, usize)> = Vec::new();
        for (j, (other_ty, _)) in entities.iter().enumerate() {
            if j == i || other_ty != ty || !is_whole_token_prefix(&tokens[i], &tokens[j]) {
                continue;
            }
            let key = tokens[j].join(" ");
            if !candidates.iter().any(|(k, _)| *k == key) {
                candidates.push((key, j));
            }
        }
        match candidates.len() {
            0 => {}
            1 => {
                // Edges carry names only: if another type also uses this exact name, rewriting
                // the endpoints would steal that entity's edges. Make no guess.
                let shared = entities
                    .iter()
                    .enumerate()
                    .any(|(j, (other_ty, _))| j != i && other_ty != ty && tokens[j] == tokens[i]);
                if shared {
                    plan.ambiguous.push(i);
                } else {
                    plan.merges.push((i, candidates[0].1));
                }
            }
            _ => plan.ambiguous.push(i),
        }
    }

    // A unique target can never itself be a merge source: if it had a unique target of its own,
    // that longer name would also be a second candidate for the short name.
    debug_assert!(plan
        .merges
        .iter()
        .all(|(_, t)| plan.merges.iter().all(|(s, _)| s != t)));
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ents(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items
            .iter()
            .map(|(t, n)| (t.to_string(), n.to_string()))
            .collect()
    }

    fn person_only(t: &str) -> bool {
        t == "Person"
    }

    fn plan(items: &[(&str, &str)]) -> ShortNamePlan {
        plan_short_name_merges(&ents(items), person_only)
    }

    #[test]
    fn tokens_normalize_case_and_whitespace() {
        assert_eq!(
            name_tokens("  dana   WHITFIELD "),
            vec!["dana", "whitfield"]
        );
        assert_eq!(normalize_mention("  Dana \t Whitfield\n"), "dana whitfield");
        assert!(name_tokens("   ").is_empty());
        // Punctuation stays attached to its token.
        assert_ne!(name_tokens("Dana W."), name_tokens("Dana A"));
    }

    #[test]
    fn first_name_matches_longer_names() {
        let p = plan(&[("Person", "Dana Whitfield"), ("Person", "Dana")]);
        assert_eq!(p.merges, vec![(1, 0)]);
        assert!(p.ambiguous.is_empty());
        let p = plan(&[("Person", "Dana W."), ("Person", "Dana")]);
        assert_eq!(p.merges, vec![(1, 0)]);
    }

    #[test]
    fn partial_token_prefix_does_not_match() {
        assert_eq!(
            plan(&[("Person", "Dana W."), ("Person", "Da")]),
            ShortNamePlan::default()
        );
        assert_eq!(
            plan(&[("Person", "Dana Whitfield"), ("Person", "Da")]),
            ShortNamePlan::default()
        );
    }

    #[test]
    fn multi_token_short_name_matches_only_whole_token_prefix() {
        let p = plan(&[("Person", "Dana W. Smith"), ("Person", "Dana W.")]);
        assert_eq!(p.merges, vec![(1, 0)]);
        assert_eq!(
            plan(&[("Person", "Dana Walsh"), ("Person", "Dana W.")]),
            ShortNamePlan::default()
        );
    }

    #[test]
    fn case_and_whitespace_are_ignored() {
        let p = plan(&[("Person", "  dana   whitfield "), ("Person", "DANA")]);
        assert_eq!(p.merges, vec![(1, 0)]);
    }

    #[test]
    fn equal_token_counts_and_identical_names_never_match() {
        assert_eq!(
            plan(&[("Person", "Dana Whitfield"), ("Person", "Dana Brandt")]),
            ShortNamePlan::default()
        );
        assert_eq!(
            plan(&[("Person", "Dana"), ("Person", "  dana ")]),
            ShortNamePlan::default()
        );
    }

    #[test]
    fn different_types_never_match() {
        assert_eq!(
            plan(&[("Organization", "Dana Industries"), ("Person", "Dana")]),
            ShortNamePlan::default()
        );
    }

    #[test]
    fn flag_is_driven_by_the_short_names_type() {
        let items = [("Organization", "Acme Corp"), ("Organization", "Acme")];
        assert_eq!(plan(&items), ShortNamePlan::default());
        let p = plan_short_name_merges(&ents(&items), |t| t == "Organization");
        assert_eq!(p.merges, vec![(1, 0)]);
        // Never enabled -> nothing happens.
        assert_eq!(
            plan_short_name_merges(&ents(&items), |_| false),
            ShortNamePlan::default()
        );
    }

    #[test]
    fn two_candidates_are_ambiguous_and_nothing_merges() {
        let p = plan(&[
            ("Person", "Dana Whitfield"),
            ("Person", "Dana Brandt"),
            ("Person", "Dana"),
        ]);
        assert!(p.merges.is_empty());
        assert_eq!(p.ambiguous, vec![2]);
    }

    #[test]
    fn prefix_chain_makes_the_shortest_ambiguous_and_the_middle_merge() {
        let p = plan(&[
            ("Person", "Dana"),
            ("Person", "Dana W."),
            ("Person", "Dana W. Smith"),
        ]);
        assert_eq!(p.ambiguous, vec![0]);
        assert_eq!(p.merges, vec![(1, 2)]);
    }

    #[test]
    fn duplicate_full_names_count_as_one_candidate() {
        let p = plan(&[
            ("Person", "Dana Whitfield"),
            ("Person", "dana  whitfield"),
            ("Person", "Dana"),
        ]);
        assert!(p.ambiguous.is_empty());
        assert_eq!(p.merges, vec![(2, 0)]);
    }

    #[test]
    fn name_shared_with_another_type_is_ambiguous() {
        let p = plan(&[
            ("Person", "Dana Whitfield"),
            ("Person", "Dana"),
            ("Organization", "Dana"),
        ]);
        assert!(p.merges.is_empty());
        assert_eq!(p.ambiguous, vec![1]);
    }

    #[test]
    fn result_is_independent_of_input_order() {
        let a = [
            ("Person", "Dana"),
            ("Person", "Dana W."),
            ("Person", "Dana W. Smith"),
            ("Person", "Mira"),
            ("Person", "Mira Okafor"),
        ];
        let mut b = a;
        b.reverse();
        let name_of = |items: &[(&str, &str)], i: usize| items[i].1.to_string();
        let describe = |items: &[(&str, &str)]| {
            let p = plan(items);
            let mut m: Vec<(String, String)> = p
                .merges
                .iter()
                .map(|&(s, t)| (name_of(items, s), name_of(items, t)))
                .collect();
            m.sort();
            let mut amb: Vec<String> = p.ambiguous.iter().map(|&i| name_of(items, i)).collect();
            amb.sort();
            (m, amb)
        };
        assert_eq!(describe(&a), describe(&b));
        let (m, amb) = describe(&a);
        assert_eq!(amb, vec!["Dana".to_string()]);
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn blank_names_are_ignored() {
        assert_eq!(
            plan(&[("Person", "Dana Whitfield"), ("Person", "  ")]),
            ShortNamePlan::default()
        );
    }
}
