//! Shared `max_tokens` policy for extraction calls (#307 FR-001/FR-002/FR-003/FR-006).
//!
//! Replaces the four `INITIAL_MAX_TOKENS: u32 = 8192` constants that used to be hardcoded,
//! identically, at each Anthropic/OAI-compatible entity/edge call site. The output budget now
//! scales with input size (FR-002) instead of being a single uniform default that binds
//! hardest exactly where content is densest, and it uses one ceiling shared across providers
//! and call types (FR-006) — the ceiling's job is to stop genuine non-termination, not to
//! optimize spend, so it is deliberately generous rather than tight (see ADR-0307).

/// Which half of a chunk's extraction this call is for. Edge prompts are larger (the ontology
/// alone adds +1,734 chars per the issue) and edge output is typically denser than entity
/// output for the same input, so edges get a higher per-byte ratio — the ceiling itself stays
/// uniform across both (FR-006 governs providers, not call types).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtractionCallType {
    Entities,
    Edges,
}

/// Floor: the minimum initial budget regardless of how small the input is. Compiled-in, not
/// configurable — FR-003 only requires the ceiling to be tunable.
pub const MAX_TOKENS_FLOOR: u32 = 4_096;

/// Default ceiling, overridable via `LCG_EXTRACTION_MAX_TOKENS_CEILING` (FR-003). Sized well
/// above plausible legitimate need (the corpus max chunk needs ~25K tokens for edges) so it
/// catches genuine non-termination — e.g. the observed gemma-4 case, a full 8,192 tokens
/// generated from a 1,500-char input — rather than trimming well-behaved responses.
pub const MAX_TOKENS_CEILING_DEFAULT: u32 = 32_768;

const ENTITY_TOKENS_PER_INPUT_BYTE: f64 = 1.0;
const EDGE_TOKENS_PER_INPUT_BYTE: f64 = 1.5;

/// Resolves the uniform ceiling from `LCG_EXTRACTION_MAX_TOKENS_CEILING`, falling back to
/// [`MAX_TOKENS_CEILING_DEFAULT`] on an absent or invalid value (soft fallback + warn, matching
/// the WAL-knobs precedent in `app_state.rs` — env is re-read per call rather than cached, since
/// the cost is negligible next to the network round-trip it precedes).
pub fn resolve_max_tokens_ceiling() -> u32 {
    std::env::var("LCG_EXTRACTION_MAX_TOKENS_CEILING")
        .ok()
        .and_then(|v| match v.parse::<u32>() {
            Ok(parsed) if parsed >= MAX_TOKENS_FLOOR => Some(parsed),
            Ok(parsed) => {
                eprintln!(
                    "liminis-context-graph: LCG_EXTRACTION_MAX_TOKENS_CEILING={parsed} is below \
                     the {MAX_TOKENS_FLOOR}-token floor; using default {MAX_TOKENS_CEILING_DEFAULT}"
                );
                None
            }
            Err(_) => {
                eprintln!(
                    "liminis-context-graph: LCG_EXTRACTION_MAX_TOKENS_CEILING={v:?} is not a \
                     valid u32; using default {MAX_TOKENS_CEILING_DEFAULT}"
                );
                None
            }
        })
        .unwrap_or(MAX_TOKENS_CEILING_DEFAULT)
}

/// Computes the initial `max_tokens` budget for a call: `clamp(chunk_len_bytes * ratio, FLOOR,
/// ceiling)`, where `ratio` depends on `call_type` (FR-002).
pub fn compute_initial_max_tokens(
    chunk_len_bytes: usize,
    call_type: ExtractionCallType,
    ceiling: u32,
) -> u32 {
    let ratio = match call_type {
        ExtractionCallType::Entities => ENTITY_TOKENS_PER_INPUT_BYTE,
        ExtractionCallType::Edges => EDGE_TOKENS_PER_INPUT_BYTE,
    };
    let scaled = (chunk_len_bytes as f64 * ratio).round();
    let scaled = if scaled.is_finite() {
        scaled.clamp(0.0, u32::MAX as f64) as u32
    } else {
        u32::MAX
    };
    // A ceiling below the floor would make `u32::clamp`'s min > max invariant panic; treat the
    // floor as authoritative in that case rather than trusting an out-of-range caller-supplied
    // ceiling (`resolve_max_tokens_ceiling` already rejects such values, but this function takes
    // `ceiling` directly and must not panic regardless of what its caller passes).
    let effective_ceiling = ceiling.max(MAX_TOKENS_FLOOR);
    scaled.clamp(MAX_TOKENS_FLOOR, effective_ceiling)
}

