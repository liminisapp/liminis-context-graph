# Full-corpus runbook: the July 2026 resume, replay and pairwise steps (#248)

> **Superseded.** These sections were on the published
> [`eval-full-corpus-runbook`](../eval-full-corpus-runbook.md) page until #1024. They describe
> the specific July 2026 #248 run (the `qwen` leg that died mid-invocation, a 226-record baseline
> cassette with two permanent misses, and cassette names the current scripts no longer use).
> They no longer describe a procedure anyone can follow:
>
> - The July cassettes were never committed (no `*.jsonl` cassette is tracked in the
>   repository), so the "Committing the cassettes" section below never happened and the replay
>   commands have nothing to replay.
> - Extraction cassettes recorded before 0.20.0 must be re-recorded: the edge prompt changed in
>   every mode, and cassettes hash the prompt (#816,
>   [`releases/0.20.0.md`](../releases/0.20.0.md)). Every replay of a July cassette is a
>   `CassetteMiss`.
> - `crates/eval/scripts/04-full-run.sh` and `05-score-only.sh` now name the candidate cassette
>   `anthropic-<model>.candidate.jsonl`, not `anthropic-<model>-candidate.jsonl` as below.
>
> The results of that run are in [`extraction-eval-2026-07.md`](extraction-eval-2026-07.md).
> The text below is kept as it was.

---

## Resuming a partial run

