//! Shared transient-failure retry for every extractor backend (issue #1015, ADR-1015).
//!
//! One policy covers the Anthropic backend and the OpenAI-compatible backend (HTTP and UDS
//! sidecar), and every call type (entity extraction, edge extraction, consolidation, classify,
//! duplicate judging, relation classification):
//!
//! - HTTP 429 and 503 are retried everywhere; 529 is retried on the Anthropic backend.
//! - A request that fails before any HTTP response arrives (refused or reset connection, DNS or
//!   TLS failure, peer closing before the response headers) is retried. A client-side timeout
//!   is never retried (ADR-0040), nor is any failure after a status was received other than
//!   the retryable statuses.
//! - The delay is exponential with jitter ([`backoff_for`]); a `Retry-After` header is a floor.
//! - One attempt budget and one total-backoff budget cover every cause, read per request from
//!   `LCG_EXTRACTION_RETRIES` and `LCG_EXTRACTION_RETRY_MAX_BACKOFF_MS` (warn-and-default).
//!
//! The driver ([`retry_transient`]) sleeps with `tokio::time::sleep`, so cancelling the caller's
//! future (the request deadline / client cancel at every call site) interrupts the wait and no
//! further attempt is made.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::telemetry::{now_ms, TelemetryEvent, TelemetrySink};

/// Environment variable: maximum retries per call (`0` disables retry for every cause).
pub const RETRIES_VAR: &str = "LCG_EXTRACTION_RETRIES";
/// Environment variable: maximum total time one call spends waiting between attempts (ms).
pub const MAX_BACKOFF_VAR: &str = "LCG_EXTRACTION_RETRY_MAX_BACKOFF_MS";

pub const DEFAULT_RETRIES: u32 = 3;
pub const MAX_RETRIES: u32 = 10;
pub const DEFAULT_MAX_BACKOFF_MS: u64 = 30_000;
pub const MAX_MAX_BACKOFF_MS: u64 = 600_000;

/// Base of the exponential backoff: the ceiling of attempt `n` is `BASE_BACKOFF_MS * 2^n`.
const BASE_BACKOFF_MS: u64 = 1_000;

// ── Policy ──────────────────────────────────────────────────────────────────

/// Effective retry settings for one call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub max_total_backoff: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: DEFAULT_RETRIES,
            max_total_backoff: Duration::from_millis(DEFAULT_MAX_BACKOFF_MS),
        }
    }
}

impl RetryPolicy {
    /// Reads both variables from the environment (per call, like `LCG_EXTRACTION_CONCURRENCY`).
    pub fn from_env() -> Self {
        Self::from_raw(
            std::env::var(RETRIES_VAR).ok().as_deref(),
            std::env::var(MAX_BACKOFF_VAR).ok().as_deref(),
        )
    }

    /// Builds the policy from raw variable values. Absent is the default; unparseable (or
    /// negative) is the default with a stderr line naming the variable; otherwise the value
    /// clamped to its range.
    pub fn from_raw(retries: Option<&str>, max_backoff_ms: Option<&str>) -> Self {
        Self {
            max_retries: parse_var(
                RETRIES_VAR,
                retries,
                DEFAULT_RETRIES as u64,
                MAX_RETRIES as u64,
            ) as u32,
            max_total_backoff: Duration::from_millis(parse_var(
                MAX_BACKOFF_VAR,
                max_backoff_ms,
                DEFAULT_MAX_BACKOFF_MS,
                MAX_MAX_BACKOFF_MS,
            )),
        }
    }
}

fn parse_var(name: &str, raw: Option<&str>, default: u64, max: u64) -> u64 {
    match raw {
        None => default,
        Some(v) => match v.trim().parse::<u64>() {
            Ok(n) => n.min(max),
            // An all-digit value too large for `u64` is still "a huge non-negative integer":
            // clamp it to the maximum like any other out-of-range value.
            Err(_) if !v.trim().is_empty() && v.trim().bytes().all(|b| b.is_ascii_digit()) => max,
            Err(_) => {
                eprintln!(
                    "liminis-context-graph: {name}={v:?} is not a non-negative integer; \
                     using default {default}"
                );
                default
            }
        },
    }
}