/// Computes the next `max_tokens` value for the existing one-shot doubling retry, clamped to
/// `ceiling`. Returns `None` when `current` has already reached `ceiling` — doubling from there
/// would just resend an identical request and fail identically, wasting a round-trip.
pub fn next_retry_max_tokens(current: u32, ceiling: u32) -> Option<u32> {
    if current >= ceiling {
        return None;
    }
    Some(current.saturating_mul(2).min(ceiling))
}

/// Next `max_tokens` for a non-tool call whose reply held no text block because adaptive thinking
/// spent the whole budget (issue #975, Haiku 5.5): 4x `current`, clamped to `ceiling`. Larger than
/// the doubling retry because the small fixed caps on these calls (512) are routinely exhausted
/// by thinking alone. `None` when `current` is already at or above `ceiling` — a retry would be
/// identical or smaller.
pub fn thinking_retry_max_tokens(current: u32, ceiling: u32) -> Option<u32> {
    if current >= ceiling {
        return None;
    }
    Some(current.saturating_mul(4).min(ceiling))
}

/// Per-item output-token allowance for a classification call (issue #936).
const CLASSIFY_TOKENS_PER_ITEM: u32 = 16;
/// Fixed overhead (array brackets, preamble slack) for a classification call.
const CLASSIFY_TOKEN_OVERHEAD: u32 = 64;

/// Output-token limit for a classification call over `batch_len` items:
/// `max(baseline, 64 + 16 * batch_len)`, clamped to [`resolve_max_tokens_ceiling`]. `baseline` is
/// the call site's historical fixed limit (512 for entities, 1024 for relations), so the limit
/// never shrinks. The ceiling is always at least [`MAX_TOKENS_FLOOR`], so it wins over the scaled
/// value without ever producing an unusably small limit.
pub fn classify_max_tokens(batch_len: usize, baseline: u32) -> u32 {
    classify_max_tokens_with_ceiling(batch_len, baseline, resolve_max_tokens_ceiling())
}

/// [`classify_max_tokens`] with an explicit ceiling (pure; used by tests and callers that have
/// already resolved the ceiling).
pub fn classify_max_tokens_with_ceiling(batch_len: usize, baseline: u32, ceiling: u32) -> u32 {
    let n = u32::try_from(batch_len).unwrap_or(u32::MAX);
    let scaled = CLASSIFY_TOKEN_OVERHEAD.saturating_add(CLASSIFY_TOKENS_PER_ITEM.saturating_mul(n));
    scaled.max(baseline).min(ceiling)
}

// ── Short-answer calls on thinking-by-default models (issue #991) ────────────────────────────

/// Minimum first-attempt `max_tokens` for a short-answer call (consolidation, dedup judge,
/// classification) on a model that thinks by default. Thinking counts toward `max_tokens`, so the
/// historical 512 cap was routinely spent before any answer text was written (#975).
pub const SHORT_CALL_MIN_MAX_TOKENS: u32 = 2_048;

/// Env var selecting the `output_config.effort` the short-answer calls send (#991).
pub const ENV_SHORT_CALL_EFFORT: &str = "LCG_SHORT_CALL_EFFORT";

