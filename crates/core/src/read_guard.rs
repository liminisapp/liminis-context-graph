//! Reply-size guard helpers (issue #1034, ADR-1034).
//!
//! Two layers share the ceiling from [`crate::response_limits`]:
//!
//! 1. **Handler budgeting.** A pageable read measures its items with [`fit_prefix`] and keeps the
//!    longest prefix that fits, so it can cut at an item boundary and mint a cursor that
//!    continues from the cut.
//! 2. **Backstop.** [`check_reply`] measures the full serialized JSON-RPC response of a read-only
//!    method in `dispatch_inner` and refuses an oversized one with `response_too_large`.
//!
//! Measuring serializes into a counting writer that aborts once the limit is passed, so no buffer
//! is allocated and the cost is bounded by the ceiling.

use serde::Serialize;
use serde_json::Value;

use crate::error::Error;
use crate::response_limits::{response_max_bytes, RESPONSE_ENV_VAR};

/// JSON-RPC error code of `response_too_large`; `error.data.reason` is the discriminator.
pub const RESPONSE_TOO_LARGE_CODE: i32 = -32007;

/// An `io::Write` that counts bytes and fails once more than `limit` have been written.
struct CountingWriter {
    n: usize,
    limit: usize,
}

impl std::io::Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.n += buf.len();
        if self.n > self.limit {
            return Err(std::io::Error::other("size limit passed"));
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Serialized size of `v` in bytes: `Ok(len)` when `len <= limit`, `Err(n)` with `n > limit`
/// (a lower bound of the true size) otherwise.
pub fn serialized_len<T: Serialize + ?Sized>(v: &T, limit: usize) -> Result<usize, usize> {
    let mut w = CountingWriter { n: 0, limit };
    match serde_json::to_writer(&mut w, v) {
        Ok(()) => Ok(w.n),
        Err(_) => Err(w.n.max(limit.saturating_add(1))),
    }
}

/// Bytes held back from the ceiling for what the handler cannot see: the JSON-RPC envelope,
/// `warnings`, and keys added after the handler returns.
pub fn reserve_for(ceiling: usize) -> usize {
    (ceiling / 4).min(2048)
}

/// Build the `response_too_large` error for `method`.
///
/// `limit_bytes` is the configured ceiling (the value of `LCG_RESPONSE_MAX_BYTES`, as
/// `knowledge_capabilities` reports it). When `ceiling` is the task-local effective ceiling of a
/// standalone MCP call, which is lower to leave room for the wire encoding, the error says so in
/// its message rather than reporting a number that matches neither the setting nor capabilities.
pub fn too_large(method: &str, ceiling: usize, actual: usize, hint: &str) -> Error {
    let configured = crate::response_limits::configured_response_max_bytes();
    let (limit, effective_note) = if ceiling == response_max_bytes() && ceiling != configured {
        (
            configured,
            format!(
                "; this call's effective limit is {ceiling} bytes, because a standalone MCP \
                 result is sent twice on the wire"
            ),
        )
    } else {
        (ceiling, String::new())
    };
    Error::ResponseTooLarge {
        method: method.to_string(),
        limit_bytes: limit,
        actual_bytes: actual,
        setting: RESPONSE_ENV_VAR,
        hint: if hint.is_empty() {
            effective_note
        } else {
            format!("; {hint}{effective_note}")
        },
    }
}

/// Result of [`fit_prefix`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fit {
    /// How many leading items fit.
    pub count: usize,
    /// True when `count < items.len()`: the page is cut by the ceiling.
    pub truncated: bool,
}

/// Keep the longest prefix of `items` whose serialization fits in the ceiling, given
/// `fixed_overhead` bytes of non-item reply (the other keys, the cursor). Fails with
/// `response_too_large` when the first item does not fit on its own, since an empty page would
/// never advance (FR-015).
pub fn fit_prefix(method: &str, items: &[Value], fixed_overhead: usize) -> Result<Fit, Error> {
    fit_prefix_with(method, items, fixed_overhead, response_max_bytes())
}

