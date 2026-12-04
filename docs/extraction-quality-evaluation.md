---
layout: default
title: Extraction-Quality Evaluation
---

# Extraction-quality evaluation

This page answers one question: can extraction run on a local model, and what does that cost in
quality against the hosted default? It describes what `lcg-eval` measures, how to run it, and the
latest recorded results.

## What the harness measures

`lcg-eval` (`crates/eval`) runs this engine's own extractor clients and prompts over a corpus, by
default the public Wikipedia fixture `crates/core/tests/fixtures/real_corpus_wal/corpus_prose.jsonl`
(228 chunks). Each configured backend makes two calls per chunk, one for entities and one for
edges. The harness then scores every backend against a reference backend:

- **Judged F1**, with precision and recall, for entities, edges and entity summaries. An LLM judge
  (`claude-sonnet-4-6` by default) aligns the two extractions by meaning, so `won` and
  `won_award` count as the same edge. Each figure is a mean of per-chunk values.
- **Strict-string F1** for entities (case-folded name sets) and edges (case-folded source,
  target and relation-type tuples). It counts any wording difference as a miss, which makes it
  the measure that shows whether relation names are consistent.
- **Reliability**: error rate, latency percentiles, structured-output parse outcomes
  (clean, recovered, malformed, schema-invalid, salvaged), truncation retries and missing
  summaries.
- **Blind pairwise preference** (`--judge-mode pairwise` or `both`): the judge sees the source
  chunk and two unlabelled extractions, in both orders, and picks the better one per axis.
- **Ontology modes**: freeform by default, or `open` / `strict` under `--ontology`. A `strict`
  report also carries `vocabulary_compliance`, the share of types outside the declared vocabulary.

The reference is another model's output, not ground truth, so a judged F1 means "similarity to
the reference". Its ceiling is the **noise floor**: two independent runs of the same hosted model
scored against each other. Read every other backend's F1 as a share of that ceiling, not of 1.0.

## How to run it

The full-corpus comparison (hosted model twice, local model, freeform and ontology arms) is
scripted; follow the [Full-Corpus Benchmark Runbook](eval-full-corpus-runbook.md). For a smaller
run, call the binary directly:

```bash
cargo build --release -p lcg-eval
export ANTHROPIC_API_KEY=sk-ant-...
target/release/lcg-eval \
  --backend baseline=anthropic:model=claude-haiku-4-5-20251001 \
  --backend local=oai-http:url=http://127.0.0.1:8765/v1/chat/completions,model=mlx-community/Qwen3.6-27B-4bit \
  --reference baseline \
  --limit 50 \
  --output report.json
```

| Flag | What it does |
|---|---|
| `--backend NAME=SPEC` | Repeatable. `SPEC` is `anthropic[:model=…]`, `oai-http:url=…[,model=…]`, `oai-uds:path=…[,model=…]` or `cassette:path=…` (replay a recorded cassette, no live calls) |
| `--reference NAME` | The backend the others are scored against (default: the first `--backend`) |
| `--limit N` / `--all` | The first N chunks (default 50) or the whole corpus |
| `--corpus PATH` | A different `corpus_prose.jsonl` |
| `--ontology PATH`, `--ontology-mode open\|strict` | Extract under an ontology; the mode defaults to `strict` and overrides the file's own `mode:` |
| `--judge-mode reference\|pairwise\|both` | Which judging passes run (default `reference`) |
| `--judge-model MODEL`, `--judge-cache PATH` | Judge model (default `claude-sonnet-4-6`) and verdict cache (default `judge_cache.jsonl`) |
| `--record-cassette NAME=PATH` | Also record that backend's calls to a cassette |
| `--output PATH` | Write the JSON report as well as printing it |
| `--dry-run` | Print the plan and any guard that would abort the run, without making a call |

