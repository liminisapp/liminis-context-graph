//! Answer scoring, ported from the E13 probe's `score()` (`answer-eval.py`, FR-022).
//!
//! * `single`: 1 when the reader's first answer matches the first gold answer, else 0.
//! * `set`: F1 of the reader's answers against the gold set (lists and joins).
//! * `ordered`: 1 only for the same number of answers, each matching gold in order (history).
//!
//! `set` scoring also takes the question's *optional* answers (#907): values the prose supports only
//! loosely. A returned answer that equals an optional answer after [`norm`] (and matches no gold
//! answer) is dropped before precision, and recall is over gold alone, so an optional answer
//! neither raises nor lowers the score, returned or not. Optional answers are matched by
//! normalised *equality*, not containment: a fragment of one ("Routing") or a longer string that
//! contains one is a wrong answer and counts against precision. `single` and `ordered` ignore them.
//!
//! Matching is two-layered (#915, scorer v2). The per-pair rule ([`matches`]) normalises both sides
//! ([`norm`]), splits them into whole tokens, ignores one leading article, and accepts a pair when
//! the token sequences are equal or one is a contiguous run of whole tokens of the other, so case,
//! punctuation, spacing, articles and a trailing descriptor never count as wrong while a mid-word
//! fragment ("ore" against "Cedar Core") does. `set` scoring then credits answers to gold *one to
//! one* ([`max_matching`]): each answer counts against at most one gold answer and each gold answer
//! is credited at most once, so a single generic answer ("Core") can no longer sweep a whole list.
//! See ADR-0915.

/// Identifies the matching rules that produced a score; named in every graph-qa report. Scores
/// from different versions must never be compared unmarked. `v1` (implicit, before #915) was
/// raw-substring matching with no one-to-one constraint.
pub const SCORER_VERSION: &str = "graph-qa-score-v2";

/// Lowercase, collapse every run of characters outside `[a-z0-9%$.]` to one space, then strip
/// spaces and dots from both ends (`re.sub(r"[^a-z0-9%$.]+", " ", s.lower()).strip(" .")`).
pub fn norm(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_run = false;
    for c in s.to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '%' | '$' | '.') {
            out.push(c);
            in_run = false;
        } else if !in_run {
            out.push(' ');
            in_run = true;
        }
    }
    out.trim_matches(|c| c == ' ' || c == '.').to_string()
}

/// Normalised tokens of `s`, with one leading article (a, an, the) dropped when something else
/// remains (a gold of just "the" keeps its only token).
fn tokens(s: &str) -> Vec<String> {
    let n = norm(s);
    let mut t: Vec<String> = n
        .split(' ')
        .filter(|w| !w.is_empty())
        .map(String::from)
        .collect();
    if t.len() > 1 && matches!(t[0].as_str(), "a" | "an" | "the") {
        t.remove(0);
    }
    t
}

/// `needle` appears as a contiguous run of whole tokens in `hay` (both non-empty).
fn is_subrun(needle: &[String], hay: &[String]) -> bool {
    needle.len() <= hay.len() && hay.windows(needle.len()).any(|w| w == needle)
}

/// The per-pair rule: may `pred` be credited against `gold`? True when, after normalisation and
/// dropping a leading article, the token sequences are equal or one is a contiguous run of whole
/// tokens of the other. An empty side (including empty after normalisation) never matches. A raw
/// character substring does not count.
pub fn matches(gold: &str, pred: &str) -> bool {
    let (g, p) = (tokens(gold), tokens(pred));
    if g.is_empty() || p.is_empty() {
        return false;
    }
    is_subrun(&p, &g) || is_subrun(&g, &p)
}

/// Size of a maximum bipartite matching (Kuhn's augmenting paths). `adj[i]` lists the gold indices
/// prediction `i` may be credited against. The size does not depend on the order of either side.
fn max_matching(adj: &[Vec<usize>], n_gold: usize) -> usize {
    fn augment(
        u: usize,
        adj: &[Vec<usize>],
        seen: &mut [bool],
        owner: &mut [Option<usize>],
    ) -> bool {
        for &g in &adj[u] {
            if seen[g] {
                continue;
            }
            seen[g] = true;
            if owner[g].is_none() || augment(owner[g].unwrap(), adj, seen, owner) {
                owner[g] = Some(u);
                return true;
            }
        }
        false
    }
    let mut owner: Vec<Option<usize>> = vec![None; n_gold];
    (0..adj.len())
        .filter(|&u| augment(u, adj, &mut vec![false; n_gold], &mut owner))
        .count()
}