/// [`fit_prefix`] against an explicit ceiling (testable without process state).
pub fn fit_prefix_with(
    method: &str,
    items: &[Value],
    fixed_overhead: usize,
    ceiling: usize,
) -> Result<Fit, Error> {
    fit_prefix_iter_with(method, items.iter(), fixed_overhead, ceiling)
}

/// [`fit_prefix`] over borrowed items that are not stored as one `&[Value]` (for example
/// `Arc<Value>` entries), so the caller can size a page without copying it first.
pub fn fit_prefix_iter<'a>(
    method: &str,
    items: impl ExactSizeIterator<Item = &'a Value>,
    fixed_overhead: usize,
) -> Result<Fit, Error> {
    fit_prefix_iter_with(method, items, fixed_overhead, response_max_bytes())
}

fn fit_prefix_iter_with<'a>(
    method: &str,
    items: impl ExactSizeIterator<Item = &'a Value>,
    fixed_overhead: usize,
    ceiling: usize,
) -> Result<Fit, Error> {
    let budget = ceiling
        .saturating_sub(reserve_for(ceiling))
        .saturating_sub(fixed_overhead);
    let total = items.len();
    let mut used = 0usize;
    for (i, item) in items.enumerate() {
        // Each item costs its own length plus one separating comma.
        let remaining = budget.saturating_sub(used).saturating_sub(1);
        match serialized_len(item, remaining) {
            Ok(len) => used += len + 1,
            Err(_) => {
                if i == 0 {
                    let actual = serialized_len(item, usize::MAX).unwrap_or(budget + 1);
                    return Err(too_large(
                        method,
                        ceiling,
                        actual + fixed_overhead,
                        "a single item is larger than the limit; raise it",
                    ));
                }
                return Ok(Fit {
                    count: i,
                    truncated: true,
                });
            }
        }
    }
    Ok(Fit {
        count: total,
        truncated: false,
    })
}

/// For replies whose size is not a sum over items (a page whose nodes depend on which edges it
/// keeps, a walk with hop headers): the largest `k <= n` for which `build(k)` serializes within
/// the ceiling, found by binary search (the size is monotone in `k`). Fails with
/// `response_too_large` when not even one item fits.
pub fn fit_count(
    method: &str,
    n: usize,
    fixed_overhead: usize,
    build: impl Fn(usize) -> Value,
) -> Result<Fit, Error> {
    fit_count_with(method, n, fixed_overhead, response_max_bytes(), build)
}

/// [`fit_count`] against an explicit ceiling.
pub fn fit_count_with(
    method: &str,
    n: usize,
    fixed_overhead: usize,
    ceiling: usize,
    build: impl Fn(usize) -> Value,
) -> Result<Fit, Error> {
    let budget = ceiling
        .saturating_sub(reserve_for(ceiling))
        .saturating_sub(fixed_overhead);
    let fits = |k: usize| serialized_len(&build(k), budget).is_ok();
    if fits(n) {
        return Ok(Fit {
            count: n,
            truncated: false,
        });
    }
    let (mut lo, mut hi) = (0usize, n);
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    if lo == 0 {
        let actual = serialized_len(&build(1.min(n)), usize::MAX).unwrap_or(budget + 1);
        return Err(too_large(
            method,
            ceiling,
            actual + fixed_overhead,
            "a single item is larger than the limit; raise it",
        ));
    }
    Ok(Fit {
        count: lo,
        truncated: true,
    })
}

/// Whether `method` is classified read-only (the only methods the backstop applies to: failing a
/// write after it committed would report a false failure).
pub fn is_read_only(method: &str) -> bool {
    matches!(
        crate::write_policy::classify(method),
        Some(crate::write_policy::WriteClass::ReadOnly)
    )
}