// ── Pure helpers ────────────────────────────────────────────────────────────

/// Parses a `Retry-After` value (RFC 9110 §10.2.3): delta-seconds or an HTTP-date. Zero,
/// negative, malformed and past values are `None` (the caller falls back to computed backoff).
pub fn parse_retry_after(raw: &str, now: DateTime<Utc>) -> Option<Duration> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.bytes().all(|b| b.is_ascii_digit()) {
        let secs: u64 = raw.parse().ok()?;
        return (secs > 0).then(|| Duration::from_secs(secs));
    }
    // IMF-fixdate ("Sun, 06 Nov 1994 08:49:37 GMT") is RFC 2822 with a `GMT` zone.
    let when = DateTime::parse_from_rfc2822(raw).ok()?.with_timezone(&Utc);
    let delta = when.signed_duration_since(now);
    if delta <= chrono::Duration::zero() {
        return None;
    }
    delta.to_std().ok()
}

/// Reads and parses a `Retry-After` header from a response header map.
pub fn retry_after_from_headers(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let v = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    parse_retry_after(v, Utc::now())
}

/// The wait before retry number `retries_done + 1`.
///
/// The computed backoff has ceiling `1 s * 2^retries_done` and is jittered uniformly in
/// `[ceiling/2, ceiling]` (the ADR-0808 shape; `unit` is a number in `[0, 1]`). A `Retry-After`
/// is a floor: `max(retry_after, jittered)`, plus up to `ceiling/4` of extra jitter so that
/// concurrent callers given an identical `Retry-After` do not retry at the same instant. The
/// result is clamped to `remaining`, the unspent part of the total-backoff budget.
pub fn backoff_for(
    retries_done: u32,
    retry_after: Option<Duration>,
    remaining: Duration,
    unit: f64,
) -> Duration {
    let unit = unit.clamp(0.0, 1.0);
    let exp = retries_done.min(20);
    let ceiling = Duration::from_millis(BASE_BACKOFF_MS.saturating_mul(1u64 << exp));
    let half = ceiling / 2;
    let jittered = half + (ceiling - half).mul_f64(unit);
    let wait = match retry_after {
        // `ra` comes from a remote header and may be arbitrarily large: clamp it to the budget
        // before adding, so the addition cannot overflow `Duration` (which panics).
        Some(ra) => ra.min(remaining).max(jittered) + (ceiling / 4).mul_f64(unit),
        None => jittered,
    };
    wait.min(remaining)
}

fn random_unit() -> f64 {
    (uuid::Uuid::new_v4().as_u128() >> 75) as f64 / (1u128 << 53) as f64
}

/// Whether a failed `reqwest` send is a pre-response *transport* failure: no HTTP status was
/// received and it is not a client-side timeout (FR-018, FR-020). `is_timeout()` is checked
/// first; builder errors are never transient.
pub fn is_transport_failure(e: &reqwest::Error) -> bool {
    !e.is_timeout() && !e.is_builder() && (e.is_connect() || e.is_request())
}

// ── Driver ──────────────────────────────────────────────────────────────────

/// Why an attempt is worth retrying.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// A retryable HTTP status (429, 503, or 529 on Anthropic).
    Status(u16),
    /// A failure before any HTTP response arrived.
    Transport,
}

impl Cause {
    fn reason(self) -> &'static str {
        match self {
            Cause::Status(_) => "rate_limited",
            Cause::Transport => "transport",
        }
    }

    fn status(self) -> Option<u16> {
        match self {
            Cause::Status(s) => Some(s),
            Cause::Transport => None,
        }
    }
}

/// A classified retryable failure, optionally carrying the server's `Retry-After`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retryable {
    pub cause: Cause,
    pub retry_after: Option<Duration>,
}

/// Status retryability: 429 and 503 everywhere; 529 on the Anthropic backend (FR-003, FR-004).
pub fn is_retryable_status(status: u16, anthropic: bool) -> bool {
    matches!(status, 429 | 503) || (anthropic && status == 529)
}

