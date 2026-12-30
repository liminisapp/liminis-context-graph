//! `LCG_EXTRACTION_CONCURRENCY` (issue #1006) and `LCG_CONSOLIDATION_CONCURRENCY` (issue #1012).
//! A standalone binary because it sets environment variables, which are process-global and so
//! cannot share a process with the `it` test threads.

use lcg_core::ordered::{resolve_concurrency, DEFAULT_EXTRACTION_CONCURRENCY};
use lcg_core::summary_merge::{
    resolve_consolidation_concurrency, DEFAULT_CONSOLIDATION_CONCURRENCY,
};

#[test]
fn env_var_sets_the_default_and_the_request_overrides_it() {
    // Single test function: the variable is process-wide.
    std::env::remove_var("LCG_EXTRACTION_CONCURRENCY");
    assert_eq!(resolve_concurrency(None), DEFAULT_EXTRACTION_CONCURRENCY);
    assert_eq!(DEFAULT_EXTRACTION_CONCURRENCY, 4);

    std::env::set_var("LCG_EXTRACTION_CONCURRENCY", "7");
    assert_eq!(resolve_concurrency(None), 7);
    // An explicit request wins over the environment.
    assert_eq!(resolve_concurrency(Some(2)), 2);

    std::env::set_var("LCG_EXTRACTION_CONCURRENCY", "0");
    assert_eq!(resolve_concurrency(None), 1, "below 1 is 1");
    std::env::set_var("LCG_EXTRACTION_CONCURRENCY", "-5");
    assert_eq!(resolve_concurrency(None), 1);
    std::env::set_var("LCG_EXTRACTION_CONCURRENCY", "many");
    assert_eq!(
        resolve_concurrency(None),
        DEFAULT_EXTRACTION_CONCURRENCY,
        "an unparseable value falls back to the default"
    );
    std::env::remove_var("LCG_EXTRACTION_CONCURRENCY");

    // `LCG_CONSOLIDATION_CONCURRENCY` (issue #1012), in the same function for the same reason:
    // a second test fn setting variables would race this one's `getenv`s on another thread.
    std::env::remove_var("LCG_CONSOLIDATION_CONCURRENCY");
    assert_eq!(
        resolve_consolidation_concurrency(None),
        DEFAULT_CONSOLIDATION_CONCURRENCY
    );
    assert_eq!(DEFAULT_CONSOLIDATION_CONCURRENCY, 4);
    for (raw, want) in [("8", 8), ("0", 1), ("100", 32), ("abc", 4)] {
        std::env::set_var("LCG_CONSOLIDATION_CONCURRENCY", raw);
        assert_eq!(resolve_consolidation_concurrency(None), want, "{raw}");
    }
    // The internal override wins over the environment.
    std::env::set_var("LCG_CONSOLIDATION_CONCURRENCY", "8");
    assert_eq!(resolve_consolidation_concurrency(Some(2)), 2);
    std::env::remove_var("LCG_CONSOLIDATION_CONCURRENCY");
}