/// Whether `model` is a Claude 5-family id: one that thinks by default when the request does not
/// configure `thinking` (Haiku 5.5, Sonnet 5 / 5.5, Opus 5 / 5.5, Fable ...). Everything else —
/// Claude 4.x and earlier, unknown models, non-Anthropic providers — is `false`.
///
/// The id is matched as sent, case-insensitively, and may carry a provider prefix (Bedrock
/// `us.anthropic.claude-haiku-5-5-...-v1:0`, `anthropic.claude-...`) or suffix (Vertex
/// `claude-haiku-5-5@20260101`). The Claude major version is read from the segment after the
/// family name (`claude-<family>-<major>[-<minor>]`), so `claude-haiku-4-5`, the legacy
/// `claude-3-5-sonnet-...` and date suffixes are never mistaken for major 5. Major 6 and later are
/// not covered (a follow-up, see ADR-0991).
pub fn thinks_by_default(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    // Provider prefixes are dot-separated (`us.anthropic.`, `global.anthropic.`) and gateways may
    // add a path; the Claude id is the piece that starts with `claude-`.
    let Some(id) = lower
        .split(['.', '/'])
        .find(|piece| piece.starts_with("claude-"))
    else {
        return false;
    };
    // Vertex `@<version>` and Bedrock `:<n>` suffixes are not part of the version segments.
    let id = id.split(['@', ':']).next().unwrap_or(id);
    let mut segs = id["claude-".len()..].split('-');
    let family = segs.next().unwrap_or("");
    if family.is_empty() || !family.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    segs.next() == Some("5")
}

/// `LCG_SHORT_CALL_EFFORT`: the effort the short-answer calls send on thinking-by-default models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortCallEffort {
    /// `output_config: {"effort": "low"}` (the default).
    Low,
    Medium,
    High,
    /// Send no `output_config` (keep the larger cap only).
    Default,
}

impl ShortCallEffort {
    /// The `output_config.effort` value to send, or `None` for [`ShortCallEffort::Default`].
    pub fn as_wire(self) -> Option<&'static str> {
        match self {
            ShortCallEffort::Low => Some("low"),
            ShortCallEffort::Medium => Some("medium"),
            ShortCallEffort::High => Some("high"),
            ShortCallEffort::Default => None,
        }
    }
}

/// Parses an `LCG_SHORT_CALL_EFFORT` value (pure). `None` (unset) is `Low`; the value is trimmed
/// and case-insensitive. Anything else — including an empty-but-set value — is `Err(raw)`.
pub fn parse_short_call_effort(raw: Option<&str>) -> Result<ShortCallEffort, String> {
    let Some(raw) = raw else {
        return Ok(ShortCallEffort::Low);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "low" => Ok(ShortCallEffort::Low),
        "medium" => Ok(ShortCallEffort::Medium),
        "high" => Ok(ShortCallEffort::High),
        "default" => Ok(ShortCallEffort::Default),
        _ => Err(raw.to_string()),
    }
}

static SHORT_CALL_EFFORT_WARNED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Reads `LCG_SHORT_CALL_EFFORT`. An invalid value logs one warning per process (not per call) and
/// resolves to `Low`.
pub fn short_call_effort() -> ShortCallEffort {
    let raw = std::env::var(ENV_SHORT_CALL_EFFORT).ok();
    match parse_short_call_effort(raw.as_deref()) {
        Ok(effort) => effort,
        Err(bad) => {
            if !SHORT_CALL_EFFORT_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                eprintln!(
                    "liminis-context-graph: {ENV_SHORT_CALL_EFFORT}={bad:?} is not one of \
                     low|medium|high|default; using low"
                );
            }
            ShortCallEffort::Low
        }
    }
}