/// Where a retry event is attributed: the call type and the backend.
#[derive(Clone)]
pub struct RetryCtx {
    pub sink: Arc<dyn TelemetrySink>,
    /// `extract_entities`, `extract_edges`, `consolidate_summary`, `judge_duplicates`,
    /// `classify_entities` or `classify_relations`.
    pub call: &'static str,
    /// `anthropic`, `oai_http` or `oai_uds`.
    pub backend: &'static str,
}

impl RetryCtx {
    fn emit(&self, cause: Cause, outcome: &'static str, attempt: u32, delay: Duration) {
        self.sink.emit(TelemetryEvent::LlmRetry {
            ts_ms: now_ms(),
            call: self.call.to_string(),
            backend: self.backend.to_string(),
            reason: cause.reason().to_string(),
            status: cause.status(),
            outcome: outcome.to_string(),
            attempt,
            delay_ms: delay.as_millis() as u64,
        });
    }
}

/// A call that failed for good: the last error, plus how many retries were made first (so the
/// caller can say "after N retries" when it is nonzero, FR-021).
#[derive(Debug)]
pub struct RetryFailure<E> {
    pub err: E,
    pub retries: u32,
}

/// Runs `op`, retrying while `classify` reports the error retryable and the attempt and
/// total-backoff budgets allow it. Emits a `llm_retry` event per retry and per give-up (a
/// give-up is emitted only for a retryable cause that ran out of budget). Never emits token
/// usage: that happens only on a parsed success, after this returns.
pub async fn retry_transient<T, E, F, Fut>(
    policy: RetryPolicy,
    ctx: &RetryCtx,
    mut op: F,
    classify: impl Fn(&E) -> Option<Retryable>,
) -> Result<T, RetryFailure<E>>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    retry_transient_with(policy, ctx, &mut op, &classify, random_unit).await
}

async fn retry_transient_with<T, E, F, Fut>(
    policy: RetryPolicy,
    ctx: &RetryCtx,
    op: &mut F,
    classify: &impl Fn(&E) -> Option<Retryable>,
    mut unit: impl FnMut() -> f64,
) -> Result<T, RetryFailure<E>>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    let mut retries = 0u32;
    let mut slept = Duration::ZERO;
    loop {
        let err = match op().await {
            Ok(v) => return Ok(v),
            Err(e) => e,
        };
        let Some(r) = classify(&err) else {
            return Err(RetryFailure { err, retries });
        };
        let remaining = policy.max_total_backoff.saturating_sub(slept);
        if retries >= policy.max_retries || remaining.is_zero() {
            // Even with retry disabled this is a throttled call that failed: report it, so the
            // operator can still see that the backend is throttling.
            ctx.emit(r.cause, "give_up", retries, Duration::ZERO);
            return Err(RetryFailure { err, retries });
        }
        let delay = backoff_for(retries, r.retry_after, remaining, unit());
        ctx.emit(r.cause, "retry", retries + 1, delay);
        tokio::time::sleep(delay).await;
        slept += delay;
        retries += 1;
    }
}

