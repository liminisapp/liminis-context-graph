//! Issue #937 (FR-002, SC-001, SC-002): every method in the dispatch table has a published params
//! schema and a published result schema, every streaming method has a progress-frame schema, and
//! no schema file exists for a method (or kind) that does not. A developer who adds a `match` arm
//! to `handlers::handle` gets a failure here naming what is missing.
//!
//! Exclusions: none. Every dispatched method is public, so none is skipped; if one ever is, list it
//! in `EXCLUDED` with a reason rather than weakening the checks.

use std::collections::BTreeSet;
use std::path::PathBuf;

use lcg_core::contract::{self, Kind};
use lcg_core::methods::{self, METHODS, RESERVED_KEYS};
use serde_json::Value;

/// `(method, reason)` pairs deliberately without published schemas. Empty by design.
const EXCLUDED: &[(&str, &str)] = &[];

fn contract_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contract")
}

fn excluded(method: &str) -> bool {
    EXCLUDED.iter().any(|(m, _)| *m == method)
}

fn read(kind: Kind, method: &str) -> Option<Value> {
    let text =
        std::fs::read_to_string(contract_dir().join(contract::rel_path(kind, method))).ok()?;
    Some(serde_json::from_str(&text).unwrap_or_else(|e| panic!("{method} {kind:?}: {e}")))
}

#[test]
fn every_dispatched_method_has_params_and_result_schemas() {
    let mut missing = Vec::new();
    for m in METHODS.iter().filter(|m| !excluded(m.name)) {
        for kind in [Kind::Params, Kind::Result] {
            if read(kind, m.name).is_none() {
                missing.push(format!("{} ({})", contract::rel_path(kind, m.name), m.name));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "dispatched methods without a published schema (add the mirror type in \
         crates/core/src/contract/, an MCP registry entry for the params, and regenerate with \
         LCG_UPDATE_CONTRACT=1): {missing:?}"
    );
}

#[test]
fn every_streaming_method_has_a_progress_schema_and_only_they_do() {
    let mut missing = Vec::new();
    for m in METHODS.iter().filter(|m| m.streams && !excluded(m.name)) {
        if read(Kind::Progress, m.name).is_none() {
            missing.push(m.name);
        }
    }
    assert!(
        missing.is_empty(),
        "streaming methods without a progress schema: {missing:?}"
    );
    for m in METHODS.iter().filter(|m| !m.streams) {
        assert!(
            read(Kind::Progress, m.name).is_none(),
            "{} does not stream but has a progress schema",
            m.name
        );
    }
}

/// No orphan files: every schema file in `contract/`, `contract/params/` and `contract/progress/`
/// belongs to a dispatched method of that kind.
#[test]
fn no_schema_file_without_a_dispatched_method() {
    let mut orphans = Vec::new();
    for kind in Kind::ALL {
        let dir = contract_dir().join(kind.dir());
        let suffix = contract::file_name_of(kind, "");
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if entry.path().is_dir() || !name.ends_with(".schema.json") {
                continue;
            }
            // Result files end in `.schema.json`; skip the sub-kinds' flattened names there.
            let Some(method) = name.strip_suffix(&suffix) else {
                continue;
            };
            if kind == Kind::Result
                && (name.ends_with(".params.schema.json")
                    || name.ends_with(".progress.schema.json"))
            {
                orphans.push(format!(
                    "{} (kind files belong in their own directory)",
                    entry.path().display()
                ));
            } else if !kind.applies_to(method) {
                orphans.push(entry.path().display().to_string());
            }
        }
    }
    assert!(
        orphans.is_empty(),
        "schema files with no dispatched method: {orphans:?}"
    );
}

/// The committed params schema advertises exactly the table's params plus the reserved keys
/// (`_strict` everywhere, `_progress_token` on streaming methods): the file consumers fetch agrees
/// with what unknown-param detection treats as known.
#[test]
fn params_schemas_match_the_method_table() {
    for m in METHODS {
        let schema =
            read(Kind::Params, m.name).unwrap_or_else(|| panic!("no params schema for {}", m.name));
        let have: BTreeSet<String> = schema["properties"]
            .as_object()
            .unwrap_or_else(|| panic!("{}: no properties", m.name))
            .keys()
            .cloned()
            .collect();
        let mut want: BTreeSet<String> = m.params.iter().map(|p| p.to_string()).collect();
        want.insert("_strict".into());
        if m.streams {
            want.insert("_progress_token".into());
        }
        assert_eq!(have, want, "{}: params schema vs methods::METHODS", m.name);
        for k in RESERVED_KEYS {
            assert!(have.contains(*k) || !m.streams, "{} lacks {k}", m.name);
        }
    }
}

#[test]
fn every_published_schema_is_draft07_with_a_kind_titled_header() {
    for kind in Kind::ALL {
        for m in METHODS.iter().filter(|m| kind.applies_to(m.name)) {
            let s = read(kind, m.name).unwrap_or_else(|| panic!("{kind:?} {}", m.name));
            assert_eq!(
                s["$schema"], "http://json-schema.org/draft-07/schema#",
                "{} {kind:?}",
                m.name
            );
            let title = s["title"].as_str().unwrap_or_default();
            assert!(
                title.starts_with(m.name),
                "{} {kind:?}: title {title:?}",
                m.name
            );
        }
    }
    let _ = methods::METHODS.len();
}
