# ADR-1005: Re-resolve New Entities Under the Write Lock at Commit

**Status**: Accepted
**Date**: 2026-12-02
**Issue**: #1005 (part 1 of #956; part 2 is #1006, ordered-commit parallel extraction)
**Amends**: [ADR-0029](0029-name-first-entity-resolution.md) — the exact-name and alias part of its accepted TOCTOU race

## Context

Phase B resolves entities lock-free against committed state. Two ingests in flight that mention the
same *new* entity therefore both classify it as new — neither sees the other's uncommitted entity —
and Phase C inserted both. [ADR-0029](0029-name-first-entity-resolution.md) accepted that race for
v1, and [ADR-0900](0900-ingest-concurrency-connection-pool-and-cassette-rule.md) records that `lcg-eval
--ingest-concurrency N > 1` produces extra duplicates because of it.

Phase C already re-resolves **edge endpoints** under the write lock
([ADR-0051](0051-edge-endpoint-salvage-and-deferred-drop.md), ADR-0616, ADR-0666: `resolve_stored_endpoint`).
It did not re-check **entity creation**.

## Decision

Under the write lock, before the first insert of an episode, Phase C re-checks every entity Phase B
decided to insert (`commit_rebind::recheck_inserts`, called from `episode::apply_commit_rebind`)
against the committed graph, with the same exact-match rules Phase B uses: same `group_id` and
kind, case-insensitive name, then aliases ([ADR-0959](0959-entity-aliases.md)) only when no primary
name holder exists. A `Merged` tombstone is followed to its survivor and counts only when the survivor
has the same kind; `Merged` rows never hold aliases.

| Live committed holders | Result |
|---|---|
| exactly one | **Rebind**: the `Insert` becomes the ordinary `Merge` decision onto that entity |
| several | **Ambiguous**: insert as before, count `commit_rebind_ambiguous` |
| none | insert as before |

Because the rewrite happens before the apply loop, everything downstream reads the rebound uuid from
`entity_uuids` and follows with no further change: MENTIONS, edge endpoints (`name_to_uuid`),
literal-object re-pointing, the group-statement pass, `entity_edges`, and edge provenance
(`episodes: [episode_uuid]`, keyed on the episode, so it stays correct for each chunk).

### One batched lookup, committed state only

The lookup is a single `MATCH (e:Entity) WHERE e.lookup_key IN $keys` over the existing
`entity_lookup_key_idx` (`Conn::entities_by_lookup_keys`), returning **all** rows per key — the
single-row `get_entity_by_name_ci` is `LIMIT 1` and cannot tell one holder from several. The group's
alias-bearing entities are loaded lazily, at most once, only when some new entity has no primary
holder (the same query and `AliasIndex` Phase B uses).

It runs once, **before any insert of this episode**, so it sees committed state only. Two same-name
entities within one extraction therefore keep inserting both, exactly as today; running it inside the
apply loop would make the second rebind to the first and change sequential behaviour.

### Summary on rebind: no LLM or embedder under the lock

[ADR-0543](0543-narrow-write-lock-around-embedder-round-trip.md) forbids an embedder round trip while
holding `write_lock`, and summary consolidation is an LLM call. A rebind therefore uses
`summary_merge::decide_consolidation` and never `merge_into`:

- `Keep` (incoming adds nothing) → **link only**; no summary write.
- `UseIncoming` (stored summary empty) → write the incoming summary with the embedding Phase A already
  computed for exactly that text, in the existing single `SET summary, summary_embedding` statement
  ([ADR-0651](0651-merge-consolidates-summaries-and-refreshes-embedding.md)); replay recomputes the vector from the summary
  (ADR-0526) as for any merge.
- `Consolidate` (both sides carry text) → **link only**: the stored summary and embedding are left
  untouched. A bounded `fallback_merge` text would need a fresh embedding that cannot be computed under
  the lock, and a summary-only `SET` would leave a stale `summary_embedding`; the only summary-write
  statement in the codebase writes both.

**Consequence, accepted:** on a commit-time rebind whose summaries both carry text, the incoming
summary text is not folded into the entity. The facts live on the edges and episodes, which are
unaffected. Only the first write to a uuid per episode is applied (a Phase B merge into the same
entity, or an earlier rebind, owns the summary; later ones link only), which avoids the last-write-wins
hazard `merge_state` guards in Phase B (ADR-0651).

The origin guard ([ADR-0752](0752-episode-origin-and-corroboration.md)) applies as in Phase B: for a
`derived` or `answer` episode, a rebind target with a live primary/external mention is link-only (one
`entities_with_corroborating_mention` query, issued only when there is a target).

### WAL