/// The score of `preds` against `gold` under `scoring` (`single`, `set` or `ordered`). `optional`
/// only affects `set` (see the module docs).
pub fn score(scoring: &str, gold: &[String], optional: &[String], preds: &[String]) -> f64 {
    match scoring {
        "ordered" => {
            let ok =
                preds.len() == gold.len() && gold.iter().zip(preds).all(|(g, p)| matches(g, p));
            f64::from(u8::from(ok))
        }
        "set" => {
            if gold.is_empty() {
                return 0.0;
            }
            // Gold wins: an answer matching both a gold and an optional answer counts as gold (it
            // stays in `kept`, so a surplus duplicate lowers precision). An optional answer is
            // excused only by normalised equality, never by containment.
            let optional: Vec<String> = optional.iter().map(|o| norm(o)).collect();
            // A repeated answer may re-claim only gold it equals outright: copies of a generic
            // answer ("Core") cannot each take a different gold answer it merely appears in.
            let mut seen_preds: Vec<Vec<String>> = Vec::new();
            let adj: Vec<Vec<usize>> = preds
                .iter()
                .map(|p| {
                    // Keyed on `tokens`, the same notion of sameness the equality check below
                    // uses, so "Core", "the Core" and "Core." are all copies of one answer.
                    let tp = tokens(p);
                    let repeat = seen_preds.contains(&tp);
                    seen_preds.push(tp);
                    (0..gold.len())
                        .filter(|&i| {
                            matches(&gold[i], p) && (!repeat || tokens(&gold[i]) == tokens(p))
                        })
                        .collect()
                })
                .collect();
            let kept = preds
                .iter()
                .zip(&adj)
                .filter(|(p, a)| {
                    !a.is_empty() || {
                        let np = norm(p);
                        np.is_empty() || !optional.contains(&np)
                    }
                })
                .count();
            // One to one: every kept answer that matches nothing is unmatchable, so matching over
            // all answers equals matching over the kept ones.
            let tp = max_matching(&adj, gold.len()) as f64;
            let prec = if kept == 0 { 0.0 } else { tp / kept as f64 };
            let rec = tp / gold.len() as f64;
            if prec + rec > 0.0 {
                2.0 * prec * rec / (prec + rec)
            } else {
                0.0
            }
        }
        _ => {
            let ok = match (gold.first(), preds.first()) {
                (Some(g), Some(p)) => matches(g, p),
                _ => false,
            };
            f64::from(u8::from(ok))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn norm_matches_the_reference_regex() {
        assert_eq!(norm("  Noor Okafor. "), "noor okafor");
        assert_eq!(norm("$1,200/month"), "$1 200 month");
        assert_eq!(norm("99.9%"), "99.9%");
        assert_eq!(norm("...Lisbon..."), "lisbon");
        assert_eq!(norm("Zoë"), "zo");
        assert_eq!(norm(""), "");
    }

    #[test]
    fn matching_ignores_case_punctuation_and_whitespace() {
        assert!(matches("Noor Okafor", "noor  okafor!"));
        assert!(matches("Noor Okafor", "Noor Okafor (account manager)"));
        assert!(
            matches("Helix Supply", "Helix"),
            "answer is a whole token of gold"
        );
        assert!(!matches("Helix Supply", "He"), "not a whole token of gold");
        assert!(!matches("Noor Okafor", ""));
        assert!(!matches("Noor Okafor", "Tomas Kowalski"));
    }

    #[test]
    fn single_scores_the_first_answer_only() {
        let g = v(&["Lisbon"]);
        assert_eq!(score("single", &g, &[], &v(&["lisbon"])), 1.0);
        assert_eq!(score("single", &g, &[], &v(&["Porto", "Lisbon"])), 0.0);
        assert_eq!(score("single", &g, &[], &[]), 0.0);
        assert_eq!(score("single", &g, &[], &v(&["unknown"])), 0.0);
    }

    #[test]
    fn set_is_f1_with_known_arithmetic() {
        let g = v(&["A Core", "B Core", "C Core"]);
        assert_eq!(
            score("set", &g, &[], &v(&["a core", "b core", "c core"])),
            1.0
        );
        // 2 of 3 gold found, 2 of 4 predictions right: P = 0.5, R = 2/3, F1 = 4/7.
        let f1 = score("set", &g, &[], &v(&["A Core", "B Core", "X", "Y"]));
        assert!((f1 - 4.0 / 7.0).abs() < 1e-12, "{f1}");
        assert_eq!(score("set", &g, &[], &[]), 0.0);
        assert_eq!(score("set", &g, &[], &v(&["none"])), 0.0);
    }

    #[test]
    fn an_optional_answer_neither_raises_nor_lowers_a_set_score() {
        let g = v(&["Orbit Core", "Lumen Core"]);
        let opt = v(&["Routing handover"]);
        let base = score("set", &g, &opt, &v(&["Orbit Core", "Lumen Core"]));
        assert_eq!(base, 1.0);
        // Returned: same score as without it.
        let with = score(
            "set",
            &g,
            &opt,
            &v(&["Orbit Core", "Lumen Core", "Routing handover"]),
        );
        assert_eq!(with, base);
        // The same holds for an imperfect run.
        let partial = v(&["Orbit Core", "X"]);
        let a = score("set", &g, &opt, &partial);
        let mut with_opt = partial.clone();
        with_opt.push("routing handover".into());
        assert_eq!(score("set", &g, &opt, &with_opt), a);
        assert_eq!(score("set", &g, &[], &partial), a, "same as no optional");
        // Omitting it does not reduce recall (the gold is complete without it).
        assert_eq!(score("set", &g, &opt, &g), 1.0);
        // A run returning only the optional answer scores nothing.
        assert_eq!(score("set", &g, &opt, &opt), 0.0);
    }

    #[test]
    fn a_duplicated_optional_answer_is_ignored_both_times() {
        let g = v(&["Orbit Core"]);
        let opt = v(&["Routing handover"]);
        let preds = v(&["Orbit Core", "Routing handover", "routing handover"]);
        assert_eq!(score("set", &g, &opt, &preds), 1.0);
    }

    #[test]
    fn an_answer_matching_gold_and_optional_counts_as_gold() {
        let g = v(&["Telemetry clean-up"]);
        let opt = v(&["Telemetry"]);
        // "Telemetry clean-up" matches both; it must stay a gold hit (not be dropped).
        assert_eq!(score("set", &g, &opt, &v(&["Telemetry clean-up"])), 1.0);
        // A wrong extra is still penalised.
        let f1 = score("set", &g, &opt, &v(&["Telemetry clean-up", "Other"]));
        assert!((f1 - 2.0 / 3.0).abs() < 1e-12, "{f1}");
    }

    #[test]
    fn an_optional_answer_is_matched_by_equality_not_containment() {
        let g = v(&["Orbit Core"]);
        let opt = v(&["Routing handover"]);
        let base = score("set", &g, &opt, &v(&["Orbit Core"]));
        // Case, punctuation and spacing do not matter.
        assert_eq!(
            score("set", &g, &opt, &v(&["Orbit Core", " ROUTING  handover. "])),
            base
        );
        // A fragment of the optional answer, or a string containing it, is a wrong answer.
        for wrong in ["Routing", "handover", "The Routing handover project"] {
            let f1 = score("set", &g, &opt, &v(&["Orbit Core", wrong]));
            assert!((f1 - 2.0 / 3.0).abs() < 1e-12, "{wrong}: {f1}");
        }
    }

    #[test]
    fn a_stated_prose_answer_in_gold_scores_full_marks() {
        // g109 after #907: gold is [Orbit Core, Telemetry clean-up].
        let g = v(&["Orbit Core", "Telemetry clean-up"]);
        assert_eq!(
            score("set", &g, &[], &v(&["Orbit Core", "Telemetry clean-up"])),
            1.0
        );
        // The old gold scored this run 0.67; the corrected gold does not.
        let old = score(
            "set",
            &v(&["Orbit Core"]),
            &[],
            &v(&["Orbit Core", "Telemetry clean-up"]),
        );
        assert!((old - 2.0 / 3.0).abs() < 1e-12, "{old}");
    }

    #[test]
    fn single_and_ordered_ignore_optional_answers() {
        let opt = v(&["Routing handover"]);
        assert_eq!(
            score("single", &v(&["Lisbon"]), &v(&["Lisbon"]), &v(&["lisbon"])),
            1.0
        );
        assert_eq!(
            score("single", &v(&["Lisbon"]), &opt, &v(&["Routing handover"])),
            0.0
        );
        let g = v(&["A", "B"]);
        assert_eq!(score("ordered", &g, &v(&["B"]), &v(&["A", "B"])), 1.0);
        assert_eq!(score("ordered", &g, &v(&["B"]), &v(&["A"])), 0.0);
    }

    #[test]
    fn ordered_needs_every_value_in_order() {
        let g = v(&["Postgres", "MySQL", "SQLite"]);
        assert_eq!(
            score("ordered", &g, &[], &v(&["postgres", "mysql", "sqlite"])),
            1.0
        );
        assert_eq!(
            score("ordered", &g, &[], &v(&["MySQL", "Postgres", "SQLite"])),
            0.0
        );
        assert_eq!(score("ordered", &g, &[], &v(&["Postgres", "MySQL"])), 0.0);
        assert_eq!(score("ordered", &g, &[], &[]), 0.0);
    }

    const I013: [&str; 5] = [
        "Cedar Core",
        "Helix Core",
        "Juniper Core",
        "Nimbus Core",
        "Sable Core",
    ];

    #[test]
    fn a_generic_answer_cannot_sweep_a_gold_list() {
        let g = v(&I013);
        let f1 = score("set", &g, &[], &v(&["Core"]));
        assert!((f1 - 1.0 / 3.0).abs() < 1e-12, "{f1}"); // R = 1/5, P = 1/1
        assert_eq!(score("set", &g, &[], &g), 1.0);
        // Five copies of the generic string: still one credit, precision 1/5.
        let f1 = score("set", &g, &[], &v(&["Core"; 5]));
        assert!((f1 - 2.0 * 0.2 * 0.2 / 0.4).abs() < 1e-12, "{f1}");
        assert!(f1 < 0.3);
        // Article and punctuation variants are copies of the same answer, not new ones.
        let f1 = score(
            "set",
            &g,
            &[],
            &v(&["Core", "the Core", "a Core", "an Core", "Core."]),
        );
        assert!((f1 - 0.2).abs() < 1e-12, "{f1}");
    }

    #[test]
    fn one_right_one_wrong_is_half_precision_and_recall() {
        let g = v(&["Alpha One", "Beta Two"]);
        let f1 = score("set", &g, &[], &v(&["Alpha One", "Gamma Three"]));
        assert!((f1 - 0.5).abs() < 1e-12, "{f1}");
    }

    #[test]
    fn an_answer_naming_several_gold_is_credited_once() {
        let g = v(&["Cedar Core", "Helix Core"]);
        // P = 1/1, R = 1/2.
        let f1 = score("set", &g, &[], &v(&["Cedar Core and Helix Core"]));
        assert!((f1 - 2.0 / 3.0).abs() < 1e-12, "{f1}");
    }

    #[test]
    fn duplicate_gold_and_predictions_are_separate_items() {
        let g = v(&["Alpha", "Alpha"]);
        assert_eq!(score("set", &g, &[], &v(&["Alpha", "Alpha"])), 1.0);
        // P = 1/1, R = 1/2.
        let f1 = score("set", &g, &[], &v(&["Alpha"]));
        assert!((f1 - 2.0 / 3.0).abs() < 1e-12, "{f1}");
        // Surplus duplicate lowers precision: P = 1/2, R = 1/1.
        let f1 = score("set", &v(&["Alpha"]), &[], &v(&["Alpha", "Alpha"]));
        assert!((f1 - 2.0 / 3.0).abs() < 1e-12, "{f1}");
    }

    #[test]
    fn a_surplus_gold_matching_duplicate_stays_kept_despite_an_optional_equal() {
        // "Telemetry" matches gold token-wise AND equals the optional answer: gold wins, so the
        // second copy (which loses the assignment) lowers precision rather than being excused.
        let g = v(&["Telemetry"]);
        let opt = v(&["Telemetry"]);
        let f1 = score("set", &g, &opt, &v(&["Telemetry", "Telemetry"]));
        assert!((f1 - 2.0 / 3.0).abs() < 1e-12, "{f1}");
    }

    #[test]
    fn maximum_matching_finds_an_assignment_a_greedy_pass_would_miss() {
        // "Core" fits both; "Cedar Core" fits only the first. Greedy that gives "Core" the first
        // gold would strand "Cedar Core"; the maximum matching credits both.
        let g = v(&["Cedar Core", "Helix Core"]);
        assert_eq!(score("set", &g, &[], &v(&["Core", "Cedar Core"])), 1.0);
    }

    #[test]
    fn set_score_ignores_prediction_and_gold_order() {
        let g = v(&I013);
        let preds = v(&["Core", "Cedar Core", "Helix", "Nope", "Sable Core", "Core"]);
        let base = score("set", &g, &[], &preds);
        for r in 0..preds.len() {
            for rg in 0..g.len() {
                let mut p = preds.clone();
                p.rotate_left(r);
                let mut gg = g.clone();
                gg.rotate_left(rg);
                assert_eq!(score("set", &gg, &[], &p), base);
                p.reverse();
                gg.reverse();
                assert_eq!(score("set", &gg, &[], &p), base);
            }
        }
    }

    #[test]
    fn per_pair_table() {
        let cases: &[(&str, &str, bool)] = &[
            ("Noor Okafor", "Noor Okafor", true),
            ("Noor Okafor", "noor okafor.", true),
            ("Noor Okafor", "Noor  Okafor", true),
            ("the Routing service", "Routing service", true),
            ("Routing service", "the Routing service", true),
            ("Noor Okafor", "Noor Okafor, VP of Engineering", true),
            ("Noor Okafor", "VP Noor Okafor", true),
            ("Cedar Core", "ore", false),
            ("Cedar Core", "edar", false),
            ("Cedar Core", "Cedar Co", false),
            ("Cedar Core", "Core", true),
            ("99.9%", "99.9% uptime", true),
            ("99.9%", "99.9 %", false),
            ("99.0%", "99.0", false),
            ("the", "the", true),
            ("a", "a", true),
            ("Noor Okafor", "", false),
            ("Noor Okafor", "  !! ", false),
            ("", "Noor Okafor", false),
            ("Noor Okafor", "Tomas Kowalski", false),
        ];
        for (g, p, want) in cases {
            assert_eq!(matches(g, p), *want, "matches({g:?}, {p:?})");
        }
    }

    #[test]
    fn single_and_ordered_use_the_token_rule() {
        assert_eq!(
            score("single", &v(&["Cedar Core"]), &[], &v(&["Cedar Core"])),
            1.0
        );
        // By design a whole-token generic still passes `single` (ADR-0915).
        assert_eq!(
            score("single", &v(&["Cedar Core"]), &[], &v(&["Core"])),
            1.0
        );
        assert_eq!(
            score("single", &v(&["Cedar Core"]), &[], &v(&["edar"])),
            0.0
        );
        let g = v(&["Ada Core", "Bo Core"]);
        assert_eq!(score("ordered", &g, &[], &v(&["Ada Core", "Bo Core"])), 1.0);
        assert_eq!(score("ordered", &g, &[], &v(&["Bo Core", "Ada Core"])), 0.0);
    }

    #[test]
    fn the_scorer_version_names_v2() {
        assert!(SCORER_VERSION.ends_with("v2"));
    }
}
