---
layout: default
title: Retrieval Experiments
---

# Retrieval experiments: master record

This page is the record of retrieval and graph experiments on this engine: what was tried, what it scored, and what was decided. It holds three kinds of result:

- passage and fact retrieval, scored as nDCG@10 by `lcg-eval retrieval`;
- graph question answering, scored as answer accuracy by `lcg-eval graph-qa`;
- graph integrity against the fixture skeleton, from `lcg-eval graph-integrity`.

[Current standing](#current-standing) is the one table of the latest recorded results, each with its source run. The other evaluation pages quote their headline rows from it. Below it, the entries E1–E17 are the dated record, newest first. They describe what was true when each ran, so they are not rewritten. The early entries were measured against qmd as the baseline, which is why qmd rows appear.

Add a new entry for every eval run that informs a decision, including the ones that fail.

## Standard setup (unless an entry says otherwise)

- **Harness:** `lcg-eval retrieval --k 10 --embedding-profile bge-v1.5 --replay-cassette … --embedder-uds …`
  - Extraction is replayed from a committed Haiku 4.5 cassette, so ingest is deterministic. An entry that used anything else says so: E15 used a stub extractor, and E16 and E17 extracted live. That cassette was recorded on 2026-11-18, before 0.20.0 changed the edge prompt, and the [0.20.0 release notes](https://github.com/liminisapp/liminis-context-graph/blob/main/docs/releases/0.20.0.md) say recorded cassettes must be re-recorded (#816).
  - Runs with `--no-grounded` use label-based nDCG and need no judge.
  - Judged runs use a Sonnet 4.6 judge with a judge cache.
- **Embedder:** BGE base v1.5, Core ML, in the LocalInference sidecar.
- **Corpora:**
  - **v2:** `meridian-notebook-2` / `meridian-questions-4`. 408 notes and 244 questions, of which 210 are scored.
    - Categories: direct, paraphrase, temporal, answer, multi-hop and passage, plus negatives.
    - **Tune on v2 only.**
  - **v1:** `fernhill-notebook-1`. 31 notes and 40 scored questions.
    - Categories: direct, paraphrase, temporal and answer. Direct questions are near the ceiling.
    - **v1 is the holdout:** report it for final settings and never tune on it.
- **Metric:** nDCG@10, with paired-bootstrap 95% intervals. Treat a difference as real only when its interval excludes 0.
- **Artifacts:** each run's `report.md` / `report.json` is kept by the maintainer, outside the repo. The PR or issue comment linked in each entry has the full tables.
- **Methodology:** see [Retrieval-Quality Evaluation](retrieval-quality-evaluation.md) for the harness, corpora and question format.
- **Graph-QA results** (E13 and later) come from `lcg-eval graph-qa` and nothing else ([#821](https://github.com/liminisapp/liminis-context-graph/issues/821)). There are two steps:
  1. Ingest v2 with `retrieval --ontology crates/eval/fixtures/retrieval-v2/ontology-v3.1.yaml --keep-workspace <ws>`.
     - **Builds before [#881](https://github.com/liminisapp/liminis-context-graph/issues/881) (merged 2026-11-22):** `--ontology` never reached the spawned service, so those runs extracted **free-form**. Don't reuse a workspace or cassette made with `--ontology` before that fix.
     - **Entries affected:** of the recorded entries, only E16. E13's ontology graph came from a local probe that did extract under the ontology (28 relation types, cassette `v2-haiku45-onto31`).
     - **Since #881:** the harness checks the service's `ontology_hash` before ingest and stops on a mismatch.
  2. Run `graph-qa --workspace <ws> --plans crates/eval/fixtures/retrieval-v2/e13-v5-plans.json` over the committed `graph-questions.jsonl`.

  Report `route` on E13 (all 129 questions) and on E13/test. Graph-QA uses answer accuracy, not nDCG. See [Standard setup for graph-QA results](retrieval-quality-evaluation.md#standard-setup-for-graph-qa-results).

## Current standing

These are the latest recorded results, each with its source. Every figure is copied from the entry or release note it cites; none is re-derived. The runs differ in model, build and ingest path, so rows from different runs are not a like-for-like comparison.

### Retrieval: v2 nDCG@10

**Latest run: E17.**
- **When and what:** 2026-11-22, main `4555d308`.
- **Extraction:** live Haiku 4.5, ontology v3.1 strict.
- **Embedder:** BGE base v1.5.
- **Build:** lbug 0.22.3 rather than the pinned 0.21.2 (see E17's build caveat).
- **Cost:** not recorded.

| config | overall | by category (only these were recorded) |
|---|---|---|
| `lcg-passages` (default, belief-aware) | 0.653 | — |
| `lcg-passages-belief-rerank` (opt-in) | 0.757 | — |
| `lcg-entities-facts` | 0.515 | direct 0.774, answer 0.667, passage 0.734 |

- `lcg-entities-facts` against `lcg-passages-belief-rerank`: −0.242 [−0.291, −0.194].
- E10 recorded 0.759 for `lcg-passages-belief-rerank` on the free-form graph. E17 records the passage configs as unchanged, because passage search doesn't use edges. The records don't explain the 0.002 difference.

**Per-category standing: E1, E9 and E10.**
- **When and what:** 2026-11-20, main after [#806](https://github.com/liminisapp/liminis-context-graph/issues/806), [#796](https://github.com/liminisapp/liminis-context-graph/issues/796) and [#802](https://github.com/liminisapp/liminis-context-graph/issues/802).
- **Setup:** the standard setup above: replayed Haiku 4.5 cassette, free-form graph, BGE base v1.5.
- **Cost:** not recorded.

| v2 nDCG@10 | overall | direct | paraphrase | temporal | answer | multi-hop | passage | p50 |
|---|---|---|---|---|---|---|---|---|
| qmd | 0.507 | 0.639 | 0.347 | 0.529 | 0.700 | 0.473 | 0.353 | 1.8 s |
| qmd-rerank | 0.476 | 0.623 | **0.475** | 0.335 | 0.573 | 0.430 | 0.422 | 3.5 s |
| `lcg-passages-raw` (pre-[#806](https://github.com/liminisapp/liminis-context-graph/issues/806) default) | 0.574 | 0.768 | 0.281 | 0.619 | 0.779 | 0.673 | 0.343 | 24 ms |
| `lcg-passages` (default, belief-aware) | 0.653 | 0.826 | 0.328 | 0.745 | 0.918 | 0.758 | 0.361 | 25 ms |
| **`lcg-passages-belief-rerank`** (opt-in) | **0.759** | 0.910 | 0.328 | **0.800** | **0.942** | 0.740 | **0.913** | 1.9 s |

- **v1:** the default scores 0.894 and belief plus rerank 0.935. The qmd row on v1 (0.834 / 0.836) is from the Ollama-embedder era, so it doesn't compare directly.
- **Per-question oracle on v2:** 0.814. The remaining gap is mostly **paraphrase**, where qmd-rerank still leads (0.475 against 0.328).

### Graph question answering

**Source: E17.** Recorded under scorer v1 (before [#915](https://github.com/liminisapp/liminis-context-graph/issues/915)) and **re-scored under scorer v2, unchanged** (0 questions changed); see [Graph-QA scorer v2](#graph-qa-scorer-v2-915-one-to-one-whole-token-answer-matching).
- **Questions:** `lcg-eval graph-qa` on the E17 ontology graph, 144 questions: the 129 E13 questions plus 15 inverse.
- **Models:** live Haiku planner and reader, with 0 reader parse errors.
- **Cost:** not recorded.

| runner | e13 (129) | e13 test half | all (144) |
|---|---|---|---|
| `passages` | 0.339 | 0.349 | 0.359 |
| `walk` | **0.886** | 0.903 | 0.896 |
| `route` | **0.964** | 0.968 | 0.965 |

- **Route against walk:** +0.078 [+0.031, +0.124].
- **E13 reference:** route v5 scored 0.915 (E13) and 0.940 (E13 test) in the probe.
- **Unexplained difference:** E17's table gives route 0.907 for the E13 graph, against the probe's 0.915. The records don't explain the difference.

### Graph integrity

Each run ingested all 408 v2 notes under a strict ontology and was scored against the v2 skeleton. E17 and 0.24.0 used `ontology-v3.1.yaml`; the 0.22.1 notes say only "strict ontology". A cell reads *not recorded* where the source gives no figure.

| metric | E17 | [0.22.1 release check](https://github.com/liminisapp/liminis-context-graph/blob/main/docs/releases/0.22.1.md#what-was-verified) | [0.24.0 release check](https://github.com/liminisapp/liminis-context-graph/blob/main/docs/releases/0.24.0.md#what-was-verified) |
|---|---|---|---|
| date | 2026-11-22 | 2026-12-01 | 2026-12-03 |
| build | main `4555d308` (lbug 0.22.3, see E17) | 0.22.1 | 0.24.0 |
| extraction model | Haiku 4.5, live | Haiku 5.5, live | `claude-haiku-4-5`, live |
| ingest | serial (about one of 6 bridge slots busy) | LLM dedup judge on; path not recorded | ordered path, N = 4; LLM dedup judge on |
| skeleton entities typed as expected | 47/48 | not recorded | not recorded |
| skeleton entities, none split | not recorded | not recorded | 48/48 |
| skeleton links typed as expected | 60/60 | 60/60 | 60/60 |
| skeleton links directed correctly | 60/60 | 60/60 | 60/60 |
| value facts stated on the right entity | 392/440 | 406/440 (0.22.0: 399/440) | not recorded |
| value facts misattached to another entity | 0/440 | not recorded | 0 |
| exact-name duplicates | not recorded | not recorded | 0 |
| junk note-ID nodes | 0 | not recorded | not recorded |
| graph size | 1,189 nodes / 3,113 edges | not recorded | 1,562 entities / 3,190 edges |
| cost | not recorded | consolidation $0.15, dedup judge $0.016 | not recorded |

- **0.24.0 speed:** N = 4 ingested all 408 notes in 2,591 s. N = 1 took 6,665 s for 400 of them before a transient network error stopped it.
- **0.24.0 graph check:** a replay of its cassette through the ordered path at N = 1 and N = 8 gave the same graph fingerprint, with 0 cassette misses.
- **Graph sizes:** E17 counts nodes and the 0.24.0 fingerprint counts entities. The records don't explain the difference between the two.
- **Earlier runs:** E13 is the earlier baseline, recorded before #816, #823 and #824.
- **Method:** see [Graph-Integrity Evaluation](graph-integrity-evaluation.md).

## Experiments

Newest first. **Δ** is against the stated baseline, paired on v2 unless marked.

### Graph-QA scorer v2 ([#915](https://github.com/liminisapp/liminis-context-graph/issues/915)): one-to-one, whole-token answer matching

**Every graph-qa figure in this document recorded before #915 (E13, E17, Current standing) was produced by scorer v1; the E17 and later figures were re-scored under v2 and are unchanged, E13 was not re-scored. Do not compare a v1 figure with a report that names `graph-qa-score-v2` unless it is marked as re-scored.** Reports now name the scorer in the header and in `meta.scorer_version`; a report with no `scorer_version` is v1. The question set is unchanged. See [ADR-0915](adr/0915-graph-qa-one-to-one-answer-matching.md).

- **What v1 did wrong:** a prediction of 3+ characters matched any gold answer containing it, and nothing tied one prediction to one gold answer. One generic answer could therefore count as a hit for every gold answer containing it.
  - **Worked example, i013** (gold Cedar, Helix, Juniper, Nimbus and Sable Core), prediction `["Core"]`: v1 scored **1.000** (recall 5/5, precision 1/1); v2 scores **0.333** (recall 1/5, precision 1/1).
  - **Exact answers are unchanged:** the five exact names score 1.000 under both.
- **What v2 does:** a maximum one-to-one match of answers to gold (each answer credited once, each gold answer credited once), with a per-pair rule on whole tokens: equal after normalisation, or a contiguous run of whole tokens either way, a leading article ignored. A repeated answer can re-claim only gold it equals outright. Mid-word fragments, `99.0` for `99.0%` and `99.9 %` for `99.9%` no longer match. `single` keeps the whole-token leniency ("Core" for "Cedar Core" still scores 1).
- **Recorded runs: re-scored under v2, unchanged.** Run offline with this PR's `lcg-eval graph-qa --rescore` at `8f9cadc7` on the kept `report.json` files. The "old" column reproduces each report's recorded v1 means, so the comparison is like for like. Counts and metrics only.

  | Recorded report | runner | all (144) old → new | set (55) old → new | questions changed |
  |---|---|---|---|---|
  | E17 (2026-11-22, ontology strict, Haiku 4.5, plan v5) | `route` | 0.965 → 0.965 | 0.945 → 0.945 | 0 |
  | | `walk` | 0.896 → 0.896 | 0.945 → 0.945 | 0 |
  | | `passages` | 0.359 → 0.359 | 0.485 → 0.485 | 0 |
  | g110 walk (2026-11-23) | `route` / `walk` / `passages` | 0.972 / 0.903 / 0.359, unchanged | 0.963 / 0.963 / 0.485, unchanged | 0 |
  | graph-gold v6 (2026-11-23) | `route` / `walk` / `passages` | 0.977 / 0.907 / 0.359, unchanged | 0.957 / 0.957 / 0.485, unchanged | 0 |
  | PR #913 validate (2026-11-24) | `route` / `walk` / `passages` | 0.972 / 0.903 / 0.359, unchanged | 0.963 / 0.963 / 0.485, unchanged | 0 |

- **Conclusion:** scorer v2 changes no score in any recorded `lcg-eval graph-qa` run (0 questions changed in each). The readers returned full names, so the v1 inflation was possible but did not occur. E17 and later graph-qa figures therefore hold under v2.
- **E13 stays scorer v1.** E13 was a local probe that predates `lcg-eval graph-qa` and has no report in this format, so it could not be re-scored and its figures remain labelled scorer v1.
- **To re-score a recorded run** (no workspace, model or cache needed):

  ```
  lcg-eval graph-qa --rescore <path>/graph-qa.json
  ```

  It prints, per runner, the old and new mean with the delta and the number of changed questions, for all questions and for each scoring mode (`set` covers lists, joins and inverses). The results for the recorded runs are in the table above.

### E17: ontology extraction re-measured with the ontology loaded (main @ `4555d308`: [#816](https://github.com/liminisapp/liminis-context-graph/issues/816), [#823](https://github.com/liminisapp/liminis-context-graph/issues/823), [#824](https://github.com/liminisapp/liminis-context-graph/issues/824), [#881](https://github.com/liminisapp/liminis-context-graph/issues/881); live Haiku 4.5 v2 extraction, ontology v3.1 strict, 2026-11-22). The graph fixes work; typed walk 0.89, route 0.96

- **Setup:** `lcg-eval retrieval --ontology ontology-v3.1.yaml --ontology-mode strict --keep-workspace … --record-cassette …`, with configs `lcg-passages`, `lcg-entities-facts` and `lcg-passages-belief-rerank`. Extraction used Haiku 4.5: 2,779 cassette records, 0 failures. The #881 check confirmed the service loaded the staged ontology (hash `98aa5f8e…`, strict) before ingest, and the extract prompts carry the entity and relation type sections.
- **Build caveat:** the E16 and E17 binaries were built from outside the repo, so the `LBUG_VERSION` pin in `.cargo/config.toml` didn't apply. They linked lbug's floating `latest` native bundle (v0.22.3) instead of 0.21.2. The Rust code is main @ `4555d308`, but the workspace's storage format (version 49) can't be read by a correctly pinned build. Passage scores match earlier runs (`lcg-passages` 0.653 in both). Run `cargo` from inside the checkout.
- **Graph integrity** (`lcg-eval graph-integrity --unstated-breakdown`) against the E13 ontology graph. Both use the same ontology; E13 predates #816, #823 and #824.

| metric | E13 | E17 |
|---|---|---|
| graph | 1,202 nodes / 2,620 edges | 1,189 / 3,113 |
| skeleton entities typed as expected | 47/48 | 47/48 |
| links with the expected relation type | 59/60 | **60/60** |
| links in the correct direction (of typed) | 44/59 | **60/60** |
| value facts stated on the right entity | 293/440 | **392/440** |
| value facts misattached to another entity (#823) | 27/440 | **0/440** |
| junk note-ID nodes (#824) | 13 | **0** |
| signature fit / reversed / neither | 433 / 115 / 344 | 509 / **5** / 369 |
| `signature_mismatch` marks (#816) | — | 148 |
| `UNCLASSIFIED` edges | 74 | 184 |

  Of the 48 value facts still not stated: 34 are on another entity, 5 are only in the node summary, 9 are absent (E13: 48 / 77 / 22 of 147).
- **Graph question answering** (`lcg-eval graph-qa`, 144 questions: the 129 E13 questions plus 15 inverse; live Haiku planner and reader; 0 reader parse errors; recorded under scorer v1, **re-scored under scorer v2, unchanged**, see [Graph-QA scorer v2](#graph-qa-scorer-v2-915-one-to-one-whole-token-answer-matching)):

| runner | e13 (129) | e13 test half | all (144) | E13 (e13) |
|---|---|---|---|---|
| passages | 0.339 | 0.349 | 0.359 | 0.349 |
| walk | **0.886** | 0.903 | 0.896 | 0.822 |
| route | **0.964** | 0.968 | 0.965 | 0.907 |

  By shape, route scores chain-2 0.979, chain-3 1.000, list 0.989, join 0.833, history 0.917 and inverse 0.977. Route differs from walk only on history questions, which it mostly sends to passages. Route minus walk is +0.078 [+0.031, +0.124].
- **Retrieval (v2 nDCG@10):** passage configs are unchanged, because passage search doesn't use edges: `lcg-passages` 0.653, belief+rerank 0.757. `lcg-entities-facts` rises from 0.377 on the free-form graph (E16) to **0.515**: direct 0.774, answer 0.667, passage 0.734. It is still below belief+rerank (−0.242 [−0.291, −0.194]).
- **Learned:**
  - On a fresh extraction, direction (#816), literal self-loops (#823) and the note-ID rule (#824) each remove the defect they targeted.
  - The cleaner graph lifts the typed walk by +0.064 and the route by +0.057 over E13.
  - Ingest through a 6-slot subscription bridge kept about one slot busy, so ingest is serial.
  - Open: join questions (0.833), `UNCLASSIFIED` edges (184) and the 148 signature-mismatch marks.

### E16: summary units in the service ([#850](https://github.com/liminisapp/liminis-context-graph/issues/850), PR #866 @ `c064669c` on main `1b1444c6`, live Haiku 4.5 v2 extraction, 2026-11-21/22). Rejected; closed 2026-11-22

- **Setup:** `lcg-passages-belief-rerank` against `lcg-passages-belief-rerank-summaries` (branch-only, not on `main`: PR #866 was closed unmerged), paired on the same graph. Because of #881 the service extracted free-form, not under the ontology. Passage and summary retrieval are scored on note text and don't use edges, so the comparison stands. The run's graph numbers don't measure #823 or #824; E17 does.

| category | Δ nDCG@10 (summaries − baseline) | 95% interval | bar | |
|---|---|---|---|---|
| overall (210) | +0.004 | [−0.015, +0.025] | lower bound > −0.01 | fail |
| paraphrase (40) | +0.044 | [−0.039, +0.135] | ≥ +0.05, interval excludes 0 | fail |
| temporal (40) | −0.013 | [−0.026, −0.003] | ≥ −0.01 | fail |
| multi-hop (30) | −0.022 | [−0.047, −0.001] | ≥ −0.01 | fail |
| direct (40) | −0.013 | [−0.040, +0.008] | — | noise |

- **Learned:** the service implementation keeps about half of the E14 probe's paraphrase gain (+0.044 against +0.084), and summary units crowd out dated or linking passages on temporal and multi-hop questions.
- **Decision:** #850 and PR #866 closed unmerged.
- **Side finding:** the run exposed #881. `lcg-eval --ontology` never reached the spawned service. Fixed in PR #889, which also verifies the service's ontology hash before ingest.

### E15: score separation and lexical-leg semantics ([#863](https://github.com/liminisapp/liminis-context-graph/issues/863), probe on branch `fabrik/issue-863` @ `e9d5177f`, v2, 2026-11-21). Measured, no product change

The question (from [#848](https://github.com/liminisapp/liminis-context-graph/issues/848)): is [#812](https://github.com/liminisapp/liminis-context-graph/issues/812)'s absolute `min_score` floor (default 0.5) safe in hybrid mode? Related: does the lexical leg match any term or all terms ([#843](https://github.com/liminisapp/liminis-context-graph/issues/843))?

- **Method:**
  - `lcg-eval retrieval-score-probe` (eval-only) sends `knowledge_search_passages` with `min_score = 0` in `vector`, `hybrid` and `hybrid-belief` modes, then again with `min_score = 0.5`. It records the top-10 `score` and `similarity` per query.
  - Service `0.19.1`, BGE-base v1.5 Core ML, profile `bge-v1.5`, k = 10, all 408 notes ingested through a stub extractor that extracts nothing (the committed free-form cassette no longer replays on this branch; passage search reads only Episodic nodes).
  - Three query sets: **answerable** (140: direct, paraphrase, answer, passage), **hard negatives** (the 34 `negative` questions) and **off-topic** (34 constructed queries in `offtopic-queries.jsonl`: 16 unrelated-domain, 8 gibberish, 10 common-words-only).
  - The FTS question was checked by running `QUERY_FTS_INDEX` through raw Cypher on the ingested corpus, with and without `conjunctive := true`.
- **Top-1 vector cosine** (hybrid's best vector cosine is within 0.003):

| set | n | min | p10 | median | p90 | max |
|---|---|---|---|---|---|---|
| answerable | 140 | 0.475 | 0.554 | 0.668 | 0.790 | 0.867 |
| hard-negative | 34 | 0.582 | 0.616 | 0.690 | 0.732 | 0.764 |
| off-topic | 34 | 0.407 | 0.429 | 0.469 | 0.567 | 0.601 |

- **Separation from the answerable set (AUC):** off-topic 0.961, hard negatives 0.441 (cosine); fused hybrid score 0.947 and 0.410. Fused hybrid `score` saturates at 1.4/60 = 0.0233 (answerable median 0.0230, off-topic median 0.0167), a rank-only value.
- **Under the 0.5 floor:**

| | vector | hybrid |
|---|---|---|
| answerable queries returning a top-1 | 139/140 | 140/140 |
| hard-negative queries returning hits | 34/34 | 34/34 |
| off-topic queries returning hits | 13/34 | 25/34 |
| lexical-only hits on off-topic queries | n/a | 115 |

  - Hybrid's extra hits are BM25 matches for unrelated-domain queries, tagged `similarity == null` with a fused score of about 0.0067. On answerable queries, the 140 lexical-only hits that survive the floor contain 6 relevant notes (4%); the 1,260 vector-backed hits contain 139 (11%).
  - The best single cosine threshold is 0.548 (keeps 91.4% of answerable, admits 11.8% of off-topic). No threshold separates the hard negatives.
- **FTS leg:** `cedar` 34 matches; `zzqxvk` 0; `cedar zzqxvk` **34** by default and **0** with `conjunctive := true`. The shipped leg is any-term (OR). No E3 variant changed this.
- **Mergers (for [#849](https://github.com/liminisapp/liminis-context-graph/issues/849)):** a name-only pair scan of the E13 graphs found 0 of 48 skeleton entities merged (free-form and ontology v3.1), 0 names on more than one node, 8 and 28 distinct node pairs at name cosine ≥ 0.85, and 13 and 17 exact-duplicate edge groups (by design: ingest does not deduplicate edges).
- **Learned:**
  - The 0.5 floor is **safe** on v2 with this embedder (99.3% of answerable top-1s kept) but is **not an abstention mechanism**, and it is weaker in hybrid mode than in vector mode because the BM25 leg is never floored.
  - Hybrid's fused `score` is not a relevance and no floor on it is meaningful; `similarity` is the relevance signal.
  - The margin is thin: the lowest answerable top-1 is 0.475 and the 10th percentile 0.554. The 0.5 default came from a different embedder run ([#811](https://github.com/liminisapp/liminis-context-graph/issues/811)), so it needs remeasuring per embedder.
  - Near-domain negatives score above the answerable median in every mode.
  - Limits: synthetic corpus, 34 hand-written off-topic queries, one embedder, rerank leg not measured.
- **Decision:** no default changes. Follow-ups are recommended in [`docs/research/webbrain-retrieval-suggestions.md`](https://github.com/liminisapp/liminis-context-graph/blob/main/docs/research/webbrain-retrieval-suggestions.md): a work issue for per-leg evidence on hybrid passages (#848), a probe (E16) of an all-terms and a "BM25 must agree" lexical leg (#843), declining #849, and a work issue for `lcg-eval retrieval` input digests and `--compare` (#847).

### E14: LLM note summaries as extra retrieval units (offline probe, main @ `86f135dc` service, v2, 2026-11-21). Promising for paraphrase, borderline overall

The question: does an LLM-written summary per note, indexed beside the raw passages, close the paraphrase gap (0.328 against qmd-rerank's 0.475)? The idea comes from a review of WebBrain's retrieval design ([#843](https://github.com/liminisapp/liminis-context-graph/issues/843)–[#849](https://github.com/liminisapp/liminis-context-graph/issues/849) are the related suggestions). This is an offline probe with no LCG change.

- **Method:**
  - Haiku 4.5 wrote one summary per note (408 calls): 3–6 plain sentences plus one key-concepts sentence, no headings. BGE embeds them.
  - The baseline (a) is shipped `knowledge_search_passages` top 10 with `belief_aware` and rerank, on a copy of the free-form v2 workspace. It reproduces the record: 0.758 against 0.759, and the default 0.653 against 0.653.
  - Note-level nDCG@10 by `lcg-eval`'s rules.
  - The mxbai rerank sidecar scored the summaries.

| v2 nDCG@10 | overall | direct | paraphrase | temporal | answer | multi-hop | passage |
|---|---|---|---|---|---|---|---|
| (a) passages, belief + rerank | 0.758 | 0.910 | 0.328 | 0.800 | 0.935 | 0.740 | 0.913 |
| (b) summaries only, dense | 0.540 | 0.716 | 0.346 | 0.580 | 0.747 | 0.621 | 0.223 |
| (c) RRF(a, b) | 0.677 | 0.855 | 0.366 | 0.707 | 0.878 | 0.721 | 0.568 |
| (d0) a's passages re-scored by mxbai alone (control) | 0.710 | 0.863 | 0.397 | 0.716 | 0.784 | 0.596 | 0.954 |
| (d) mxbai over a's passages + top-10 summaries | 0.731 | 0.862 | **0.526** | 0.682 | 0.784 | 0.616 | 0.954 |
| (d2) a's order, summary notes inserted by rerank score | **0.771** | 0.914 | 0.412 | 0.800 | 0.935 | 0.717 | 0.913 |

- **Result:**
  - **RRF fusion loses.** (c) is −0.081 [−0.109, −0.054] overall and −0.093 on temporal. Summaries carry no supersession signal, so (b) is −0.22 on temporal.
  - **Summaries as rerank candidates help paraphrase.** (d) against its own control (d0) is +0.129 [+0.029, +0.233] on paraphrase, +0.021 [−0.005, +0.047] overall, and −0.034 [−0.101, +0.033] on temporal. Its paraphrase score of 0.526 is above qmd-rerank's 0.475.
  - **Kept inside LCG's belief-aware order (d2):**
    - Overall +0.014 [−0.003, +0.033].
    - Paraphrase +0.084 [+0.002, +0.181]. That's 7 wins and 6 losses of 40, so it's fragile.
    - Temporal unchanged.
    - Multi-hop −0.023 [−0.046, −0.003], because summary notes push passages out of the top 10.
- **Learned:**
  - Re-scoring LCG's passages with the raw reranker alone (d0) loses 0.048 overall against the shipped ranking, so LCG's belief blend is worth about 0.05.
  - The (d2) merge is crude. A proper version puts summary units into LCG's own candidate pool before the belief-aware rerank.
  - There's no dev/test split for these questions, so this is tuned on v2.
- **Decision:** it meets the bar only at the margin, through (d2) on paraphrase. That's worth an implementation probe in LCG: summary passages as rerank candidates inside `knowledge_search_passages`, with belief-aware ordering, and a citation mapped back to the source passage. Not filed yet.

### E13: graph multi-hop probes and an ontology ([#815](https://github.com/liminisapp/liminis-context-graph/issues/815), local probe on main @ `19759906`, v2). Promising, not shipped

The question: does the graph answer what chunk search can't (chains, joins, inverse lookups), and does an ontology make it usable?

- **Free-form graph audit (v2, standard cassette):**
  - 2,016 edges carry 1,223 distinct relation types.
  - Hub entities have 80–115 edges.
  - The facts for the 15 real chain questions are present: 15/15 entities resolve and hop 1 is there for 15/15, hop 2 for 12/15.
  - Question-guided walks found the answer in the top fact for at most 7/15, against 1/15 for flat fact search.
  - `knowledge_canonicalize_relations` typed only 26–28% of edges lexically.
- **Ontology v3 → v3.1.** It was written from a purpose statement and 25+4 competency questions (CQs), not from the corpus. Fit was judged by blind classifier agents given only the purpose and the type menu.
  - Bar: ≥ 85% of purpose-relevant ("core") facts typed on both corpora, and κ ≥ 0.8.
  - v3: 93–98% core typed on v2, κ 0.87, but only **45% on v1**. Missing: roles and titles, plans and schedules, proposals, replacement.
  - v3.1 (+`HAS_ROLE`, `SCHEDULED_FOR`, `PROPOSED`, wider `SUPERSEDES`; 27 types): **97% / 97%** on a fresh v2 sample and **98%** on v1, κ 0.82, with incidental typing at 17–24%. The v1 figure is optimistic, since those facts were read while revising.
- **Live re-extraction of v2 under v3.1 (strict), Haiku 4.5 via subscription:**
  - 3,675 calls with 0 errors. The new cassette is `v2-haiku45-onto31`.
  - Result: 2,612 edges over **28 types**, of which 74 are `UNCLASSIFIED` (3%). Nodes went from 769 to 1,202, so entity splitting needs a look.
  - `lcg-entities-facts` nDCG 0.283 → 0.294 (noise). Passages are unaffected.
- **Graph-native question set:** 129 questions in 13 families, shapes from the CQs and gold from the skeleton.
  - Metric "complete": every hop has a gold note among the returned evidence.
  - Metric "answer": every gold answer appears in the returned facts.
  - Passages are scored strictly: all gold notes in the top 10.
  - The walk is LLM-free: exact-name seed, then at each hop the top 3 edges by cosine (10 for lists and joins). "Typed" filters each hop to its CQ relation types.

| runner (graph) | chain-2 (48) | chain-3 (24) | list (31) | join (14) | history (12) | **all (129)** | answer found |
|---|---|---|---|---|---|---|---|
| `lcg-passages` top 10 | 9 | 0 | 20 | 0 | **12** | 41 | n/a |
| flat facts top 10 (typed graph) | 5 | 0 | 28 | 0 | 10 | 43 | 50 |
| walk, untyped (free-form) | 17 | 3 | 28 | 12 | 9 | 69 | 93 |
| walk, typed + fallback (free-form) | 18 | 4 | 24 | 4 | 1 | 51 | 97 |
| walk, untyped (typed graph) | 22 | 9 | 26 | 11 | 11 | 79 | 95 |
| **walk, typed (typed graph)** | **35** | **19** | **29** | 12 | 9 | **104** | **119** |

- **Learned:**
  - Chunk search can't do chains or joins: `lcg-passages` gets 0/24 on 3-hop and 0/14 on joins, with complete evidence for 41 of 129 questions.
  - A typed walk over the ontology graph gets complete evidence for 104/129 and finds the answer for 119/129, returning about 6 facts against 10 passages.
  - The ontology is the lever. Typing the free-form graph after the fact doesn't help (51, which falls below the untyped walk's 69). Extracting under the ontology does (104).
  - Passages still win change history (12/12 against 9/12), so route by question type.
- **Caveats:**
  - Step 1's walk plan is oracle and "answer found" is substring presence. Step 2 addresses both.
  - v2 is nearly one-to-one (each supplier serves one project), which understates aggregation.
  - The walk and the `--ontology` hook are local patches, not in the repo.
- **Step 2: answer accuracy with a planner and a reader**. Haiku 4.5 via the subscription is both the planner and the reader, and both are cached.
  - The planner sees only the question and the relation-type menu: no families, no gold. It returns a route (graph or passages), a start entity and typed hops.
  - Every runner's context goes to the same reader.
  - Scoring: first answer matches for single answers, set F1 for lists and joins, exact in-order match for history. **Scorer v1** (raw substring match, no one-to-one constraint): E13 was a local probe that predates `lcg-eval graph-qa`, has no report in this format, and was not re-scored; see [Graph-QA scorer v2](#graph-qa-scorer-v2-915-one-to-one-whole-token-answer-matching).

| runner (mean score) | chain-2 | chain-3 | list | join | history | **all** | vs passages (95% CI) |
|---|---|---|---|---|---|---|---|
| `lcg-passages` top 10 | 0.19 | 0.00 | 0.72 | 0.05 | **1.00** | 0.34 | n/a |
| walk, oracle path (typed graph) | 0.90 | 0.92 | 0.77 | 0.62 | 0.50 | 0.80 | +0.46 [+0.35, +0.57] |
| walk, planned path (typed graph) | 0.90 | 0.88 | 0.77 | 0.60 | 0.17 | 0.76 | +0.42 [+0.30, +0.54] |
| **route, planned (typed graph)** | 0.90 | 0.88 | 0.77 | 0.60 | **1.00** | **0.84** | **+0.50 [+0.40, +0.60]** |
| route, planned (free-form graph) | 0.71 | 0.62 | 0.92 | 0.55 | 0.83 | 0.74 | +0.40 [+0.29, +0.50] |

  - **Planning costs little.** The planned path comes within 0.04 of the oracle path. All 119 graph starts resolved to a node, and the planner sent 10 of 12 history questions to passages.
  - **The ontology matters for the final answer.** Typed against free-form, route-planned scores +0.10 [+0.02, +0.18] (22 wins, 12 losses); walk-oracle +0.08 [+0.01, +0.15]. The gain is in chains (0.90/0.88 against 0.71/0.62). The free-form graph does better on lists (0.92 against 0.77).
  - **Misses:**
    - Some chain-2 questions return nothing on either path. These are gaps in extraction or data, not in planning.
    - Supplier-contact joins stop at the vendor instead of following on to the project.
    - Owner-city joins pull in non-project entities through `OWNS`, because the walk doesn't check the type of the entity it lands on.
    - A history walk returns partial lists, so passages are the right route for history.
  - **Caveats:**
    - The planner's route rule (attribute or history → passages) was written after the step-1 finding, so the route row is not a blind test.
    - The reader is Haiku.
    - The data is synthetic and nearly one-to-one.
- **Step 3: the qmd and rerank baselines on the same set.** The setup:
  - Same planner, same reader, same scoring as step 2.
  - The mxbai-rerank-large-v1 Core ML model was re-staged; its max logit error against PyTorch is 0.006.
  - qmd runs the way lcg-eval calls it, with and without its own reranker. The reader gets the **whole note** for each qmd hit, which is generous to qmd: about 2.3 KB per hit against about 350 characters per LCG passage.

| runner (mean score) | chain-2 | chain-3 | list | join | history | **all** |
|---|---|---|---|---|---|---|
| `qmd` | 0.19 | 0.00 | 0.72 | 0.24 | 0.67 | 0.33 |
| `qmd-rerank` | 0.17 | 0.00 | 0.89 | 0.15 | 0.08 | 0.30 |
| `lcg-passages` | 0.19 | 0.00 | 0.72 | 0.05 | **1.00** | 0.34 |
| `lcg-passages-belief-rerank` | 0.21 | 0.00 | 0.88 | 0.00 | 0.92 | 0.37 |
| **route, planned (typed graph + `lcg-passages`)** | 0.90 | 0.88 | 0.77 | 0.60 | **1.00** | **0.84** |
| route, planned (typed graph + belief-rerank) | 0.90 | 0.88 | 0.77 | 0.60 | 0.92 | 0.83 |

  - **The best chunk search scores 0.30–0.37 on graph-shaped questions.** None of the four passage or qmd configs answers a 3-hop question (0/24).
  - **Routed LCG beats qmd by a wide margin:** +0.51 [+0.41, +0.61] against `qmd` and +0.53 [+0.43, +0.63] against `qmd-rerank`.
  - **qmd's reranker hurts history** (0.08), because it ignores time. LCG's belief ranking keeps history at 0.92–1.00.
  - **Lists favour the rerankers** (0.88–0.89 against the walk's 0.77), so lists are the next place to look for a planner or walk gain.
- **Step 4: walk and planner fixes, with a held-out half.** The questions were split per family into a dev half (67) and a test half (62), seed 815. Misses were read on the dev half only. Each fix is generic: none names a family or a relation path.
  - **v2:** the planner also names the answer's entity type. The walk doesn't step back to nodes it has visited, keeps the final hop on that type (falling back if none match), and takes one completion hop towards that type when the planned hops end elsewhere. Joins rose (0.60 → 0.73), but history fell, because history values carry mixed types.
  - **v3:** adds a hard per-hop edge direction, skips the type filter for history, and gives the reader each endpoint's entity type. Lists rose (0.77 → 0.90), but joins and value chains fell. **Extracted edge direction is unreliable** (for example `Nimbus Supply → Nimbus Core` for "supplied by"), so a hard filter drops correct edges.
  - **v5 (kept):** the v3 plans, with direction as a small ranking bonus (+0.05 cosine) instead of a filter. Typed reader context and no type filter on history, as in v3.

| runner (mean score) | chain-2 | chain-3 | list | join | history | **all** | dev | **test** |
|---|---|---|---|---|---|---|---|---|
| route, planned (step 2) | 0.90 | 0.88 | 0.77 | 0.60 | 1.00 | 0.84 | 0.80 | 0.89 |
| route, planned v4 (v2 plans, typed context, no direction) | 0.92 | 0.88 | 0.94 | 0.86 | 0.92 | 0.91 | 0.89 | 0.92 |
| **route, planned v5** | 0.88 | 0.96 | **0.94** | **0.86** | 1.00 | **0.91** | 0.89 | **0.94** |

  - **v5 against step 2:** +0.075 [+0.027, +0.127] on all 129 questions. On the test half it is +0.052 [-0.016, +0.127], which is positive but not separable at n = 62.
  - **v5 against the baselines:** +0.59 [+0.49, +0.68] against `qmd`, +0.62 against `qmd-rerank` and +0.54 against `lcg-passages-belief-rerank`. On the test half: +0.63, +0.67 and +0.59.
  - **The biggest single gain is telling the reader each fact's entity types.** "Helix Core obtains goods from Tern Supply" was answered as nothing until the reader could see that Helix Core is a project.
  - **Noise:** the embedding disk cache rounds vectors to 6 decimal places, which changed a few cosine ties. Route v2's joins moved 0.73 → 0.70 between identical runs.
- **Why the typed graph has more nodes (769 → 1,202):** it isn't entity splitting.
  - All 48 skeleton entities resolve to exactly one node in both graphs.
  - The growth is the ontology's reified kinds: Policy 253, Decision 191, Topic 207, Meeting 70.
  - Core typing is 47/48 correct; Orbit Supply is labelled Project.
  - There are 13 note-ID junk nodes such as `project-quill-core-1`, against 2 free-form. They likely come from the Document type inviting the note itself.
- **Harness:** the embedder sidecar twice left a request hanging with no reply. `traverse_lib.embed` now has a 60 s timeout, retries, batches of 32 and an on-disk cache.
- **Edge direction ([#816](https://github.com/liminisapp/liminis-context-graph/issues/816)).** On known-true links, 48/142 typed edges (34%) are reversed: `APPROVES` 79%, `CONTACT_FOR` 75%, `OWNS` 21%, `SUPPLIED_BY` 12%, and `LOCATED_IN` and `REPORTS_TO` 0%. The extractor orients edges by the sentence's subject.
  - **Causes:**
    - The edge prompt never defines direction.
    - Half signatures are not rendered.
    - Endpoints are never checked against the signature.
    - Aliases can't express an inverse.
  - **Simulated fix:** checking endpoint types against full signatures (test ontology v3.2: type lists, `inverse_aliases`, symmetric `WORKS_WITH`) and swapping on a reversed fit, over the existing graph. Reversed links went from 48/142 to **1/142** without re-extraction.
  - **38% of typed edges fit neither way.** They are mostly incidental facts with loose entity types, so the fix flags them and keeps them.
  - The walk results above don't depend on direction, since direction is only a ranking bonus there.
- **Step 5: the [#816](https://github.com/liminisapp/liminis-context-graph/issues/816) repair on the stored graph (PR [#817](https://github.com/liminisapp/liminis-context-graph/pull/817) @ `e4ba1191`), 2026-11-21.** `knowledge_canonicalize_relations` was run on a copy of the v3.1 workspace, with the ontology swapped for v3.2.
  - **Repair counts:** 164 edges swapped and 975 marked `signature_mismatch`; none dropped (2,620 edges before and after). The dry run matched the real run. A second run swapped 0.
  - **Reversed known-true links:** 48/142 → **1/142 (0.7%)**: `APPROVES` 22 → 0, `CONTACT_FOR` 18 → 1, `OWNS` 6 → 0, `SUPPLIED_BY` 2 → 0. Results posted on PR [#817](https://github.com/liminisapp/liminis-context-graph/pull/817).
  - **The repair also retypes.** Under v3.2's alias cleanup, 467 edges changed relation type (439 of them without a swap). For example, `DISCUSSED` went 242 → 350 and `WORKS_ON` 540 → 466. A swap-only arm applies the 136 swaps on edges whose type didn't change, keeping the v3.1 types.

| runner (mean score) | chain-2 | chain-3 | list | join | history | **all** |
|---|---|---|---|---|---|---|
| v3 (hard direction), old graph | 0.85 | 0.96 | 0.90 | 0.55 | 1.00 | 0.86 |
| v3, swap-only repair | 0.85 | 0.96 | 0.94 | 0.80 | 1.00 | 0.90 |
| v5 (soft direction), old graph | 0.88 | 0.96 | 0.94 | 0.86 | 1.00 | **0.91** |
| v5, swap-only repair | 0.88 | 0.96 | 0.94 | 0.80 | 1.00 | 0.91 |
| v5, full repair (v3.1 menu) | 0.83 | 0.96 | 0.94 | 0.80 | 1.00 | 0.89 |
| v5, full repair (v3.2 menu) | 0.79 | 0.92 | 0.89 | 0.77 | 1.00 | 0.87 |

  - **Hard direction now works.** On the swap-only graph, v3 gains +0.036 [+0.012, +0.067] over the old graph, which was its whole deficit to v5.
  - **No net gain over v5.** v5 against v5 swap-only: -0.006 [-0.023, +0.005]. The soft bonus had already absorbed most of the reversal damage, and this question set has almost no question whose answer turns on direction (inverse lookups such as "who reports to X").
  - **The v3.2 retyping and menu cost slightly:** full repair with the v3.1 menu is -0.022 [-0.053, +0.002] against v5; with the v3.2 menu, -0.040 [-0.078, -0.010]. The planner and walk were tuned on v3.1 types (dev half), so this is a re-tuning cost, not evidence against v3.2.
  - **Decision:** the typed walk keeps direction as a soft preference by default. It's robust to residual errors and equal to hard direction on a clean graph.
- **Step 6: parity of the shipped `knowledge_walk` ([#820](https://github.com/liminisapp/liminis-context-graph/issues/820), PR [#825](https://github.com/liminisapp/liminis-context-graph/pull/825) @ `86f135dc`) with the v5 probe, 2026-11-21.** The recorded v5 plans were replayed through `knowledge_walk` (soft direction) on a copy of the v3.1 workspace.
  - **Edges:** 112/118 planned questions return the identical edge-uuid set. The 6 others are exact ties between duplicate edges with the same fact text and endpoints. LCG breaks ties by uuid; the probe used Python set order, which varies with the hash seed (6, 12 and 6 differing edges across three seeds). By fact text and endpoints: **118/118**. Edge scores match the probe's cosine to 4 decimal places.
  - **Reader score** (`route-planned5`, walk context from `facts_text`): **0.916** against the probe's 0.915; test half 0.943 against 0.940.
  - **Read-only:** WAL byte-identical after 118 walks.
- **Graph integrity baseline against the skeleton (no LLM).** Filed as [#819](https://github.com/liminisapp/liminis-context-graph/issues/819), `lcg-eval graph-integrity`.

| | free-form | ontology v3.1 | v3.1 + repair |
|---|---|---|---|
| skeleton entities typed correctly | 35/48 | 47/48 | 47/48 |
| true links present (any edge) | 72/72 | 72/72 | 72/72 |
| true links with expected relation type | 35/72 | 71/72 | 71/72 |
| typed true links, direction correct | 35/35 | 56/71 | **71/71** |
| value facts stated on the right entity | 259/428 | 290/428 | 290/428 |
| value facts pinned to an unrelated entity | 2 | 29 (12 with no correct copy) | 29 |
| note-ID junk nodes | 2 | 13 | 13 |

  - **Free-form graphs never reverse,** because the model names the relation as the sentence reads. They just aren't typed: 35/72.
  - **Two new extraction problems:**
    - **Misattached value facts.** "Marlin Core has a monthly budget of $4,200" is stored as `Marlin Core HAS_MEASURE Tomas Kowalski`.
    - **About a third of value facts are not on their entity's edges at all.** The check is an exact string match, so this is a lower bound.
- **Next:**
  - [#816](https://github.com/liminisapp/liminis-context-graph/issues/816) / PR [#817](https://github.com/liminisapp/liminis-context-graph/pull/817): merged 2026-11-21 as `468f6ba4`.
  - [#819](https://github.com/liminisapp/liminis-context-graph/issues/819): `lcg-eval graph-integrity` merged 2026-11-21 as `76c9c077` (PR [#822](https://github.com/liminisapp/liminis-context-graph/pull/822)). Value-fact misattachment fix next.
  - [#820](https://github.com/liminisapp/liminis-context-graph/issues/820): `knowledge_walk` passes parity (step 6); PR [#825](https://github.com/liminisapp/liminis-context-graph/pull/825) waiting to merge.
  - Inverse-direction questions ("who reports to X", "what does Lena own") in the next question set, since v2 can't show a direction gain.
  - A wider held-out test, since n = 62 can't separate +0.05.
  - `lcg-eval --ontology`.
  - A second corpus with fan-out and the CQs v2 can't instantiate (P3, S2, meetings, provenance).

### E12: graph search plus rerank ([#797](https://github.com/liminisapp/liminis-context-graph/issues/797), PR [#801](https://github.com/liminisapp/liminis-context-graph/issues/801) @ `672c6de3`). Rejected, closed 2026-11-20

The `lcg-graph*` config ids in E4, E11 and E12 are branch-only, not on `main`. They exist only on PR #801's branch `fabrik/issue-797`, which was closed unmerged.

| config | v2 | v1 | paraphrase (v2) | temporal (v2) |
|---|---|---|---|---|
| `lcg-passages-belief-rerank` | **0.757** | **0.935** | 0.328 | 0.793 |
| `lcg-graph-rerank` | 0.745 | 0.890 | 0.235 | 0.789 |
| `lcg-graph-seeds-rerank` | 0.718 | 0.819 | 0.156 | 0.800 |
| `lcg-graph` (no rerank) | 0.664 | 0.867 | 0.214 | 0.806 |

- **Result:** graph plus rerank against passages plus rerank is −0.012 [−0.040, +0.015] on v2, and −0.045 [−0.109, +0.011] on v1. It met no part of the bar.
- **Learned:**
  - The reranker is the lever: about +0.08 on either first stage.
  - Graph candidates add nothing once the candidates are reranked.
  - Seed linking fails on described (paraphrased) entities.
  - Graph does win on direct questions (0.946) and passage lookups (0.951), which is a possible router signal.
- **Decision:** PR closed unmerged and the branch `fabrik/issue-797` kept. Results are on [#797](https://github.com/liminisapp/liminis-context-graph/issues/797).

### E11: graph search before rerank ([#797](https://github.com/liminisapp/liminis-context-graph/issues/797), PR [#801](https://github.com/liminisapp/liminis-context-graph/issues/801) @ `a3a1e155`). Not distinguishable

- **Result:** `lcg-graph` (branch-only, not on `main`) 0.661 against `lcg-passages-belief` 0.653 on v2: −0.008 [−0.033, +0.018]. On v1 it scored 0.863 against 0.894.
- **Oracle:** 0.795, of which `lcg-graph` captures 83%.
- **Decision:** hold until rerank lands (that became E12).

### E10: mxbai reranker shipped ([#796](https://github.com/liminisapp/liminis-context-graph/issues/796), PR [#800](https://github.com/liminisapp/liminis-context-graph/issues/800) @ `2471ad5d`). Accepted, merged 2026-11-20 as `d3f1477c`

| config | v2 | v1 | temporal (v2) |
|---|---|---|---|
| `lcg-passages` (raw then) | 0.574 | 0.829 | 0.619 |
| `lcg-passages-belief` | 0.653 | 0.894 | 0.745 |
| `lcg-passages-rerank` | 0.707 | 0.938 | 0.777 |
| `lcg-passages-belief-rerank` | **0.759** | 0.935 | 0.800 |

- **Result:**
  - Belief plus rerank against belief: +0.106 [+0.073, +0.142] on v2 and +0.041 [+0.007, +0.082] on v1.
  - Against raw: +0.185 on v2.
- **Merge bar:** met except temporal on v2 (0.800 against the 0.85 target). Accepted, since rerank is opt-in and temporal still improves on the default.
- **Shipped defaults:**
  - mxbai-rerank-large-v1, Core ML fp16, GPU;
  - blend 0.30 / 0.20 / 0.10;
  - 50 candidates, which is also the cap;
  - the superseded factor applies to the whole blended score.

### E9: belief-aware passage ranking as the default ([#806](https://github.com/liminisapp/liminis-context-graph/issues/806), PR [#807](https://github.com/liminisapp/liminis-context-graph/issues/807) @ `723bbb9f`). Accepted, merged 2026-11-19

- **Result:**
  - New default against `lcg-passages-raw`: +0.078 [+0.061, +0.097] on v2 and +0.065 [+0.027, +0.108] on v1.
  - Every category was level or better on both corpora.
  - Latency was unchanged.

### E8: mxbai blend and candidate-count sweep (Core ML in the PR [#800](https://github.com/liminisapp/liminis-context-graph/issues/800) sidecar @ `da2c2078`, v2)

| setting | overall | paraphrase | temporal | multi-hop | passage |
|---|---|---|---|---|---|
| baseline `lcg-passages` | 0.574 | 0.281 | 0.619 | 0.673 | 0.343 |
| cross-encoder only, N = 25 | 0.688 | 0.255 | **0.932** | 0.543 | 0.846 |
| cross-encoder only, N = 50 | 0.692 | 0.201 | 0.904 | 0.534 | **0.954** |
| blend 0.75 / 0.60 / 0.40, N = 50 | 0.649 | 0.283 | 0.742 | 0.678 | 0.613 |
| blend 0.50 / 0.40 / 0.30, N = 50 | 0.703 | 0.291 | 0.746 | **0.689** | 0.923 |
| **blend 0.30 / 0.20 / 0.10, N = 50** | **0.707** | 0.290 | 0.777 | 0.666 | 0.925 |

- **Learned:**
  - A light rank prior wins.
  - Pure cross-encoder ordering wins temporal and passage but loses multi-hop.
  - N = 100 silently ran at 50, the clamp, which is now a warning.
  - The Core ML scores matched the Python reference exactly (0.688 at N = 25).
- **Performance:**
  - On the Neural Engine, mxbai (DeBERTa-v3) is 15× slower than on the GPU (3.8 s against 0.26 s per batch of 8). The model loads in 3–4 minutes.
  - fp16 needed a −1e4 mask fill, otherwise padded pairs score NaN. The converter patches are in [#796](https://github.com/liminisapp/liminis-context-graph/issues/796).

### E7: reranker model probe (full corpus, paraphrase questions, transformers/MPS)

| model | paraphrase top-1 | top-10 | median rank | note |
|---|---|---|---|---|
| BAAI/bge-reranker-base | 4 | 15 | 15 | weak on paraphrase |
| ibm-granite reranker r2 | 5 | 24 | 9.5 | worse on passage |
| **mixedbread mxbai-rerank-large-v1** | **15** | **35** | **2** | chosen (Apache 2.0, DeBERTa-v3, 435M) |

- **Policy:** no Qwen-family models, which excludes mxbai v2 because it is Qwen-based. BGE is the acceptable fallback.

### E6: bge-reranker-base rerank and Foundation Models expansion (PR [#800](https://github.com/liminisapp/liminis-context-graph/issues/800) @ `5d3760fb`, v2)

| config | overall | paraphrase | temporal | passage |
|---|---|---|---|---|
| `lcg-passages` | 0.574 | 0.281 | 0.619 | 0.343 |
| `lcg-passages-rerank` (bge-reranker-base) | 0.618 | 0.064 | 0.899 | 0.752 |
| `lcg-passages-expand` | 0.545 | 0.213 | 0.563 | 0.374 |
| `lcg-passages-expand-rerank` | 0.626 | 0.047 | 0.899 | 0.797 |

- **Learned:**
  - bge-reranker-base wrecks paraphrase, and the first version ignored the first-stage rank. That led to the position-aware blend steer and to E7.
  - Before a positional fallback was added (`94d5ca05`), Apple Foundation Models omitted its `lex:` / `vec:` / `hyde:` labels on 79% of queries, and expansion at that head scored 0.465.
  - Expansion stays opt-in and unproven.

### E5: caller query variants ([#802](https://github.com/liminisapp/liminis-context-graph/issues/802), PR [#805](https://github.com/liminisapp/liminis-context-graph/issues/805)). Shipped opt-in, docs only, merged 2026-11-20

| config | v2 overall | paraphrase | multi-hop | passage |
|---|---|---|---|---|
| `lcg-passages-belief` | 0.653 | 0.328 | **0.757** | 0.361 |
| `lcg-passages-belief-variants` (`87c85525`) | 0.664 | **0.357** | 0.695 | 0.479 |
| `lcg-passages-hybrid-belief` | 0.647 | 0.214 | 0.748 | 0.443 |
| `lcg-passages-hybrid-belief-variants` | **0.665** | 0.296 | 0.689 | **0.554** |

- **History:**
  - First cut, `a0c7e95f`: weights of 2 for the primary and 1 for each variant, with no belief. Variants scored 0.522 against a 0.568 baseline, −0.046 [−0.077, −0.016].
  - Rebalanced: a variant budget of 1.0 against the primary's 2.0, belief applied after fusion, and variants run through the request's own pipeline.
- **Result:**
  - Passage lookups improve: +0.117 for vector and +0.112 for hybrid.
  - Hybrid paraphrase improves by +0.082.
  - Multi-hop drops: −0.062 for vector and −0.059 for hybrid.
- **Cause:** the variants (Sonnet 4.6, written from the question only) drop the named entity, and fusion dilutes notes the primary query already ranked well.
- **Decision:** shipped as opt-in, with guidance to keep named entities. Regenerate the fixture variants with that rule and re-measure together with rerank (open).

### E4: graph search, seed gate ([#797](https://github.com/liminisapp/liminis-context-graph/issues/797), PR [#801](https://github.com/liminisapp/liminis-context-graph/issues/801) @ `d7078ccd` / `e002f128`, v2)

The `lcg-graph*` configs below are branch-only, not on `main` (see E12).

| config | overall | direct | paraphrase | temporal | passage | p50 |
|---|---|---|---|---|---|---|
| `lcg-passages` (no instruction) | 0.568 | 0.756 | 0.150 | 0.628 | 0.477 | 25 ms |
| `lcg-graph-seeds` | 0.599 | 0.875 | **0.000** | 0.795 | 0.605 | 39 ms |
| `lcg-graph-expand` | 0.585 | 0.729 | 0.000 | 0.788 | 0.791 | 130 ms |
| `lcg-graph` | 0.648 | 0.861 | 0.078 | **0.834** | 0.613 | 140 ms |

- **Learned:**
  - The seed gate rejected every described entity, so paraphrase scored 0.
  - With the BGE query instruction (`e002f128`), `lcg-graph` reached 0.653, level with belief.
  - Per-category best configs would give an oracle of 0.842, which led to the composite steer (that became E11 and E12).

### E3: hybrid and belief-aware passages ([#789](https://github.com/liminisapp/liminis-context-graph/issues/789), PR [#798](https://github.com/liminisapp/liminis-context-graph/issues/798), v2). Merged

| config | v2 | v1 | temporal (v2) |
|---|---|---|---|
| `lcg-passages` | 0.568 | 0.789 | 0.628 |
| `lcg-passages-hybrid` | 0.572 | n/a | 0.630 |
| `lcg-passages-belief` | 0.649 | n/a | 0.802 |
| `lcg-passages-hybrid-belief` | 0.652 | n/a | 0.802 |

- **Result:**
  - Belief against raw: +0.081 [+0.063, +0.100].
  - Temporal: +0.174 [+0.114, +0.238].
  - Hybrid on its own is about level. The early hybrid-RRF / bonus variants scored 0.527–0.531 on v2 and lost paraphrase.
- **Decision:** belief as opt-in, which became the default in E9.

### E2: BGE query instruction (embedding profile `bge-v1.5` against `none`, v2)

- **Result:** it doubles paraphrase for vector search (0.150 → 0.281) and lifts the overall score slightly (0.568 → 0.574), but hurts named-entity passage lookups (0.477 → 0.343).
- **On v1:** 0.828–0.829 against 0.789 with the Ollama embedder.
- **Decision:** `bge-v1.5` is the standard profile. The composite steer asked for both embeddings fused.

### E1: baselines on v2 (corpus v2 built 2026-11-18, judged)

| config | overall | direct | paraphrase | temporal | answer | multi-hop | passage |
|---|---|---|---|---|---|---|---|
| `lcg-passages` | 0.568 | 0.756 | 0.150 | 0.628 | 0.789 | 0.662 | 0.477 |
| `lcg-entities-facts` | 0.283 | 0.284 | 0.009 | 0.389 | 0.360 | 0.186 | 0.529 |
| qmd | 0.507 | 0.639 | 0.347 | 0.529 | 0.700 | 0.473 | 0.353 |
| qmd-rerank | 0.476 | 0.623 | 0.475 | 0.335 | 0.573 | 0.430 | 0.422 |

- **Learned:**
  - v1 is too easy to separate systems: qmd scored 0.834 and LCG passages 0.789 with the Ollama embedder.
  - qmd's reranker helps paraphrase but costs temporal, because it ignores time.

## Open threads

Closed since the entries above were written:
- summary units (#850) were rejected in E16;
- `knowledge_walk` (#820) and `lcg-eval --ontology` (#821) are on `main`;
- E15's measurement is done.

1. **Paraphrase recall,** the main remaining gap: 0.328 against qmd-rerank's 0.475. Next step: regenerate the variants so they keep named entities, then feed them into `lcg-passages-belief-rerank`. The committed `query-variants.jsonl` has not been regenerated.
2. **Temporal with rerank:** 0.800 on v2 against the 0.85 target. The cross-encoder alone reaches 0.904–0.932 (E8). Consider a belief-aware first stage that is stronger on time, or ordering by belief after rerank.
3. **Router idea:** graph search wins on direct questions and passage lookups (E12, with the branch-only `lcg-graph*` configs). A per-question router could take some of the oracle headroom (0.814).
4. **Notes:** rerank is opt-in, and Notes needs a release, then to opt in. When it sends `queries`, its agent prompt needs the rule to keep named entities.
5. **Lexical leg and abstention** ([#843](https://github.com/liminisapp/liminis-context-graph/issues/843), open):
   - E15 measured the problem. The lexical leg is any-term and unfloored, so hybrid answers 25 of 34 off-topic queries under the 0.5 floor.
   - Next step: probe an all-terms leg and a "BM25 must agree with the vector leg" gate.
   - Design: [`docs/research/webbrain-retrieval-suggestions.md`](https://github.com/liminisapp/liminis-context-graph/blob/main/docs/research/webbrain-retrieval-suggestions.md).
6. **Extraction quality after E17:**
   - Join questions score 0.833 on route.
   - 184 edges are `UNCLASSIFIED` (74 in E13).
   - 148 edges carry `signature_mismatch` marks, 53 of them on `APPLIES_TO`.
   - Next step: hand-label a sample of each to decide between an ontology change, a prompt change or neither.
   - Re-extraction no longer has to be serial. `lcg-eval retrieval --ordered-ingest --ingest-concurrency N` (#1006, [ADR-1006](adr/1006-ordered-extraction-pipeline.md)) extracts N chunks at once but commits in manifest order, so it gives the N = 1 graph. The 0.24.0 release check is the timing record (see [Current standing](#current-standing)).