If the `baseline` leg already completed and captured a cassette (e.g. `#248`'s run, where
`baseline` finished but the `qwen` leg died on an unrelated fault later in the same invocation),
replay that cassette instead of re-paying for the `baseline` extraction calls. `lcg-eval` accepts
a `cassette:path=<PATH>` backend spec (#263) that builds `lcg_core::cassette::ReplayingExtractor`
— it makes zero outbound LLM requests, matching each call by content hash against the recorded
cassette and failing loudly with `Error::CassetteMiss` on any chunk it can't match.

```bash
# Resume: replay baseline from its captured cassette, run only qwen live.
cargo run --release -p lcg-eval -- \
  --backend baseline=cassette:path=anthropic-claude-haiku-4-5-20251001.jsonl \
  --backend qwen=oai-http:url=http://127.0.0.1:8765/v1/chat/completions,model=mlx-community/Qwen3.6-27B-4bit \
  --reference baseline \
  --all \
  --record-cassette qwen=qwen3.6-27b.jsonl \
  --judge-cache eval_judge_cache_248.jsonl \
  --judge-model claude-sonnet-4-6 \
  --output eval_report_248_resumed.json
```

**Replay applies to `baseline` only — never point `candidate` at a `cassette:` spec.**
`baseline` and `candidate` are deliberately two *independent* live samples of the same spec; their
disagreement is the noise-floor measurement itself (FR-001 above). Replaying the same cassette
into both makes them byte-identical, so judged F1 becomes 1.000 by construction and the noise
floor stops meaning anything. Only ever run `candidate` live.

Do not add `--record-cassette` for a backend whose spec is `cassette:...` — `lcg-eval` rejects
this combination at startup (recording a replay is meaningless: there's no live call to capture).

**The #248 capture is 226 records against the 228-chunk fixture.** Two chunks will
`Error::CassetteMiss` on every replay of that file, permanently. This is not corpus drift or a
replay bug: `RecordingExtractor::extract` (`crates/core/src/cassette.rs`) propagates any `Err`
from the wrapped extractor via `?` *before* it appends a cassette record, so a chunk whose live
extraction call failed during the original recording run (rate limit, transient network error, an
unrecoverable malformed response) is counted as an error in that run's own report but produces
zero cassette entry — there is nothing to replay for it, by construction. The specific two
chunks/cause can't be reconstructed after the fact from the cassette file alone (only the
original run's own logs would show that); `Error::CassetteMiss` on those two chunks on every
future replay is the expected, correct outcome, not a bug to chase.

## Committing the cassettes

Once both cassette files exist, commit them as plain, uncompressed JSONL — the same convention
#232 established (one record per line: `key`, `call_type`, `provider`, `model`, `timestamp`,
`request`, `response`) and README's "Record/replay cassettes" section documents in full. If
either file turns out to be large enough to warrant it, follow the size-management precedent in
`crates/core/tests/fixtures/real_corpus_wal/README.md` (uncompressed JSONL, not gzip — git
already compresses blobs, and gzip defeats diffability and delta compression across future
re-captures) rather than introducing a new convention.

## Verifying deterministic replay (SC-005)

Run the cassette directly through `lcg-eval`'s real `--backend NAME=cassette:path=<PATH>` spec
(#263) — no separate test harness or bespoke code is needed; the ordinary CLI invocation itself is
the verification, since a `cassette:` backend makes zero outbound requests by construction
(`ReplayingExtractor` holds no HTTP client) and fails loudly on any unmatched chunk:

```bash
cargo run --release -p lcg-eval -- \
  --backend baseline=cassette:path=anthropic-claude-haiku-4-5-20251001.jsonl \
  --reference baseline \
  --all \
  --output eval_report_248_replay_check.json
```

A clean run (aside from the two known `Error::CassetteMiss` chunks documented above) with no
`ANTHROPIC_API_KEY` set and no network access confirms both the zero-live-calls property (FR-002)
and that the cassette replays deterministically against the full 228-chunk corpus (SC-005). Repeat
with `qwen3.6-27b.jsonl` to verify the second cassette the same way. This replaces the
`#[ignore]`d code-sketch approach an earlier draft of this runbook described — the CLI wiring
that sketch was written to anticipate now exists directly, so no separate integration test file is
needed here (`crates/eval/tests/harness_integration.rs` already covers the pipeline's correctness
as an integration test, with a hand-built cassette).

## Pairwise judging pass (#269)

Everything above measures **similarity to `baseline`** via judged precision/recall/F1 — a
candidate that extracts something `baseline` missed is scored as a false positive for being
right. `--judge-mode pairwise` adds a second, reference-agnostic pass over the same three
cassettes: the judge sees the source chunk plus two *unlabelled* extractions and picks which
better captures the content, per axis, with no backend privileged. It is a pure scoring-layer
pass — zero extraction calls, re-runnable for free against cassettes already on disk (FR-009,
SC-003).

**This pass needs a `candidate` cassette that "The combined run" above does not currently
capture.** The existing noise-floor leg intentionally never replays `candidate` from a cassette
(see "Resuming a partial run" above — replaying it would make the two samples byte-identical and
destroy the reference-mode noise-floor measurement), but it also never *records* one. To capture
all three cassettes needed for the command below, add `--record-cassette
candidate=anthropic-claude-haiku-4-5-20251001-candidate.jsonl` to "The combined run"'s command —
recording `candidate`'s live calls doesn't change anything about how `candidate` is scored in
reference mode, it just additionally captures the cassette this pairwise pass needs.

Once all three cassettes exist (`baseline`, `candidate`, `qwen`), run:

```bash
cargo run --release -p lcg-eval -- \
  --backend baseline=cassette:path=anthropic-claude-haiku-4-5-20251001.jsonl \
  --backend candidate=cassette:path=anthropic-claude-haiku-4-5-20251001-candidate.jsonl \
  --backend qwen=cassette:path=qwen3.6-27b.jsonl \
  --reference baseline \
  --all \
  --judge-mode pairwise \
  --judge-cache eval_judge_cache_248.jsonl \
  --judge-model claude-sonnet-4-6 \
  --output eval_report_248_pairwise.json
```

No `ANTHROPIC_API_KEY`-gated extraction backend is configured here — all three are `cassette:`
replays — so the run makes zero outbound extraction requests regardless (FR-009); judge calls
still require `ANTHROPIC_API_KEY` (the judge is a standalone client, ADR-0048 Decision 3,
independent of the backends under test).

This produces three backend pairs, each judged on all three axes (entities/edges/summary):

- **`baseline` vs `candidate` is the mandatory calibration control** (User Story 2) — two
  independent samples of the same model. Each axis's win rate should land within
  **45–55%** (`CALIBRATION_BAND_LOW`/`_HIGH`, ADR-0050); a loud stderr warning fires naming the
  observed rate and axis if not. Do not treat the other two pairs' results as trustworthy
  without checking this one first.
- **`baseline` vs `qwen`** and **`candidate` vs `qwen`** are the actual hosted-vs-local blind
  comparisons — read the win rate as "how often the judge picked `qwen`'s extraction over the
  hosted one when neither was labelled," a different question from reference-F1's "how much
  would existing graph content shift if we swapped models."

Every pair/axis result also carries an `order_inconsistency_rate` — never trust a win rate
without checking it alongside (FR-007). Above **20%**
(`ORDER_INCONSISTENCY_UNTRUSTED_THRESHOLD`, ADR-0050), the judge is flipping its answer often
enough when the slot order reverses that the win rate isn't distinguishable from position-bias
noise; a loud stderr warning fires for this too. `chunks_skipped` depends on each pair's actual
cassette coverage — chunks present on only one side are excluded from that pair's tally, never
counted as a loss (FR-010). The known `baseline`/`qwen` coverage (226/223, a 221 overlap) means
that pair is expected to report a nonzero skip count; `candidate` is freshly recorded per this
runbook, so its overlap with the other two isn't known ahead of a run and may be zero.

Re-running the exact command above against the same `--judge-cache` path makes zero new judge
calls (SC-005) — free to re-run after tweaking the report format or investigating a surprising
result.