/// Formats the suffix appended to a final error after retries were made (FR-021).
pub fn retries_suffix(retries: u32) -> String {
    match retries {
        0 => String::new(),
        1 => " (after 1 retry)".to_string(),
        n => format!(" (after {n} retries)"),
    }
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    // #1021 / ADR-1021: the paused-time tests below need tokio's `test-util`, which is a cargo
    // feature (`paused-time-tests`) rather than a dev-dependency so it cannot change the test
    // build's feature set. Without it they compile out and helpers used only by them are unused.
    #![cfg_attr(not(feature = "paused-time-tests"), allow(dead_code, unused_imports))]

    #[cfg(not(feature = "paused-time-tests"))]
    #[test]
    #[ignore = "paused-time tests need --features paused-time-tests (scripts/cargo-test-all.sh)"]
    fn paused_time_tests_need_the_feature() {}

    use super::*;
    use crate::telemetry::TelemetrySink;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Capture(Mutex<Vec<serde_json::Value>>);
    impl TelemetrySink for Capture {
        fn emit(&self, event: TelemetryEvent) {
            self.0
                .lock()
                .unwrap()
                .push(serde_json::to_value(&event).unwrap());
        }
    }

    fn ctx() -> (RetryCtx, Arc<Capture>) {
        let cap = Arc::new(Capture::default());
        (
            RetryCtx {
                sink: cap.clone(),
                call: "extract_entities",
                backend: "oai_http",
            },
            cap,
        )
    }

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-03T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    // ── policy ──

    #[test]
    fn policy_defaults_and_values() {
        assert_eq!(RetryPolicy::from_raw(None, None), RetryPolicy::default());
        let p = RetryPolicy::from_raw(Some("5"), Some("1500"));
        assert_eq!(p.max_retries, 5);
        assert_eq!(p.max_total_backoff, Duration::from_millis(1500));
        assert_eq!(RetryPolicy::from_raw(Some("0"), None).max_retries, 0);
    }

    #[test]
    fn policy_clamps_and_falls_back() {
        let p = RetryPolicy::from_raw(Some("999"), Some("99999999"));
        assert_eq!(p.max_retries, MAX_RETRIES);
        assert_eq!(
            p.max_total_backoff,
            Duration::from_millis(MAX_MAX_BACKOFF_MS)
        );
        assert_eq!(
            RetryPolicy::from_raw(Some("abc"), Some("-5")),
            RetryPolicy::default()
        );
        // Beyond u64 still clamps to the maximum (it is not "unparseable").
        let huge = RetryPolicy::from_raw(
            Some("99999999999999999999999"),
            Some("99999999999999999999"),
        );
        assert_eq!(huge.max_retries, MAX_RETRIES);
        assert_eq!(
            huge.max_total_backoff,
            Duration::from_millis(MAX_MAX_BACKOFF_MS)
        );
    }

    // ── Retry-After ──

    #[test]
    fn retry_after_delta_seconds() {
        assert_eq!(parse_retry_after("3", now()), Some(Duration::from_secs(3)));
        assert_eq!(
            parse_retry_after(" 7 ", now()),
            Some(Duration::from_secs(7))
        );
        assert_eq!(parse_retry_after("0", now()), None);
        assert_eq!(parse_retry_after("-4", now()), None);
        assert_eq!(parse_retry_after("1.5", now()), None);
        assert_eq!(parse_retry_after("soon", now()), None);
        assert_eq!(parse_retry_after("", now()), None);
    }

    #[test]
    fn retry_after_http_date() {
        let future = "Thu, 03 Dec 2026 12:00:10 GMT";
        assert_eq!(
            parse_retry_after(future, now()),
            Some(Duration::from_secs(10))
        );
        let past = "Thu, 03 Dec 2026 11:00:00 GMT";
        assert_eq!(parse_retry_after(past, now()), None);
        assert_eq!(parse_retry_after("Thu, 99 Foo 2026", now()), None);
    }

    // ── backoff ──

    #[test]
    fn backoff_is_exponential_and_jittered() {
        let big = Duration::from_secs(600);
        assert_eq!(backoff_for(0, None, big, 0.0), Duration::from_millis(500));
        assert_eq!(backoff_for(0, None, big, 1.0), Duration::from_millis(1000));
        assert_eq!(backoff_for(1, None, big, 1.0), Duration::from_millis(2000));
        assert_eq!(backoff_for(2, None, big, 0.0), Duration::from_millis(2000));
        assert_eq!(backoff_for(2, None, big, 1.0), Duration::from_millis(4000));
    }

    #[test]
    fn retry_after_is_a_floor_with_jitter() {
        let big = Duration::from_secs(600);
        let ra = Some(Duration::from_secs(5));
        let lo = backoff_for(0, ra, big, 0.0);
        let hi = backoff_for(0, ra, big, 1.0);
        assert_eq!(lo, Duration::from_secs(5));
        assert!(hi > lo, "identical Retry-After must still be jittered");
        assert!(hi <= Duration::from_millis(5250));
        // A Retry-After smaller than the computed backoff does not shorten it.
        let short = Some(Duration::from_millis(100));
        assert_eq!(backoff_for(2, short, big, 0.0), Duration::from_millis(2000));
    }

    #[test]
    fn backoff_clamped_to_remaining_budget() {
        let ra = Some(Duration::from_secs(120));
        assert_eq!(
            backoff_for(0, ra, Duration::from_secs(30), 0.5),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn huge_retry_after_does_not_overflow() {
        let remaining = Duration::from_secs(30);
        for secs in [u64::MAX, u64::MAX - 1, u64::MAX / 2] {
            let ra = Some(Duration::from_secs(secs));
            for unit in [0.0, 0.5, 1.0] {
                for retries_done in [0, 3, 25] {
                    assert_eq!(backoff_for(retries_done, ra, remaining, unit), remaining);
                }
            }
        }
        // The same value arrives through the header parser.
        let parsed = parse_retry_after("18446744073709551615", Utc::now());
        assert_eq!(
            backoff_for(0, parsed, remaining, 1.0),
            remaining,
            "u64::MAX seconds must clamp to the budget, not panic"
        );
    }

    // ── driver (paused clock) ──

    #[derive(Debug, PartialEq)]
    enum E {
        Status(u16, Option<Duration>),
        Transport,
        Fatal,
    }

    fn classify(e: &E) -> Option<Retryable> {
        match e {
            E::Status(s, ra) => Some(Retryable {
                cause: Cause::Status(*s),
                retry_after: *ra,
            }),
            E::Transport => Some(Retryable {
                cause: Cause::Transport,
                retry_after: None,
            }),
            E::Fatal => None,
        }
    }

    async fn run(
        policy: RetryPolicy,
        script: Vec<Result<u32, E>>,
    ) -> (Result<u32, RetryFailure<E>>, usize, Arc<Capture>) {
        let (ctx, cap) = ctx();
        let calls = std::cell::Cell::new(0usize);
        let script = std::cell::RefCell::new(script.into_iter());
        let mut op = || {
            calls.set(calls.get() + 1);
            let next = script.borrow_mut().next().expect("script exhausted");
            async move { next }
        };
        let r = retry_transient_with(policy, &ctx, &mut op, &classify, || 0.5).await;
        (r, calls.get(), cap)
    }

    #[test]
    fn retryable_statuses() {
        assert!(is_retryable_status(429, false));
        assert!(is_retryable_status(503, false));
        assert!(!is_retryable_status(529, false));
        assert!(is_retryable_status(529, true));
        for s in [400, 401, 403, 404, 422, 500, 502, 504] {
            assert!(!is_retryable_status(s, true), "{s}");
        }
    }

    #[test]
    fn suffix_text() {
        assert_eq!(retries_suffix(0), "");
        assert_eq!(retries_suffix(1), " (after 1 retry)");
        assert_eq!(retries_suffix(3), " (after 3 retries)");
    }

    /// Tests that need tokio's paused clock (`start_paused`), grouped so `scripts/cargo-test-all.sh
    /// --only=paused` selects exactly them with the `::paused_time::` filter (#1058).
    #[cfg(feature = "paused-time-tests")]
    mod paused_time {
        use super::*;

        #[tokio::test(start_paused = true)]
        async fn retries_429_then_succeeds() {
            let (r, calls, cap) = run(
                RetryPolicy::default(),
                vec![Err(E::Status(429, None)), Ok(7)],
            )
            .await;
            assert_eq!(r.unwrap(), 7);
            assert_eq!(calls, 2);
            let ev = cap.0.lock().unwrap();
            assert_eq!(ev.len(), 1);
            assert_eq!(ev[0]["type"], "llm_retry");
            assert_eq!(ev[0]["outcome"], "retry");
            assert_eq!(ev[0]["reason"], "rate_limited");
            assert_eq!(ev[0]["status"], 429);
            assert_eq!(ev[0]["call"], "extract_entities");
        }

        #[tokio::test(start_paused = true)]
        async fn gives_up_after_max_retries() {
            let (r, calls, cap) = run(
                RetryPolicy::default(),
                vec![
                    Err(E::Status(429, None)),
                    Err(E::Status(429, None)),
                    Err(E::Status(429, None)),
                    Err(E::Status(429, None)),
                ],
            )
            .await;
            let f = r.unwrap_err();
            assert_eq!(f.retries, 3);
            assert_eq!(f.err, E::Status(429, None));
            assert_eq!(calls, 4);
            let ev = cap.0.lock().unwrap();
            assert_eq!(ev.iter().filter(|e| e["outcome"] == "retry").count(), 3);
            assert_eq!(ev.last().unwrap()["outcome"], "give_up");
            assert_eq!(ev.last().unwrap()["status"], 429);
        }

        #[tokio::test(start_paused = true)]
        async fn zero_retries_fails_at_once() {
            let policy = RetryPolicy {
                max_retries: 0,
                ..RetryPolicy::default()
            };
            let (r, calls, _) = run(policy, vec![Err(E::Status(429, None))]).await;
            assert_eq!(r.unwrap_err().retries, 0);
            assert_eq!(calls, 1);
            let (r, calls, _) = run(policy, vec![Err(E::Transport)]).await;
            assert_eq!(r.unwrap_err().retries, 0);
            assert_eq!(calls, 1);
        }

        #[tokio::test(start_paused = true)]
        async fn non_retryable_fails_at_once() {
            let (r, calls, cap) = run(RetryPolicy::default(), vec![Err(E::Fatal)]).await;
            assert_eq!(r.unwrap_err().err, E::Fatal);
            assert_eq!(calls, 1);
            assert!(cap.0.lock().unwrap().is_empty());
        }

        #[tokio::test(start_paused = true)]
        async fn mixed_causes_share_one_budget() {
            let (r, calls, cap) = run(
                RetryPolicy::default(),
                vec![
                    Err(E::Transport),
                    Err(E::Status(503, None)),
                    Err(E::Transport),
                    Err(E::Status(429, None)),
                ],
            )
            .await;
            assert_eq!(r.unwrap_err().retries, 3);
            assert_eq!(calls, 4);
            let ev = cap.0.lock().unwrap();
            assert_eq!(ev[0]["reason"], "transport");
            assert!(ev[0]["status"].is_null());
            assert_eq!(ev[1]["reason"], "rate_limited");
            assert_eq!(ev[3]["outcome"], "give_up");
        }

        #[tokio::test(start_paused = true)]
        async fn waits_at_least_retry_after_and_clamps_to_budget() {
            let start = tokio::time::Instant::now();
            let (r, _, _) = run(
                RetryPolicy::default(),
                vec![Err(E::Status(429, Some(Duration::from_secs(5)))), Ok(1)],
            )
            .await;
            assert_eq!(r.unwrap(), 1);
            assert!(start.elapsed() >= Duration::from_secs(5));

            // A Retry-After beyond the budget waits no longer than the budget.
            let policy = RetryPolicy {
                max_retries: 3,
                max_total_backoff: Duration::from_secs(10),
            };
            let start = tokio::time::Instant::now();
            let (r, _, _) = run(
                policy,
                vec![Err(E::Status(429, Some(Duration::from_secs(900)))), Ok(1)],
            )
            .await;
            assert_eq!(r.unwrap(), 1);
            assert_eq!(start.elapsed(), Duration::from_secs(10));
        }

        #[tokio::test(start_paused = true)]
        async fn total_backoff_budget_bounds_retries() {
            let policy = RetryPolicy {
                max_retries: 10,
                max_total_backoff: Duration::from_secs(3),
            };
            let start = tokio::time::Instant::now();
            let script = (0..11).map(|_| Err(E::Transport)).collect();
            let (r, calls, _) = run(policy, script).await;
            assert!(r.is_err());
            assert!(start.elapsed() <= Duration::from_secs(3));
            assert!(calls < 11);
        }

        #[tokio::test(start_paused = true)]
        async fn dropping_the_future_mid_sleep_stops_retrying() {
            let (ctx, _cap) = ctx();
            let calls = std::cell::Cell::new(0usize);
            let mut op = || {
                calls.set(calls.get() + 1);
                async { Err::<u32, E>(E::Status(429, Some(Duration::from_secs(20)))) }
            };
            let fut =
                retry_transient_with(RetryPolicy::default(), &ctx, &mut op, &classify, || 0.5);
            let timed = tokio::time::timeout(Duration::from_secs(2), fut).await;
            assert!(timed.is_err(), "the call was still sleeping when cancelled");
            tokio::time::sleep(Duration::from_secs(60)).await;
            assert_eq!(calls.get(), 1, "no attempt after cancellation");
        }
    }
}