/// First-attempt `max_tokens` for a short-answer call on a thinking-by-default model:
/// `min(max(2048, baseline_cap), ceiling)`. `baseline_cap` is the call's historical cap (512 for
/// consolidation and the judge) or, for classification, `classify_max_tokens(n, baseline)`, so a
/// large classification batch keeps its larger computed cap.
pub fn short_call_first_cap(baseline_cap: u32, ceiling: u32) -> u32 {
    baseline_cap.max(SHORT_CALL_MIN_MAX_TOKENS).min(ceiling)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_initial_max_tokens_applies_floor_for_small_chunks() {
        let got = compute_initial_max_tokens(10, ExtractionCallType::Entities, 32_768);
        assert_eq!(got, MAX_TOKENS_FLOOR);
    }

    #[test]
    fn compute_initial_max_tokens_scales_with_input_size() {
        let small = compute_initial_max_tokens(10_000, ExtractionCallType::Entities, 32_768);
        let large = compute_initial_max_tokens(20_000, ExtractionCallType::Entities, 32_768);
        assert!(large > small, "budget must grow with input size");
    }

    #[test]
    fn compute_initial_max_tokens_clamps_to_ceiling() {
        let got = compute_initial_max_tokens(1_000_000, ExtractionCallType::Edges, 32_768);
        assert_eq!(got, 32_768);
    }

    #[test]
    fn compute_initial_max_tokens_edges_ratio_exceeds_entities_ratio() {
        let entities = compute_initial_max_tokens(10_000, ExtractionCallType::Entities, 32_768);
        let edges = compute_initial_max_tokens(10_000, ExtractionCallType::Edges, 32_768);
        assert!(
            edges > entities,
            "edge calls must get a higher per-byte budget than entity calls for the same input"
        );
    }

    #[test]
    fn compute_initial_max_tokens_corpus_max_chunk_stays_under_ceiling() {
        // SC-003: the corpus's largest chunk (16,670 chars) must not saturate the ceiling on
        // either call type, leaving headroom for a retry-doubling if ever needed.
        let ceiling = MAX_TOKENS_CEILING_DEFAULT;
        let entities = compute_initial_max_tokens(16_670, ExtractionCallType::Entities, ceiling);
        let edges = compute_initial_max_tokens(16_670, ExtractionCallType::Edges, ceiling);
        assert!(entities < ceiling, "entities budget must have headroom");
        assert!(edges < ceiling, "edges budget must have headroom");
    }

    #[test]
    fn compute_initial_max_tokens_does_not_panic_when_ceiling_is_below_floor() {
        // Regression: `u32::clamp` panics if min > max. A ceiling below MAX_TOKENS_FLOOR must
        // not reach that clamp call — `resolve_max_tokens_ceiling` rejects such values before
        // they get here, but this function takes `ceiling` directly and must be safe regardless.
        let got = compute_initial_max_tokens(1_000_000, ExtractionCallType::Edges, 100);
        assert_eq!(
            got, MAX_TOKENS_FLOOR,
            "floor wins over an out-of-range ceiling"
        );
    }

    #[test]
    fn next_retry_max_tokens_doubles_and_clamps_to_ceiling() {
        assert_eq!(next_retry_max_tokens(8_192, 32_768), Some(16_384));
        assert_eq!(next_retry_max_tokens(20_000, 32_768), Some(32_768));
    }

    #[test]
    fn next_retry_max_tokens_returns_none_once_already_at_ceiling() {
        assert_eq!(next_retry_max_tokens(32_768, 32_768), None);
        assert_eq!(next_retry_max_tokens(40_000, 32_768), None);
    }

    #[test]
    fn thinking_retry_max_tokens_quadruples_and_clamps() {
        assert_eq!(thinking_retry_max_tokens(512, 32_768), Some(2_048));
        assert_eq!(thinking_retry_max_tokens(20_000, 32_768), Some(32_768));
        assert_eq!(
            thinking_retry_max_tokens(u32::MAX - 1, u32::MAX),
            Some(u32::MAX)
        );
    }

    #[test]
    fn thinking_retry_max_tokens_none_at_or_above_ceiling() {
        assert_eq!(thinking_retry_max_tokens(32_768, 32_768), None);
        assert_eq!(thinking_retry_max_tokens(40_000, 32_768), None);
    }

    #[test]
    fn resolve_max_tokens_ceiling_defaults_when_unset() {
        // Avoid mutating global env state in a parallel test run; only assert the pure default
        // path holds when the var happens to be absent, which is the common case in CI.
        if std::env::var("LCG_EXTRACTION_MAX_TOKENS_CEILING").is_err() {
            assert_eq!(resolve_max_tokens_ceiling(), MAX_TOKENS_CEILING_DEFAULT);
        }
    }

    #[test]
    fn classify_max_tokens_scales_with_batch_and_exceeds_old_fixed_limit() {
        assert_eq!(classify_max_tokens_with_ceiling(50, 512, 32_768), 864);
        assert!(classify_max_tokens_with_ceiling(50, 512, 32_768) > 512);
        let small = classify_max_tokens_with_ceiling(100, 512, 32_768);
        let large = classify_max_tokens_with_ceiling(200, 512, 32_768);
        assert!(large > small);
    }

    #[test]
    fn classify_max_tokens_respects_baseline_floor() {
        assert_eq!(classify_max_tokens_with_ceiling(3, 512, 32_768), 512);
        assert_eq!(classify_max_tokens_with_ceiling(50, 1024, 32_768), 1024);
    }

    #[test]
    fn classify_max_tokens_clamps_to_ceiling() {
        assert_eq!(
            classify_max_tokens_with_ceiling(1_000_000, 512, 4_096),
            4_096
        );
        assert_eq!(
            classify_max_tokens_with_ceiling(usize::MAX, 1024, 32_768),
            32_768
        );
    }
    #[test]
    fn thinks_by_default_table() {
        for id in [
            "claude-haiku-5-5",
            "claude-sonnet-5-5",
            "claude-opus-5-5",
            "claude-opus-5",
            "claude-sonnet-5",
            "claude-fable-5-2",
            "CLAUDE-HAIKU-5-5",
            "claude-haiku-5-5-20260101",
            "us.anthropic.claude-haiku-5-5-20260101-v1:0",
            "global.anthropic.claude-opus-5-5-v1:0",
            "anthropic.claude-sonnet-5-5",
            "claude-haiku-5-5@20260101",
            "claude-opus-5@20260101",
            "projects/p/locations/l/publishers/anthropic/models/claude-haiku-5-5@20260101",
        ] {
            assert!(thinks_by_default(id), "{id} should think by default");
        }
        for id in [
            "claude-haiku-4-5",
            "claude-haiku-4-5-20251001",
            "claude-sonnet-4-6",
            "claude-opus-4-8",
            "claude-opus-4-20250514",
            "claude-3-5-sonnet-20241022",
            "claude-3-opus-20240229",
            "us.anthropic.claude-haiku-4-5-20251001-v1:0",
            "claude-haiku-4-5@20251001",
            "claude-haiku-6-1",
            "claude-sonnet-50",
            "claude-haiku-",
            "claude-5-5",
            "claude-instant-1.2",
            "some-other-model",
            "gpt-5-5",
            "gemma-5-5",
            "my-claude-haiku-5-5",
            "test-model",
            "",
        ] {
            assert!(!thinks_by_default(id), "{id:?} should not think by default");
        }
    }

    #[test]
    fn parse_short_call_effort_values() {
        use ShortCallEffort::*;
        assert_eq!(parse_short_call_effort(None), Ok(Low));
        assert_eq!(parse_short_call_effort(Some("low")), Ok(Low));
        assert_eq!(parse_short_call_effort(Some("MEDIUM")), Ok(Medium));
        assert_eq!(parse_short_call_effort(Some(" high ")), Ok(High));
        assert_eq!(parse_short_call_effort(Some("default")), Ok(Default));
        assert_eq!(parse_short_call_effort(Some("turbo")), Err("turbo".into()));
        assert_eq!(parse_short_call_effort(Some("")), Err(String::new()));
    }

    #[test]
    fn short_call_effort_wire_values() {
        assert_eq!(ShortCallEffort::Low.as_wire(), Some("low"));
        assert_eq!(ShortCallEffort::Medium.as_wire(), Some("medium"));
        assert_eq!(ShortCallEffort::High.as_wire(), Some("high"));
        assert_eq!(ShortCallEffort::Default.as_wire(), None);
    }

    #[test]
    fn short_call_first_cap_raises_to_min_and_clamps_to_ceiling() {
        assert_eq!(short_call_first_cap(512, 32_768), 2_048);
        assert_eq!(short_call_first_cap(1_024, 32_768), 2_048);
        // A large classification batch keeps its larger computed cap.
        assert_eq!(short_call_first_cap(5_000, 32_768), 5_000);
        // The ceiling always wins, even below the 2048 minimum.
        assert_eq!(short_call_first_cap(512, 1_000), 1_000);
        assert_eq!(short_call_first_cap(5_000, 4_096), 4_096);
    }
}
