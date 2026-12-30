---
layout: default
title: Full-Corpus Benchmark Runbook
---

# Full-corpus extraction benchmark runbook (#248)

This is the maintainer-run procedure for the full-corpus extraction benchmark: the hosted
Anthropic model sampled twice (the noise floor), against a local model served by `mlx_lm.server`
(`qwen3.6-27b` by default), over the 228-chunk Wikipedia fixture
(`crates/core/tests/fixtures/real_corpus_wal/corpus_prose.jsonl`), freeform and under the
ontology fixture. It needs a spend-authorized `ANTHROPIC_API_KEY`, a local model server and
several hours, so it does not run in CI.

The scripts in `crates/eval/scripts/` automate it and guard against the mistakes that have each
cost a run before. This page describes what they do. The flags of the underlying `lcg-eval`
binary are on [Testing & Evaluation](testing-and-evaluation.md#extraction-quality-eval-harness),
and the results of the last run are on
[Extraction-Quality Evaluation](extraction-quality-evaluation.md).

## Before you start

- **Start from fresh cassettes.** No benchmark cassette is committed to the repository, and any
  extraction cassette recorded before 0.20.0 is invalid: the edge prompt changed in every mode,
  and cassettes hash the prompt, so it would miss on every chunk (#816,
  [0.20.0 release notes](https://github.com/liminisapp/liminis-context-graph/blob/main/docs/releases/0.20.0.md)).
  Each run records its own.
- **Build the release binary.** The scripts run `target/release/lcg-eval` and refuse to start
  without it:

  ```bash
  cargo build --release -p lcg-eval
  ```

- **A Python environment with `mlx_lm`**, at `~/liminis-eval-venv` by default
  (`LCG_EVAL_VENV`). `01-start-server.sh` starts `mlx-community/Qwen3.6-27B-4bit` from it on
  port 8765 (`LCG_EVAL_MODEL`, `LCG_EVAL_PORT`).
- **`export ANTHROPIC_API_KEY=sk-ant-...`** before `04`, `05` and `06`. Every hosted leg and the
  judge need it; `03` unsets it on purpose (see step 3 for the other variables that start a judge).
- **Where files go.** Cassettes, judge caches and reports are written in the repository root
  (`LCG_EVAL_REPO` points the scripts at another checkout), except `03`'s capture report, which goes
  to `LCG_EVAL_WORK`. Logs and scratch files go to
  `LCG_EVAL_WORK` (default `/tmp/eval248`), which must be owned by you.
- **Quiesce the machine.** Local inference is bound by memory bandwidth, so a concurrent build or
  test run makes latency read pessimistic. `02` reports the load and names busy processes.

## The scripted procedure

```bash
cargo build --release -p lcg-eval
crates/eval/scripts/01-start-server.sh
crates/eval/scripts/02-timing-check.sh
crates/eval/scripts/03-capture-qwen.sh 25        # validation run, first 25 chunks
crates/eval/scripts/03-capture-qwen.sh           # full corpus
export ANTHROPIC_API_KEY=sk-ant-...
crates/eval/scripts/03b-record-baseline.sh       # hosted baseline cassette, no judge calls
crates/eval/scripts/04-full-run.sh               # noise floor + hosted-vs-qwen, freeform
DRY_RUN=1 crates/eval/scripts/06-ontology-matrix.sh   # preview
crates/eval/scripts/06-ontology-matrix.sh             # open and strict arms
```

1. **`01-start-server.sh`** stops anything listening on the port, starts `mlx_lm.server` with
   `--chat-template-args '{"enable_thinking": false}'`, waits for it, then sends a probe request
   and fails if the reply carries reasoning text or comes from a different model. Thinking mode
   is about ten times slower and scores worse on this task, and `mlx_lm.server` treats an
   unrecognised model id as a HuggingFace repo to download, so a short id such as `qwen3.6-27b`
   fails every call and leaves an empty cassette. `03`, and `06` when it runs the local leg live,
   repeat the same health check before they use the server.
2. **`02-timing-check.sh`** measures generation speed and one realistic extraction call, and
   projects the full-corpus runtime. It exits nonzero if reasoning text comes back or the
   projected time per chunk exceeds `LCG_EVAL_MAX_CHUNK_S` (default 60 s).
3. **`03-capture-qwen.sh [N]`** records the local model's cassette, `qwen3.6-27b.jsonl`, with no
   hosted spend: it unsets `ANTHROPIC_API_KEY`. `lcg-eval` also builds a judge when
   `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_BASE_URL` or `LCG_ANTHROPIC_ENDPOINT` is set, which `03`
   does not unset, so unset those too if you have them, or the capture pays for three judge calls
   per chunk. With one backend the printed
   F1 is a self-comparison and means nothing; the cassette is the output. It moves an existing
   cassette aside first, then fails if the error rate is over 10% or fewer than 90% of the
   chunks were recorded. The 25-chunk validation run writes the same file, so run the full
   capture before going on; `04` refuses a cassette that covers too little of the corpus.
4. **`03b-record-baseline.sh [N]`** records the hosted baseline cassette,
   `anthropic-claude-haiku-4-5-20251001.jsonl` (`LCG_EVAL_HAIKU` changes the model), from one live
   `baseline` backend. It needs `ANTHROPIC_API_KEY` for extraction but makes no judge calls:
   `lcg-eval` does not judge the reference against itself, and with a single backend there is
   nothing else to judge. It moves an existing cassette aside first, then fails if fewer than 90%
   of the chunks were recorded. With `N` it records the first `N` chunks to
   `anthropic-<model>.limit<N>.jsonl`, a name `04` never reads, so a smoke recording cannot be
   mistaken for the full baseline.
5. **`04-full-run.sh`** replays the baseline and qwen cassettes, runs `candidate` live, and
   judges. See below.
6. **`06-ontology-matrix.sh`** with the default `MODES="open strict"` runs the same three legs
   under `--ontology crates/core/tests/fixtures/real_corpus_wal/ontology.yaml --ontology-mode
   <mode>`. The ontology changes the rendered prompts, so no freeform cassette can be reused: each
   mode records `anthropic-<mode>-baseline-<model>.jsonl`,
   `anthropic-<mode>-candidate-<model>.jsonl` and `qwen3.6-27b-<mode>.jsonl`, including a fresh
   full local capture (the local server must be up). Reports are
   `eval_report_266_noisefloor_<mode>.json`.

`06` spends money as soon as it starts, so preview it first. `DRY_RUN=1` prints, per mode and
leg, whether it would replay or run live, and the report name, then exits; it works before the
binary is built or the key is set. `LIMIT=3` runs the live path over three chunks, with every
artifact suffixed `.limit3` so it can never be mistaken for a full capture. `MODES=""` does
nothing. It is resumable: a mode whose cassettes are complete is replayed, so a run that died
while judging pays only for the verdicts it had not cached. Other overrides
(`LCG_EVAL_JUDGE_MODE`, `LCG_EVAL_JUDGE_MODEL`, `LCG_EVAL_JUDGE_CACHE`, `LCG_EVAL_ONTOLOGY`,
`REPORT_PREFIX`) are listed in `crates/eval/scripts/README.md`.

### `04-full-run.sh` and `05-score-only.sh`

These two run the freeform arm with reference judging by default (`LCG_EVAL_JUDGE_MODE=both`
adds the pairwise pass), writing `eval_report_248.json` and using the judge cache
`eval_judge_cache_248.jsonl`. Both names are fixed in the scripts, so neither can pick up a run
that `06` made.

- **`04-full-run.sh`** replays `baseline` from `anthropic-<model>.jsonl` and `qwen` from
  `qwen3.6-27b.jsonl`, runs `candidate` live, and records it to `anthropic-<model>.candidate.jsonl`.
  The baseline cassette comes from step 4 (`03b-record-baseline.sh`).

  Before any paid call, `04` has `lcg-eval` check (`--min-coverage 90`) that the baseline and qwen
  cassettes each cover at least 90% of the requested chunks. Coverage is by cassette key, not
  line count, so a cassette recorded under a different ontology counts as uncovered. The 90% bar
  tolerates the few chunks real captures lose (226 and 223 of 228) and refuses the 25-chunk
  validation capture. A refusal names the cassette, how many chunks it covers, and the script
  that produces it. To run on a partial cassette on purpose, set `LCG_EVAL_ALLOW_PARTIAL=1`: the
  shortfall is printed as a note and appears as cassette-miss errors in the report. The existing
  checks are unchanged: an empty cassette, identical baseline and qwen cassettes, and a corrupt
  or duplicate-keyed cassette are all refused.
- **`05-score-only.sh`** replays all three freeform cassettes (`baseline`, `candidate`, `qwen`)
  and makes judge calls only, with no extraction. Use it to finish an `04` run whose judging
  died, or to re-score `04`'s cassettes. To resume a `06` run, re-run `06`: it replays complete
  cassettes and reuses its own judge cache. Replaying both hosted legs is
  safe because they were recorded as two separate live runs. It refuses to start without
  `ANTHROPIC_API_KEY` unless `LCG_EVAL_ALLOW_NO_KEY=1` (for a fully cached re-score).

`07-retrieval-eval.sh` is not part of this benchmark; it runs the retrieval eval (see
[Retrieval-Quality Evaluation](retrieval-quality-evaluation.md)).

## Reading the report

Each entry in `candidates[]` is keyed by `backend_name` and scored against `--reference baseline`:

- **`candidate`** against `baseline` is the noise floor: two samples of the same model. Its judged
  F1 is the ceiling any other backend can reach, and its strict-string F1 is much lower, purely
  from wording variance.
- **`qwen`** against `baseline` is the hosted-against-local comparison. Read its judged F1 as a
  share of the `candidate` ceiling, not as a distance from 1.0.
- **`baseline`** is the reference and is not judged against itself: its `judged_*` fields are
  `null` (`n/a` in the text report). Its strict F1 is 1.0 by construction.

The noise floor recorded by the last run (2026-07-29/31, `d431a94`, `claude-haiku-4-5-20251001`
twice, `claude-sonnet-4-6` judge, freeform) was judged F1 **0.956** entities / **0.882** edges /
**0.942** summaries, with strict-string edge F1 **0.380**; the `open` arm's ceiling was 0.953 /
0.884 / 0.945 ([`extraction-eval-2026-07.md`](https://github.com/liminisapp/liminis-context-graph/blob/main/docs/history/extraction-eval-2026-07.md)).
A new run measures its own ceiling; compare each arm with its own.

Each candidate also reports:

- `chunks_run` and `chunks_scored`. Only chunks where both the reference and the candidate
  succeeded are scored, so two candidates may be scored over different numbers of chunks.
- `errors`, `error_rate`, and `latency.{p50_ms,p95_ms,p99_ms}`. Quote p50 with p95 and p99, never
  a mean. A replayed leg reports the latency of the original recording.
- `structured_output.{clean,recovered,malformed,schema_invalid,salvaged}` with their rates,
  `truncated.{retry_succeeded,exhausted}` and `missing_summary`.
- `judged_entity_f1` / `judged_edge_f1` / `judged_summary_f1` with entity and edge precision
  and recall, the strict-string `strict_entity_f1` / `strict_edge_f1`, and `judge_errors` (judge
  calls that failed after their retries; a nonzero value means some chunks are missing from an
  axis's average).
- `vocabulary_compliance`, in a `strict`-mode report only.

With `--judge-mode pairwise` or `both`, the report also has a `pairwise` section: per backend pair
and axis, wins, losses, ties, win rate, order-inconsistency rate and skipped chunks. The
`baseline`/`candidate` pair is the calibration control and should land within 45–55%; any pair
outside that band, and any pair whose order inconsistency is above 20%, gets a warning on stderr.
Check the control before trusting the other pairs.

## Running it by hand

Each script is one `lcg-eval` invocation per arm. To run without them, or to change something they
fix, use the binary directly. This records all three freeform legs live in one pass:

```bash
target/release/lcg-eval \
  --backend baseline=anthropic:model=claude-haiku-4-5-20251001 \
  --backend candidate=anthropic:model=claude-haiku-4-5-20251001 \
  --backend qwen=oai-http:url=http://127.0.0.1:8765/v1/chat/completions,model=mlx-community/Qwen3.6-27B-4bit \
  --reference baseline \
  --all \
  --record-cassette baseline=anthropic-claude-haiku-4-5-20251001.jsonl \
  --record-cassette candidate=anthropic-claude-haiku-4-5-20251001.candidate.jsonl \
  --record-cassette qwen=qwen3.6-27b.jsonl \
  --judge-cache eval_judge_cache_248.jsonl \
  --judge-model claude-sonnet-4-6 \
  --output eval_report_248.json
```

- Give the local backend its `model=` explicitly. Without it `oai-http` and `oai-uds` send the
  model id `local`, and the cassette is labelled with it. Use
  `qwen=oai-uds:path=<socket>,model=...` for a server on a Unix socket.
- Without `--corpus`, every leg reads the committed fixture. Do not pass `--corpus` unless you
  mean to change the input.
- Cassettes are opened for append and never truncated. The scripts move an existing file aside
  first; by hand, move it yourself, or a re-run doubles it.
- To reuse a recorded leg, replace its spec with `cassette:path=<file>`. Never replay the same
  cassette into `baseline` and `candidate`: the noise floor would read as perfect agreement.
  `lcg-eval` refuses two backends that resolve to the same cassette path or byte-identical
  content, before any outbound call, and refuses `--record-cassette` on a `cassette:` backend.
  Add `--min-coverage <PERCENT>` to also refuse a cassette that holds fewer than that share of
  the requested chunks (by key).
- The judge cache keys on the judged content and judge model, so re-running against the same
  `--judge-cache` makes no new calls for anything already scored. Keep one path per run.
- Add `--dry-run` to any invocation to print the plan (replay or live per backend, cassette
  record counts, any guard that would abort) without making a call.

## Running the ontology mode matrix (#266)

The July 2026 run used `06-ontology-matrix.sh` for its ontology arm, because the measurement needs
a noise floor per mode. The `open` mode has been run; `strict` has not (see
[Extraction-Quality Evaluation](extraction-quality-evaluation.md)).

`crates/eval/scripts/run_mode_matrix.sh` is a simpler alternative: it runs freeform, `open` and
`strict` in sequence with two backends, the hosted `baseline` and one local candidate, so it
measures no noise floor.

```bash
export ANTHROPIC_API_KEY=sk-ant-...
LOCAL_BACKEND_SPEC='oai-http:url=http://127.0.0.1:8765/v1/chat/completions,model=mlx-community/Qwen3.6-27B-4bit' \
  bash crates/eval/scripts/run_mode_matrix.sh
```

Each mode is one `cargo run --release -p lcg-eval` invocation over the full corpus (`EVAL_ARGS`,
default `--all`; for example `EVAL_ARGS='--limit 20'` for a smoke pass). It records only the
baseline leg, to `anthropic-<mode>-claude-haiku-4-5-20251001.jsonl`, shares the judge cache
`eval_judge_cache_266.jsonl` across modes, and writes `eval_report_266_<mode>.json`. The script
header lists its other overrides (`ANTHROPIC_MODEL`, `ONTOLOGY_FIXTURE`, `JUDGE_MODEL`,
`JUDGE_CACHE_PREFIX`, `REPORT_PREFIX`). Its reports have a different shape from `06`'s, which is
why `06` uses a different report prefix.

Under either script:

- The ontology fixture, `crates/core/tests/fixtures/real_corpus_wal/ontology.yaml`, declares
  `mode: strict`; `--ontology-mode` on the command line overrides it, so one file serves both
  modes.
- Each report's top-level `ontology_mode` is `"freeform"`, `"open"` or `"strict"`. Read it rather
  than inferring the mode from the file name.
- Only a `strict` report carries `vocabulary_compliance` per candidate: how many entity and
  relation types fell outside the declared vocabulary, counted separately from
  `structured_output`. It is `null` in freeform and `open` reports.
- Compare each mode's judged and strict-string F1 with that mode's own noise floor. In the July
  run judged F1 moved less than 1 point between freeform and `open` while strict-string edge F1
  rose 36–60%, so look at both.

The commands and narrative specific to the July 2026 run (its "Resuming a partial run" steps for
the failed local leg, replaying its cassettes, and its pairwise pass) are kept in
[`eval-full-corpus-runbook-2026-07.md`](https://github.com/liminisapp/liminis-context-graph/blob/main/docs/history/eval-full-corpus-runbook-2026-07.md).
