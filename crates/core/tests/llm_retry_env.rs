//! `LCG_EXTRACTION_RETRIES` and `LCG_EXTRACTION_RETRY_MAX_BACKOFF_MS` (issue #1015, ADR-1015).
//! A standalone binary because it sets environment variables, which are process-global and so
//! cannot share a process with the `it` test threads.

use std::time::Duration;

use lcg_core::llm_retry::{
    RetryPolicy, DEFAULT_MAX_BACKOFF_MS, DEFAULT_RETRIES, MAX_BACKOFF_VAR, MAX_MAX_BACKOFF_MS,
    MAX_RETRIES, RETRIES_VAR,
};

#[test]
fn env_vars_set_the_policy_read_per_call() {
    // Single test function: the variables are process-wide.
    std::env::remove_var(RETRIES_VAR);
    std::env::remove_var(MAX_BACKOFF_VAR);
    let default = RetryPolicy::from_env();
    assert_eq!(default.max_retries, DEFAULT_RETRIES);
    assert_eq!(default.max_retries, 3);
    assert_eq!(
        default.max_total_backoff,
        Duration::from_millis(DEFAULT_MAX_BACKOFF_MS)
    );

    std::env::set_var(RETRIES_VAR, "5");
    std::env::set_var(MAX_BACKOFF_VAR, "12000");
    let p = RetryPolicy::from_env();
    assert_eq!(p.max_retries, 5);
    assert_eq!(p.max_total_backoff, Duration::from_secs(12));

    // `0` disables retry for every cause.
    std::env::set_var(RETRIES_VAR, "0");
    assert_eq!(RetryPolicy::from_env().max_retries, 0);

    // A change is picked up on the next call (read per request, not cached).
    std::env::set_var(RETRIES_VAR, "2");
    assert_eq!(RetryPolicy::from_env().max_retries, 2);

    // Out of range: clamped.
    std::env::set_var(RETRIES_VAR, "1000");
    std::env::set_var(MAX_BACKOFF_VAR, "999999999");
    let p = RetryPolicy::from_env();
    assert_eq!(p.max_retries, MAX_RETRIES);
    assert_eq!(
        p.max_total_backoff,
        Duration::from_millis(MAX_MAX_BACKOFF_MS)
    );

    // Unparseable or negative: the default (with a stderr line naming the variable).
    for bad in ["many", "-1", "1.5", ""] {
        std::env::set_var(RETRIES_VAR, bad);
        std::env::set_var(MAX_BACKOFF_VAR, bad);
        assert_eq!(RetryPolicy::from_env(), RetryPolicy::default(), "{bad:?}");
    }

    std::env::remove_var(RETRIES_VAR);
    std::env::remove_var(MAX_BACKOFF_VAR);
}