[Testing & Evaluation](testing-and-evaluation.md#extraction-quality-eval-harness) describes each
flag, the report fields and the cost of judging in full. Judging needs a configured Anthropic
provider; without one the harness reports strict-string F1 only.

## Latest recorded results (July 2026)

Source: [`extraction-eval-2026-07.md`](https://github.com/liminisapp/liminis-context-graph/blob/main/docs/history/extraction-eval-2026-07.md).

- **Run:** 2026-07-29/31, commit `d431a94` (workspace version 0.10.0 at that commit), with the
  scripts in `crates/eval/scripts/`.
- **Corpus:** the 228-chunk Wikipedia spaceflight and Apollo fixture above.
- **Models:** hosted `claude-haiku-4-5-20251001`, run twice independently (`baseline` and
  `candidate`); local `mlx-community/Qwen3.6-27B-4bit` through `mlx_lm.server` with thinking
  disabled; judge `claude-sonnet-4-6` with thinking disabled.
- **Modes:** freeform, and `open` with the fixture ontology
  `crates/core/tests/fixtures/real_corpus_wal/ontology.yaml` (12 entity types, 25 relation types).
- **Cost:** not recorded. The only recorded spend is that a prompt fix during the run (#281)
  discarded about $27 of judging.

The edge prompt has changed since (0.20.0, #816), so these figures describe the engine as of that
commit, and their cassettes cannot be replayed on the current engine.

**Judged F1 against each arm's own noise floor** (qwen against the `baseline` Haiku sample; the
ceiling is the `candidate` Haiku sample against the same reference):

| axis | freeform qwen | ceiling | % achievable | open qwen | ceiling | % achievable |
|---|---:|---:|---:|---:|---:|---:|
| entities | 0.850 | 0.956 | 88.9% | 0.853 | 0.953 | 89.5% |
| edges | 0.765 | 0.882 | 86.7% | 0.774 | 0.884 | 87.6% |
| summaries | 0.842 | 0.942 | 89.4% | 0.850 | 0.945 | 89.9% |

**Strict-string edge F1:**

| leg | freeform | open | change |
|---|---:|---:|---:|
| Haiku `candidate` | 0.380 | 0.516 | +36% |
| qwen | 0.219 | 0.351 | +60% |

**Relation vocabulary:**

| leg | distinct relation names, freeform → open | edges with a declared type (exact match), freeform → open |
|---|---:|---:|
| Haiku `baseline` | 836 → 94 | 24.1% → 96.5% |
| Haiku `candidate` | 887 → 80 | 23.2% → 97.4% |
| qwen | 1203 → 131 | 18.7% → 93.1% |

What the run found:

- **The local model reaches 87–90% of the hosted ceiling** on judged F1. In blind pairwise
  judging the judge preferred qwen's entities in 84.0% of decisive comparisons against
  `baseline` freeform (83.9% under `open`). The two measures disagree because the reference is
  Haiku: qwen's entity recall (0.986) is higher than the second Haiku sample's (0.974), and it
  emits about 32% more entities, which reference F1 counts as false positives. In the `open` arm
  the summary axis failed the pairwise calibration check (55.7% against a 45–55% band), so its
  summary win rates are unreliable.
- **The ontology changed naming, not content.** Judged F1 moved less than 1 point, because the
  judge already treats name variants as equal, while strict-string edge F1 rose 36–60% and
  distinct relation names fell 8.9–11.1×. Edge counts moved between −1.0% and +5.5%.
- **The local model follows a declared vocabulary**: 93.1% of its edges used a declared type
  under `open`, against 96.5–97.4% for Haiku.
- **Latency:** qwen measured p50 39.8 s, p95 212.6 s and p99 377.9 s per chunk, against about
  8.9 s per chunk for Haiku.
- **`qwen3.6-35b-a3b`** was added to the same document on 2026-08-01, on the same corpus: judged
  F1 0.861 / 0.762 / 0.857 and strict edge F1 0.208, against qwen3.6-27b's 0.850 / 0.765 / 0.842
  and 0.219. The document treats the two as tied on quality and the edge comparison as
  unresolved. Its 3.1% chunk error rate is an upper bound: at least 2 of its 7 failures came
  from a since-fixed parsing defect (#314).

The full tables (precision and recall, pairwise win rates, calibration, untested models) are in
the source document.

`strict` ontology mode has not been run, so `vocabulary_compliance` has not been measured.

## Note-ID entities and the own-source-ID filter

Under an ontology with a `Document` type the model sometimes extracts a junk entity named after a
note ID (`project-quill-core-1` in the synthetic retrieval-v2 corpus); the graph-integrity report
(#819) counts these as "Nodes named like note IDs". They come from **citation links**: wiki and
answer notes end with `Sources: [[project-quill-core-1]]` or `(from [[project-quill-core-1]])`,
and the model extracts the cited note's ID as an entity. Two layers address it (ADR-0824). The
text extraction prompt says citations are not entities. A deterministic filter drops an entity
named after the episode's **own** source ID, or one that is verbatim an all-lowercase, ID-shaped
`[[wikilink]]` target naming a note **already ingested in the same group**, and reports the count
as `entities_dropped_source_id`. `[[GPT-4]]`, `[[Quill Core]]` and `[[machine-learning]]` (with no
such note) survive; a note ingested after the one citing it is missed. The re-measurement on the
v2 corpus is in [Retrieval Experiments](retrieval-experiments.md#current-standing).

An earlier evaluation of the Python pipeline that preceded this engine (April 2026, a different
corpus, with model rankings and local-model guidance) is kept in
[`extraction-eval-2026-04.md`](https://github.com/liminisapp/liminis-context-graph/blob/main/docs/history/extraction-eval-2026-04.md).
