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
pub fn too_large(method: &str, ceiling: usize, actual: usize, hint: &str) -> Error {
    Error::ResponseTooLarge {
        method: method.to_string(),
        limit_bytes: ceiling,
        actual_bytes: actual,
        setting: RESPONSE_ENV_VAR,
        hint: if hint.is_empty() {
            String::new()
        } else {
            format!("; {hint}")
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
    let budget = ceiling
        .saturating_sub(reserve_for(ceiling))
        .saturating_sub(fixed_overhead);
    let mut used = 0usize;
    for (i, item) in items.iter().enumerate() {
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
        count: items.len(),
        truncated: false,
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
    // A small fixed-size reply can never be near the ceiling; skip serializing when the
    // payload is trivially small.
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
