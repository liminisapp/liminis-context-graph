//! Operator-configurable reply-size ceiling (issue #1034, ADR-1034).
//!
//! `LCG_RESPONSE_MAX_BYTES` is the largest serialized reply, in bytes, any read method may
//! produce. It is the mirror of `LCG_REQUEST_MAX_BYTES` ([`crate::request_limits`], ADR-0293) and
//! shares its grammar ([`crate::size_parse`]) and strict-at-startup model: an invalid or empty
//! value is an error, never a silent fallback.
//!
//! A pageable read that would exceed the ceiling is cut at an item boundary (`truncated: true`
//! plus `next_cursor`); a read that cannot be paged fails with `response_too_large` (`-32007`).
//! See [`crate::read_guard`].

use std::sync::OnceLock;

use crate::error::Error;
use crate::size_parse::parse_size_bytes;

pub const RESPONSE_ENV_VAR: &str = "LCG_RESPONSE_MAX_BYTES";

/// Default reply ceiling: 16 MiB, the same as `LCG_REQUEST_MAX_BYTES`. It is a safety net, not a
/// tuning knob: callers that want smaller replies page (`num_results`) or lower the ceiling.
pub const DEFAULT_RESPONSE_MAX_BYTES: usize = 16 * 1024 * 1024;
/// Upper bound: 2 GiB, as for the request limit.
pub const MAX_ALLOWED_RESPONSE_BYTES: usize = 2 * 1024 * 1024 * 1024;
/// Lower bound: 4 KiB, so the envelope reserve ([`crate::read_guard::reserve_for`]) stays small
/// relative to the ceiling and a page can always carry at least a tiny item.
pub const MIN_ALLOWED_RESPONSE_BYTES: usize = 4 * 1024;

/// Parse a raw `LCG_RESPONSE_MAX_BYTES` value.
pub fn parse_response_max_bytes(raw: &str) -> Result<usize, Error> {
    let n = parse_size_bytes(raw, RESPONSE_ENV_VAR, MAX_ALLOWED_RESPONSE_BYTES, "2GiB")?;
    if n < MIN_ALLOWED_RESPONSE_BYTES {
        return Err(Error::Config(format!(
            "invalid {RESPONSE_ENV_VAR}=\"{raw}\": {n} bytes is below the lower bound of \
             {MIN_ALLOWED_RESPONSE_BYTES} bytes (4KiB); expected a byte count between 4KiB and 2GiB"
        )));
    }
    Ok(n)
}

/// Resolved `LCG_RESPONSE_MAX_BYTES`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResponseLimit {
    pub max_bytes: usize,
    /// True when the value came from the environment rather than the default.
    pub from_env: bool,
}

impl ResponseLimit {
    /// Pure resolution of the raw value (`None` = unset).
    pub fn from_var(raw: Option<&str>) -> Result<Self, Error> {
        match raw {
            None => Ok(Self {
                max_bytes: DEFAULT_RESPONSE_MAX_BYTES,
                from_env: false,
            }),
            Some(r) => Ok(Self {
                max_bytes: parse_response_max_bytes(r)?,
                from_env: true,
            }),
        }
    }

    /// Read from the process environment. An empty value is an error, not "unset".
    pub fn from_env() -> Result<Self, Error> {
        match std::env::var(RESPONSE_ENV_VAR) {
            Ok(v) => Self::from_var(Some(&v)),
            Err(std::env::VarError::NotPresent) => Self::from_var(None),
            Err(std::env::VarError::NotUnicode(v)) => Err(Error::Config(format!(
                "invalid {RESPONSE_ENV_VAR}={v:?}: value is not valid UTF-8"
            ))),
        }
    }

    /// One-line startup-log description.
    pub fn describe(&self) -> String {
        if self.from_env {
            format!(
                "response size ceiling: {} bytes ({RESPONSE_ENV_VAR})",
                self.max_bytes
            )
        } else {
            format!(
                "response size ceiling: {} bytes ({RESPONSE_ENV_VAR} unset)",
                self.max_bytes
            )
        }
    }
}

static INSTALLED: OnceLock<usize> = OnceLock::new();

tokio::task_local! {
    /// A per-task lower ceiling. The standalone MCP backend sets it because `rmcp` emits the
    /// structured result twice on the wire (as structured content and as text), so the wire size
    /// is a multiple of the IPC result size.
    static CEILING_OVERRIDE: usize;
}

