//! Issue #1015 / ADR-1015: the shared transient-failure retry of every extractor backend.
//!
//! Each case drives a real extractor (Anthropic, OpenAI-compatible HTTP, OpenAI-compatible UDS)
//! against a scripted stub server that answers each request in turn with a status (optionally
//! with `Retry-After`), a dropped connection, or silence, and counts the requests it received.
//! The matrix covers all three transports × all six call types. Backoff sleeps run on a paused
//! clock (`start_paused`), so the suite does not wait out real seconds.
//!
//! `LCG_EXTRACTION_RETRIES` / `LCG_EXTRACTION_RETRY_MAX_BACKOFF_MS` are never set here (the
//! environment is process-global): the defaults (3 retries, 30 s) apply. The env knobs are
//! covered by the standalone `llm_retry_env` binary.
//!
//! Standalone (not in the `it` binary) and gated by `required-features = ["paused-time-tests"]`:
//! `start_paused` needs tokio's `test-util`, which must not unify into the main test build
//! (ADR-1021). Run with `scripts/cargo-test-all.sh`.

use std::time::Duration;

use lcg_core::telemetry::TelemetryEvent;
use serde_json::json;

#[path = "it/extractor_stub.rs"]
mod stub;
use stub::*;

// ── Rate limiting: retried on every backend and call type ───────────────────