No new statement shape and no new derived parameter. A rebind is "skip the insert, run the existing
merge `SET` (or nothing), write the same MENTIONS and edge statements". Both commits are logged under
the write lock, so replay order matches commit order and a rebuild reproduces the committed graph.

### Counters

`dedup_paths` gains two additive counters, summed across chunks on `knowledge_process_document` by the
exhaustive `AddAssign` destructure ([#976](https://github.com/liminisapp/liminis-context-graph/issues/976)):

- `commit_rebind` — entities bound at commit. It is an **overlay**, not an exclusive path: the entity
  also counted whichever Phase B path classed it new (or none), like `short_name`'s exception to "one
  path per entity".
- `commit_rebind_ambiguous` — several live holders at commit. An entity Phase B already counted as
  `alias_ambiguous` is **not** counted again when the commit-time ambiguity is still among alias
  holders only; otherwise a sequential ingest would report a different `alias_ambiguous`/new-counter
  mix. Ambiguity counts distinct live uuids, with Phase B's primary-then-alias precedence.

The response schemas (`contract/knowledge_process_chunk.schema.json`,
`contract/knowledge_process_document.schema.json`) are regenerated, additive only
([ADR-0937](0937-publish-params-and-result-schemas-for-every-method.md)).

### Same-kind duplicate endpoints: choose by commit order, and count it

Re-resolution prevents *new* duplicates; it does not remove ones that exist (a race that predates
this change, or the ambiguous case above). An edge naming such an entity as an endpoint must not be
dropped, because a later merge cannot recover a dropped edge. It was not dropped before this change
either: the probe returns one row per kind, so a same-kind duplicate always resolved to a single
holder. What changes is which holder, and that the choice is now counted.

`resolve_stored_endpoint` — shared by the pre-lock exact-match probe (#666) and Phase C — probes one
row per kind (`get_entity_by_name_ci`, `LIMIT 1`). Hits under more than one **kind** stay `Ambiguous`
and the edge is dropped (#414, ADR-0615). When the hit is in a single kind, Phase C now looks at all
live holders of that kind (`entities_by_lookup_keys`, `Merged` tombstones excluded) and, if there are
two or more, deterministically picks the earliest `ingested_at`, then the lowest `uuid`, and counts
`edges_endpoint_duplicate_tie` once per stored edge. Before, the probe's own order was the
extractor-supplied `created_at`, then `uuid`: deterministic, but unrelated to which entity committed
first, and uncounted. The ordering is applied by the database at full timestamp precision, because the
`ingested_at` string on a row is truncated to whole seconds and two race duplicates commit within one.
Rows without an `ingested_at` sort last. The probe and Phase C share the function, so they cannot
disagree about what is an exact hit.

Two halves: commit-time re-resolution stops new exact-name duplicates, and the tie-break keeps an
existing duplicate costing no edges until a merge removes it, by choosing the holder deterministically
by commit order and making the choice visible. It does not rescue edges that were being dropped, so
`edges_dropped_unresolvable` is unaffected. The batch-first
`name_to_uuid` map is unchanged: it is per kind and the last same-kind entity of one extraction wins
(existing intra-episode behaviour), so it never drops an edge for a same-kind duplicate.

## What this does and does not close

**Closed:** the exact-name and alias portion of the ADR-0029 race. Two concurrent ingests of the same
new name converge on one entity.

**Still possible under concurrency:** near-duplicates that only the embedding candidates or the LLM
judge would have caught. Those steps are not repeated under the lock (an embedder or LLM round trip
there is forbidden by ADR-0543, and the vector search is not cheap enough to hold the lock for). Rows
whose `lookup_key` was never written or is stale (raw Cypher, a second process) are missed, as in
Phase B ([ADR-0283](0283-name-index-scan-fallback-for-endpoint-authority.md)). Duplicates already in a
graph are not repaired; an ambiguous name keeps inserting.

## Consequences

- **One request at a time is unchanged.** The re-check never finds a match Phase B did not, so the
  graph and every pre-existing counter are identical and the new counters read `0`. Recorded cassettes
  replay without re-recording ([ADR-0900](0900-ingest-concurrency-connection-pool-and-cassette-rule.md)); the only
  difference is the two zero counters in the result.
- **Lock time.** One indexed batched query per commit that has at least one new entity, plus the
  group's alias-bearing entities when a new name has no primary holder. For a 40-entity chunk of all
  new names against a 2,000-entity graph with 500 alias holders, the re-check measured ~5 ms median
  (debug build, loaded host), against ~44 ms for 40 single `get_entity_by_name_ci` probes
  (`commit_rebind::tests::perf_recheck_forty_new_entities`, `--ignored`).
- **No storage migration.**
- Concurrent ingests no longer create exact-name duplicate entities; the guarantee is **minor-release**
  because it adds counters and fixes behaviour without breaking a contract.
