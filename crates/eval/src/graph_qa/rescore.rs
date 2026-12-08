//! `lcg-eval graph-qa --rescore <report.json>` (#915): re-score a recorded graph-qa report with the
//! current scorer, offline — no workspace, planner, reader or cache. A report already holds each
//! runner's answers, each question's gold, scoring mode and optional answers, which is everything
//! [`scorer::score`] reads. Prints old, new and delta per runner (all questions, set-scored
//! questions, and each other scoring mode), so scores from different scorer versions are never
//! compared unmarked (ADR-0915).

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde_json::Value;

use super::scorer;

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Default)]
struct Acc {
    n: usize,
    old: f64,
    new: f64,
    changed: usize,
}

impl Acc {
    fn add(&mut self, old: f64, new: f64) {
        self.n += 1;
        self.old += old;
        self.new += new;
        if (old - new).abs() > 1e-9 {
            self.changed += 1;
        }
    }
    fn row(&self, label: &str) -> String {
        let n = self.n as f64;
        let (o, w) = (self.old / n, self.new / n);
        format!(
            "| {label} | {} | {o:.3} | {w:.3} | {:+.3} | {} |",
            self.n,
            w - o,
            self.changed
        )
    }
}

/// Re-scores a parsed `graph-qa.json`. Returns the markdown table, or why the report cannot be
/// re-scored.
pub fn rescore(report: &Value) -> Result<String, String> {
    let rows = report
        .pointer("/scores/per_question")
        .and_then(Value::as_array)
        .ok_or("not a graph-qa report: no scores.per_question")?;
    let old_version = report
        .pointer("/meta/scorer_version")
        .and_then(Value::as_str)
        .unwrap_or("none recorded (scorer v1, before #915)");
    // runner → bucket → accumulator; buckets are "all", "scoring:<mode>".
    let mut acc: BTreeMap<String, BTreeMap<String, Acc>> = BTreeMap::new();
    for q in rows {
        let scoring = q.get("scoring").and_then(Value::as_str).unwrap_or("single");
        let gold = strings(q.get("gold"));
        let optional = strings(q.get("optional_answers"));
        let Some(runners) = q.get("runners").and_then(Value::as_object) else {
            continue;
        };
        for (name, r) in runners {
            let (Some(old), answers) = (
                r.get("score").and_then(Value::as_f64),
                strings(r.get("answers")),
            ) else {
                continue;
            };
            let new = scorer::score(scoring, &gold, &optional, &answers);
            let m = acc.entry(name.clone()).or_default();
            m.entry("all".into()).or_default().add(old, new);
            m.entry(format!("scoring:{scoring}"))
                .or_default()
                .add(old, new);
        }
    }
    if acc.is_empty() {
        return Err("the report holds no per-runner scores to re-score".into());
    }
    let mut o = String::new();
    let _ = writeln!(
        o,
        "# graph-qa re-score\n\nRecorded scorer: {old_version}. Re-scored with `{}`. Scores from \
         different scorer versions are not comparable; the delta below is the effect of the scorer \
         alone (same answers).\n",
        scorer::SCORER_VERSION
    );
    let _ = writeln!(
        o,
        "| runner / questions | n | old | new | delta | questions changed |\n|---|---:|---:|---:|---:|---:|"
    );
    for (runner, buckets) in &acc {
        for (bucket, a) in buckets {
            let label = match bucket.as_str() {
                "all" => format!("`{runner}` all"),
                b => format!("`{runner}` {}", b.trim_start_matches("scoring:")),
            };
            let _ = writeln!(o, "{}", a.row(&label));
        }
    }
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_inflated_set_answer_drops_and_exact_answers_do_not() {
        let report = json!({"scores": {"per_question": [
            {"id": "i013", "scoring": "set",
             "gold": ["Cedar Core", "Helix Core", "Juniper Core", "Nimbus Core", "Sable Core"],
             "runners": {"walk": {"answers": ["Core"], "score": 1.0}}},
            {"id": "s001", "scoring": "single", "gold": ["Lisbon"],
             "runners": {"walk": {"answers": ["Lisbon"], "score": 1.0}}},
        ]}});
        let md = rescore(&report).unwrap();
        assert!(md.contains(scorer::SCORER_VERSION));
        assert!(md.contains("none recorded"));
        assert!(
            md.contains("| `walk` set | 1 | 1.000 | 0.333 | -0.667 | 1 |"),
            "{md}"
        );
        assert!(
            md.contains("| `walk` single | 1 | 1.000 | 1.000 | +0.000 | 0 |"),
            "{md}"
        );
        assert!(
            md.contains("| `walk` all | 2 | 1.000 | 0.667 | -0.333 | 1 |"),
            "{md}"
        );
    }

    #[test]
    fn a_non_report_is_refused() {
        assert!(rescore(&json!({})).is_err());
        assert!(rescore(&json!({"scores": {"per_question": []}})).is_err());
    }
}