#[tokio::test(start_paused = true)]
async fn status_then_success_is_retried_on_every_backend_and_call() {
    // (status, Retry-After, retried on the OpenAI-compatible backends?)
    let cases = [
        (429, None, true),
        (429, Some("1"), true),
        (503, None, true),
        (503, Some("2"), true),
        (529, None, false),
    ];
    for backend in backends() {
        for call in CALLS {
            for (status, ra, oai_retries) in cases {
                let retried = backend == Backend::Anthropic || oai_retries;
                let stub = Stub::scripted(script_for(backend, call, vec![throttle(status, ra)]));
                let fx = fixture(backend, stub, None).await;
                let r = invoke(fx.ex.as_ref(), call).await;
                let label = format!("{backend:?} {call:?} {status} ra={ra:?}");
                if retried {
                    r.unwrap_or_else(|e| panic!("{label}: {e}"));
                    assert_eq!(fx.stub.count(), expected_requests(call, 1), "{label}");
                    let ev = retry_events(&fx.sink);
                    assert_eq!(ev.len(), 1, "{label}: {ev:?}");
                    assert_eq!(ev[0]["call"], call.telemetry_name(), "{label}");
                    assert_eq!(ev[0]["reason"], "rate_limited", "{label}");
                    assert_eq!(ev[0]["status"], status, "{label}");
                    assert_eq!(ev[0]["outcome"], "retry", "{label}");
                } else {
                    // 529 is Anthropic-only: elsewhere it fails at once, with no retry.
                    let e = r.expect_err(&label);
                    assert!(e.to_string().contains("529"), "{label}: {e}");
                    assert_eq!(fx.stub.count(), failed_requests(call, 1), "{label}");
                }
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn non_retryable_status_fails_at_once_with_one_request() {
    for backend in backends() {
        for call in CALLS {
            for status in [400, 401, 403, 404, 422, 500, 502, 504] {
                let stub = Stub::scripted(script_for(backend, call, vec![throttle(status, None)]));
                let fx = fixture(backend, stub, None).await;
                let label = format!("{backend:?} {call:?} {status}");
                let e = invoke(fx.ex.as_ref(), call).await.expect_err(&label);
                assert!(e.to_string().contains(&status.to_string()), "{label}: {e}");
                assert!(!e.to_string().contains("retries"), "{label}: {e}");
                assert_eq!(fx.stub.count(), failed_requests(call, 1), "{label}");
                assert!(retry_events(&fx.sink).is_empty(), "{label}");
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn persistent_429_gives_up_after_three_retries_naming_the_status() {
    for backend in backends() {
        for call in CALLS {
            // The faulted request is retried 3 times (4 requests) and then fails.
            let faults: Vec<Act> = (0..4).map(|_| throttle(429, None)).collect();
            let stub = Stub::scripted(script_for(backend, call, faults));
            let fx = fixture(backend, stub, None).await;
            let label = format!("{backend:?} {call:?}");
            let e = invoke(fx.ex.as_ref(), call).await.expect_err(&label);
            let want = format!("{} HTTP 429 (after 3 retries)", call.error_label());
            assert!(e.to_string().contains(&want), "{label}: {e}");
            assert_eq!(fx.stub.count(), failed_requests(call, 4), "{label}");
            let ev = retry_events(&fx.sink);
            assert_eq!(ev.len(), 4, "{label}: 3 retries + 1 give-up");
            let last = ev.last().unwrap();
            assert_eq!(last["outcome"], "give_up", "{label}");
            assert_eq!(last["status"], 429, "{label}");
            assert_eq!(last["call"], call.telemetry_name(), "{label}");
        }
    }
}

// ── Transport failures ──────────────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn dropped_connection_then_success_is_retried_on_every_backend_and_call() {
    for backend in backends() {
        for call in CALLS {
            // On UDS the first drop is absorbed by the existing one-shot re-dial, so it takes
            // a second drop to reach the shared policy: exactly one shared retry either way.
            let faults = vec![Act::Drop; drops_per_attempt(backend)];
            let n_faults = faults.len();
            let stub = Stub::scripted(script_for(backend, call, faults));
            let fx = fixture(backend, stub, None).await;
            let label = format!("{backend:?} {call:?}");
            invoke(fx.ex.as_ref(), call)
                .await
                .unwrap_or_else(|e| panic!("{label}: {e}"));
            assert_eq!(
                fx.stub.count(),
                expected_requests(call, n_faults),
                "{label}"
            );
            let ev = retry_events(&fx.sink);
            assert_eq!(ev.len(), 1, "{label}: {ev:?}");
            assert_eq!(ev[0]["reason"], "transport", "{label}");
            assert!(ev[0]["status"].is_null(), "{label}");
            assert_eq!(ev[0]["call"], call.telemetry_name(), "{label}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn persistent_transport_failure_says_it_was_retried_and_names_the_cause() {
    for backend in backends() {
        for call in CALLS {
            // Four shared attempts, each `drops_per_attempt` requests (UDS re-dials once each).
            let faults = vec![Act::Drop; 4 * drops_per_attempt(backend)];
            let n = faults.len();
            let stub = Stub::scripted(script_for(backend, call, faults));
            let fx = fixture(backend, stub, None).await;
            let label = format!("{backend:?} {call:?}");
            let e = invoke(fx.ex.as_ref(), call).await.expect_err(&label);
            let msg = e.to_string();
            assert!(msg.contains("failed after 3 retries"), "{label}: {msg}");
            assert!(msg.contains("transport error"), "{label}: {msg}");
            assert!(
                !msg.contains("127.0.0.1"),
                "{label}: the endpoint URL must not leak: {msg}"
            );
            let sent = failed_requests(call, n);
            // The UDS re-dial is independent of the shared budget: it neither consumes a shared
            // retry nor is consumed by one.
            assert_eq!(fx.stub.count(), sent, "{label}");
            let ev = retry_events(&fx.sink);
            let last = ev.last().unwrap();
            assert_eq!(last["outcome"], "give_up", "{label}");
            assert_eq!(last["reason"], "transport", "{label}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn mixed_failures_share_one_attempt_budget() {
    for backend in backends() {
        let faults = vec![
            Act::Drop,
            throttle(429, None),
            Act::Drop,
            throttle(503, None),
        ];
        let faults = if drops_per_attempt(backend) == 2 {
            // Keep it to the shared policy: double each drop for the UDS re-dial.
            vec![
                Act::Drop,
                Act::Drop,
                throttle(429, None),
                Act::Drop,
                Act::Drop,
                throttle(503, None),
            ]
        } else {
            faults
        };
        let stub = Stub::scripted(script_for(backend, Call::Consolidate, faults));
        let fx = fixture(backend, stub, None).await;
        let e = invoke(fx.ex.as_ref(), Call::Consolidate)
            .await
            .expect_err(&format!("{backend:?}"));
        // 4 faulted attempts used the budget of 3 retries; the 5th request is never sent.
        assert!(
            e.to_string().contains("after 3 retries"),
            "{backend:?}: {e}"
        );
    }
}

// ── Timeouts are never retried (ADR-0040) ───────────────────────────────────

#[tokio::test]
async fn client_timeout_is_not_retried() {
    for backend in [Backend::Anthropic, Backend::OaiHttp] {
        let stub = Stub::scripted(vec![Act::Hang, ok_act(ok_for(backend, Call::Consolidate))]);
        let fx = fixture(backend, stub, Some(Duration::from_millis(300))).await;
        let e = invoke(fx.ex.as_ref(), Call::Consolidate)
            .await
            .expect_err(&format!("{backend:?}"));
        assert!(!e.to_string().contains("retries"), "{backend:?}: {e}");
        assert_eq!(fx.stub.count(), 1, "{backend:?}: exactly one request");
        assert!(retry_events(&fx.sink).is_empty(), "{backend:?}");
    }
}

// ── Consolidation ───────────────────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn consolidation_throttled_once_gives_the_consolidated_summary() {
    for backend in backends() {
        let plain = Stub::scripted(script_for(backend, Call::Consolidate, vec![]));
        let throttled = Stub::scripted(script_for(
            backend,
            Call::Consolidate,
            vec![throttle(429, Some("1"))],
        ));
        let a = invoke(
            fixture(backend, plain, None).await.ex.as_ref(),
            Call::Consolidate,
        )
        .await;
        let b = invoke(
            fixture(backend, throttled, None).await.ex.as_ref(),
            Call::Consolidate,
        )
        .await;
        assert_eq!(a.unwrap(), "merged");
        assert_eq!(b.unwrap(), "merged", "{backend:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn consolidation_that_keeps_failing_errors_so_the_caller_falls_back() {
    for backend in backends() {
        let faults = vec![throttle(429, None); 4];
        let stub = Stub::scripted(script_for(backend, Call::Consolidate, faults));
        let fx = fixture(backend, stub, None).await;
        assert!(invoke(fx.ex.as_ref(), Call::Consolidate).await.is_err());
        assert_eq!(retry_events(&fx.sink).last().unwrap()["outcome"], "give_up");
    }
}

// ── Token usage is counted once per completion ──────────────────────────────

#[tokio::test(start_paused = true)]
async fn retried_attempts_do_not_double_count_token_usage() {
    for backend in backends() {
        let stub = Stub::scripted(script_for(
            backend,
            Call::Consolidate,
            vec![throttle(429, None), Act::Drop, throttle(503, None)],
        ));
        let fx = fixture(backend, stub, None).await;
        // The scripted Drop is absorbed (twice on UDS only if a second Drop follows; here one
        // Drop is re-dialed on UDS, which resends into the 503 — still retried, still one usage).
        invoke(fx.ex.as_ref(), Call::Consolidate).await.unwrap();
        let usage = fx
            .sink
            .events()
            .iter()
            .filter(|e| matches!(e, TelemetryEvent::TokenUsage { .. }))
            .count();
        assert_eq!(
            usage, 1,
            "{backend:?}: only the successful completion is counted"
        );
    }
}

// ── Independence from the one-shot output-token-cap retry (Anthropic) ───────

#[tokio::test(start_paused = true)]
async fn rate_limit_retry_and_token_cap_retry_do_not_consume_each_other() {
    // 429, then a reply with no text block that stopped on max_tokens (cap retry), then 429
    // again, then success: both retries happen, neither starves the other.
    let capped = json!({
        "stop_reason": "max_tokens",
        "content": [{"type": "thinking", "thinking": "..."}],
        "usage": {"input_tokens": 3, "output_tokens": 2}
    })
    .to_string();
    let stub = Stub::scripted(vec![
        throttle(429, None),
        ok_act(capped),
        throttle(429, None),
        throttle(503, None),
        ok_act(text_response(
            Backend::Anthropic,
            r#"{"summary": "merged"}"#,
        )),
    ]);
    let fx = fixture(Backend::Anthropic, stub, None).await;
    let r = invoke(fx.ex.as_ref(), Call::Consolidate).await;
    assert_eq!(r.unwrap(), "merged");
    assert_eq!(fx.stub.count(), 5);
}

// ── Deadline / cancel: no request after the caller gave up ──────────────────

// Real time on purpose: with a paused clock the runtime would advance past the caller's
// deadline while the stub's reply was still in flight.
#[tokio::test]
async fn a_cancelled_call_stops_waiting_and_sends_nothing_further() {
    for backend in backends() {
        let stub = Stub::scripted(script_for(
            backend,
            Call::Consolidate,
            vec![throttle(429, Some("900"))],
        ));
        let fx = fixture(backend, stub, None).await;
        // The caller's deadline fires while the call sleeps on a long Retry-After.
        let r = tokio::time::timeout(
            Duration::from_millis(700),
            invoke(fx.ex.as_ref(), Call::Consolidate),
        )
        .await;
        assert!(
            r.is_err(),
            "{backend:?}: still waiting when the deadline fired"
        );
        assert_eq!(
            fx.stub.count(),
            1,
            "{backend:?}: the throttled attempt was sent"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            fx.stub.count(),
            1,
            "{backend:?}: no request after the deadline"
        );
    }
}