/// The backstop: `Err` when the serialized `resp` for read-only `method` exceeds the ceiling.
pub fn check_reply(method: &str, resp: &crate::ipc::IpcResponse) -> Result<(), Error> {
    if !is_read_only(method) {
        return Ok(());
    }
    // The counting writer aborts once the ceiling is passed, so this costs at most one bounded
    // serialization per read-only reply (the handler's own measuring is a separate pass).
    let ceiling = response_max_bytes();
    match serialized_len(resp, ceiling) {
        Ok(_) => Ok(()),
        Err(n) => {
            let actual = serialized_len(resp, usize::MAX).unwrap_or(n);
            Err(too_large(
                method,
                ceiling,
                actual,
                "this read cannot be paged; narrow it (fewer groups, a smaller num_results or \
                 a `fields` projection) or raise the limit",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn too_large_reports_the_configured_limit_inside_a_divisor_scope() {
        let configured = crate::response_limits::configured_response_max_bytes();
        let plain = too_large("m", response_max_bytes(), 9, "");
        assert!(matches!(
            plain,
            Error::ResponseTooLarge { limit_bytes, .. } if limit_bytes == configured
        ));
        let inside = crate::response_limits::with_ceiling_divisor(4, async {
            too_large("m", response_max_bytes(), 9, "")
        })
        .await;
        match &inside {
            Error::ResponseTooLarge { limit_bytes, .. } => assert_eq!(*limit_bytes, configured),
            other => panic!("{other:?}"),
        }
        let msg = inside.to_string();
        assert!(msg.contains(&format!("{}-byte limit", configured)), "{msg}");
        assert!(
            msg.contains(&format!("effective limit is {}", configured / 4)),
            "{msg}"
        );
    }

    #[test]
    fn serialized_len_counts_and_aborts() {
        let v = json!({"a": "xxxxxxxxxx"});
        let exact = serde_json::to_string(&v).unwrap().len();
        assert_eq!(serialized_len(&v, exact), Ok(exact));
        assert!(serialized_len(&v, exact - 1).is_err());
    }

    #[test]
    fn fit_prefix_cuts_at_item_boundary() {
        let items: Vec<Value> = (0..10)
            .map(|i| json!({"k": format!("item-{i:04}")}))
            .collect();
        let one = serde_json::to_string(&items[0]).unwrap().len() + 1;
        // ceiling large enough for exactly 3 items after the reserve.
        let ceiling = 4096;
        let overhead = ceiling - reserve_for(ceiling) - one * 3;
        let fit = fit_prefix_with("m", &items, overhead, ceiling).unwrap();
        assert_eq!(
            fit,
            Fit {
                count: 3,
                truncated: true
            }
        );
        let all = fit_prefix_with("m", &items, 0, ceiling).unwrap();
        assert_eq!(
            all,
            Fit {
                count: 10,
                truncated: false
            }
        );
    }

    #[test]
    fn fit_prefix_single_oversize_item_fails() {
        let items = vec![json!({"k": "y".repeat(5000)})];
        let e = fit_prefix_with("knowledge_x", &items, 0, 4096).unwrap_err();
        match e {
            Error::ResponseTooLarge {
                method,
                limit_bytes,
                setting,
                ..
            } => {
                assert_eq!(method, "knowledge_x");
                assert_eq!(limit_bytes, 4096);
                assert_eq!(setting, "LCG_RESPONSE_MAX_BYTES");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn fit_count_finds_the_largest_fitting_k() {
        // Reply size grows by ~20 bytes per item.
        let build = |k: usize| json!({"items": (0..k).map(|i| format!("item-{i:012}")).collect::<Vec<_>>()});
        let ceiling = 4096;
        let all = fit_count_with("m", 10, 0, ceiling, build).unwrap();
        assert_eq!(
            all,
            Fit {
                count: 10,
                truncated: false
            }
        );
        let cut = fit_count_with("m", 1000, 0, ceiling, build).unwrap();
        assert!(
            cut.truncated && cut.count > 100 && cut.count < 1000,
            "{cut:?}"
        );
        let budget = ceiling - reserve_for(ceiling);
        assert!(serialized_len(&build(cut.count), budget).is_ok());
        assert!(serialized_len(&build(cut.count + 1), budget).is_err());
        // Not even one fits.
        let e =
            fit_count_with("m", 3, 0, 4096, |k| json!({"x": "y".repeat(5000 * k)})).unwrap_err();
        assert!(matches!(e, Error::ResponseTooLarge { .. }));
    }

    #[test]
    fn fit_prefix_empty_is_ok() {
        let fit = fit_prefix_with("m", &[], 0, 4096).unwrap();
        assert_eq!(
            fit,
            Fit {
                count: 0,
                truncated: false
            }
        );
    }
}
