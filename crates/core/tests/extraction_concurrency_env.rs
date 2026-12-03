//! `LCG_EXTRACTION_CONCURRENCY` (issue #1006). A standalone binary because it sets an environment
//! variable, which is process-global and so cannot share a process with the `it` test threads.

use lcg_core::ordered::{resolve_concurrency, DEFAULT_EXTRACTION_CONCURRENCY};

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
}
