# ADR-1054: Passage Search Excludes Superseded Episodes by Default

**Status**: Accepted — amends [ADR-0806](0806-belief-aware-passage-ranking-default.md) (decision 2, and the "score is lowered" sentence)
**Date**: 2026-12-08
**Issue**: #1054 (implements #1052; follows #705 / #707 / #806)

## Context

`knowledge_process_document` marks the old episode of a revised chunk superseded
(`superseded_at`, `superseded_by`, `supersession_reason: "revision"`), but `knowledge_search_passages`
still returned its text as an ordinary passage. The belief-aware stale rule (ADR-0705, ADR-0707,
ADR-0806) only ranks it just below its successor, by a margin of `max(|score| · 1e-9, 1e-15)`; in
#1052 the two scores were `0.758757965` and `0.758757964`. ADR-0806 said a demoted passage's `score`
"is lowered as well"; in practice it is not, so a client that answers from the top passages, or
de-duplicates by `name` (a revised chunk keeps its `name`), can quote replaced text. A passage also
carried no supersession fields, and `belief` was set only on a reranked passage.

Currency is a filter, not a ranking nudge.

## Decision

1. **Superseded passages are excluded by default.** A passage whose episode is not believed at the
   query instant is left out of every mode: `vector`, `hybrid`, the staged (`rerank` / `expand`)
   path, `queries` variants. `include_superseded: true` (default `false`) returns them.
2. **One predicate, two layers.** "Not believed at `t`" is `!EpisodeSupersession::live_at(t)`
   (ADR-0705): `superseded_at <= t`, or a document-mode episode whose revision had not committed by
   `t` (ADR-0785). A future `superseded_at` (a scheduled document supersession, ADR-0707) is live.
   The Cypher form is applied in the `WHERE` of both Episodic probes (ANN and FTS), **before
   `LIMIT`**, so `num_results` is taken over believed rows. A Rust step,
   `annotate_and_filter_passages`, then does one batched supersession lookup, sets `belief` and the
   supersession fields, and drops anything the probes let through (the authority; it also covers a
   row superseded between the two statements). Both read one `now` per search.
3. **Exclusion is independent of `belief_aware`.** `belief_aware: false` and
   `LCG_PASSAGE_BELIEF_AWARE=off` still exclude: they govern ranking, and exclusion is about
   currency. There is no workspace switch to restore the old behaviour; `include_superseded: true` is
   the only way back. This **amends ADR-0806 decision 2** ("opt-outs run the untouched raw paths,
   byte-for-byte"): the raw path is now "no re-ordering", not "no lookup", and it adds one batched
   `IN $uuids` read (about 1 ms in ADR-0806's measurement).
4. **Exclusion happens before fusion.** It lives in each leg's query, so the RRF ranks of the BM25,
   vector, variant and expansion lists are over believed rows only, and `matched_queries` / `legs`
   never name a dropped passage.
5. **Pool depth: Cypher predicate plus a tenfold ANN oversample.** Post-filtering the `3 × num_results`
   pool cannot return `num_results` current passages when more than `2 × num_results` of the nearest
   candidates are superseded, which a heavily revised corpus makes plausible. The ANN probe returns
   its nearest rows *before* the `WHERE` runs, so it is oversampled by `KIND_ANN_OVERSAMPLE` (10×), as
   it already is for the `origins` filter. That **mitigates, does not guarantee**, `num_results`
   current passages when more than about ten times as many superseded rows sit nearer to the query.
   A re-probe loop is a possible follow-up.
6. **Every passage carries `belief`** (`current` / `superseded`) whenever the episode's supersession
   state is known, reranked or not; it is omitted, never guessed, when the episode is absent from the
   lookup (such a row is kept). A superseded passage returned by the opt-in also carries
   `superseded_at` (zone-less UTC `YYYY-MM-DD HH:MM:SS`, as `knowledge_get_episodes` renders it),
   `superseded_by` and `supersession_reason`, each when recorded. A current passage gains only
   `belief`.
7. **An uncommitted document revision is not believed.** `passage_rerank::belief_state` already
   reports it `superseded`, and `live_at` implies `visible_at`, so the one predicate excludes it by
   default and marks it `superseded` under the opt-in. It has no `superseded_at`, so it carries no
   supersession fields. This goes one step beyond the issue's "`superseded_at` in the past" wording,
   to keep the exclusion, `belief` and the reranker's belief on one predicate.
8. **No score margin (FR-009).** With `include_superseded: true` the order is the existing stale
   rule's: just below the successor, a gap of about 1e-9, when the successor is in the candidate set.
   A margin would be new retrieval tuning, out of scope, and with exclusion as the default the order
   only matters for the history view, where `belief` and `superseded_at` carry the meaning, not
   `score`. With `belief_aware: false` + `include_superseded: true` nothing is demoted. A lookup
   failure fails the search: failing open would silently return the stale text this guards against.
9. **Correction of ADR-0806.** The sentence "a demoted passage's `score` is lowered as well" is
   corrected to: a demoted passage is ranked just below its successor, `score` is set to just below
   it (about 1e-9), and is **not materially lowered**; read `belief`.
10. **The eval harness opts in.** `lcg-passages*` track the service default (ADR-0806 decision 5), so
    exclusion would shift the committed v2 baselines. The harness sends `include_superseded: true`
    to stay comparable; re-baselining without it is a deliberate, separate step.

## Consequences

- **Default results change.** A client that relied on seeing superseded passages (a history or audit
  view) must send `include_superseded: true`. The changelog flags this **BREAKING for raw-socket
  clients**. It is announced by the `passages_exclude_superseded` feature string; `PROTOCOL_VERSION`
  is not bumped (the wire shape is only extended, as in ADR-0806).
- A derived page that cites a superseded primary note loses that anchor group, so it can sit above
  where it used to rank. The live successor is the anchor.
- Every passage search now reads supersession state, including the raw paths.
- Graph search, edge reads, storage, the WAL and migrations are untouched.

## Alternatives considered

- *Post-filter the existing pool.* Cannot meet "up to `num_results` current passages".
- *Exclude after fusion.* Only shrinks the pool and leaves dropped passages in `matched_queries` / `legs`.
- *Keep demoting, add a real score margin.* Still returns replaced text; new tuning.
- *A workspace flag for the old behaviour.* Ruled out by the issue; `include_superseded` is the opt-out.
