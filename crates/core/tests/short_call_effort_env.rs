//! `LCG_SHORT_CALL_EFFORT` env wrapper (#991). Standalone binary: `set_var` is process-global, so
//! it must not share a process with the `it` modules.

use lcg_core::token_budget::{short_call_effort, ShortCallEffort};

#[test]
fn env_value_resolves_and_invalid_falls_back_to_low() {
    // One test fn: the steps mutate the same process-global variable and must run in order.
    std::env::remove_var("LCG_SHORT_CALL_EFFORT");
    assert_eq!(short_call_effort(), ShortCallEffort::Low);

    std::env::set_var("LCG_SHORT_CALL_EFFORT", "medium");
    assert_eq!(short_call_effort(), ShortCallEffort::Medium);

    std::env::set_var("LCG_SHORT_CALL_EFFORT", " Default ");
    assert_eq!(short_call_effort(), ShortCallEffort::Default);

    // Invalid: falls back to low on every call (the warning itself is emitted once per process).
    std::env::set_var("LCG_SHORT_CALL_EFFORT", "turbo");
    for _ in 0..3 {
        assert_eq!(short_call_effort(), ShortCallEffort::Low);
    }

    std::env::set_var("LCG_SHORT_CALL_EFFORT", "");
    assert_eq!(short_call_effort(), ShortCallEffort::Low);
    std::env::remove_var("LCG_SHORT_CALL_EFFORT");
}