/// Install the process-wide reply ceiling (once, from `main`). A second call is ignored.
pub fn install_response_max_bytes(max_bytes: usize) -> bool {
    INSTALLED.set(max_bytes).is_ok()
}

/// The configured ceiling: installed value, or 16 MiB. Ignores any task-local override; this is
/// the value `knowledge_capabilities` reports.
pub fn configured_response_max_bytes() -> usize {
    INSTALLED
        .get()
        .copied()
        .unwrap_or(DEFAULT_RESPONSE_MAX_BYTES)
}

/// The effective ceiling for the current task: the configured value, lowered by any
/// [`with_ceiling_divisor`] scope.
pub fn response_max_bytes() -> usize {
    let configured = configured_response_max_bytes();
    CEILING_OVERRIDE
        .try_with(|v| (*v).min(configured))
        .unwrap_or(configured)
}

/// Floor of an effective (divided) ceiling. Lower than [`MIN_ALLOWED_RESPONSE_BYTES`] on purpose:
/// flooring the divided value at 4 KiB would leave a small configured ceiling (up to about 12 KiB
/// under the standalone MCP backend) undivided, so a page that fills the handler budget would pass
/// the wire check instead of being cut at an item boundary.
pub const MIN_EFFECTIVE_RESPONSE_BYTES: usize = 1024;

/// Run `fut` with the effective ceiling divided by `divisor` (at least 1), floored at
/// [`MIN_EFFECTIVE_RESPONSE_BYTES`].
pub async fn with_ceiling_divisor<F: std::future::Future>(divisor: usize, fut: F) -> F::Output {
    let eff = (configured_response_max_bytes() / divisor.max(1)).max(MIN_EFFECTIVE_RESPONSE_BYTES);
    CEILING_OVERRIDE.scope(eff, fut).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_when_unset() {
        let r = ResponseLimit::from_var(None).unwrap();
        assert_eq!(r.max_bytes, 16 * 1024 * 1024);
        assert!(!r.from_env);
        assert!(r.describe().contains("unset"));
    }

    #[test]
    fn valid_values() {
        assert_eq!(parse_response_max_bytes("4KiB").unwrap(), 4096);
        assert_eq!(parse_response_max_bytes("32MiB").unwrap(), 32 * 1024 * 1024);
        assert_eq!(
            parse_response_max_bytes("2GiB").unwrap(),
            MAX_ALLOWED_RESPONSE_BYTES
        );
        let r = ResponseLimit::from_var(Some("1MiB")).unwrap();
        assert!(r.from_env);
        assert!(r.describe().contains("LCG_RESPONSE_MAX_BYTES)"));
    }

    #[test]
    fn rejects_invalid_values() {
        for bad in [
            "", "  ", "abc", "0", "-1", "+4", "1.5MiB", "4MB", "4mib", "4 MiB", "3GiB", "4095", "1",
        ] {
            let m = parse_response_max_bytes(bad).expect_err(bad).to_string();
            assert!(m.contains("LCG_RESPONSE_MAX_BYTES"), "{bad}: {m}");
        }
        assert!(ResponseLimit::from_var(Some("")).is_err());
    }

    #[tokio::test]
    async fn divisor_scope_lowers_effective_ceiling_only_inside() {
        let configured = configured_response_max_bytes();
        assert_eq!(response_max_bytes(), configured);
        let inside = with_ceiling_divisor(2, async { response_max_bytes() }).await;
        assert_eq!(inside, (configured / 2).max(MIN_EFFECTIVE_RESPONSE_BYTES));
        assert_eq!(response_max_bytes(), configured);
    }

    #[tokio::test]
    async fn divisor_floor_is_below_the_configured_minimum() {
        // A divided ceiling is floored at MIN_EFFECTIVE_RESPONSE_BYTES, not at the 4 KiB
        // configurable minimum, so a small configured ceiling is still divided.
        let configured = configured_response_max_bytes();
        let d = configured / 3000;
        let inside = with_ceiling_divisor(d, async { response_max_bytes() }).await;
        assert!(inside < MIN_ALLOWED_RESPONSE_BYTES, "{inside}");
        assert_eq!(inside, (configured / d).max(MIN_EFFECTIVE_RESPONSE_BYTES));
        let floor = with_ceiling_divisor(usize::MAX, async { response_max_bytes() }).await;
        assert_eq!(floor, MIN_EFFECTIVE_RESPONSE_BYTES);
    }
}
