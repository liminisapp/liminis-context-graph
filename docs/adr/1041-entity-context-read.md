# ADR-1041: `knowledge_entity_context`, One LLM-Free Read of an Entity

**Status**: Accepted
**Date**: 2026-12-07
**Issue**: #1041 (implements the community request #841)
**Builds on**: [ADR-0820](0820-caller-plans-walk-no-lcg-llm.md) (no LLM on the read path),
[ADR-1033](1033-lean-edge-and-entity-reads.md) (capped mentions, `entity_uuid` on episodes),
[ADR-1034](1034-read-paging-and-response-size-guard.md) (the reply ceiling),
[ADR-0705](0705-belief-time-separate-from-validity.md) (belief), [ADR-0752](0752-episode-origin-and-corroboration.md) (support)

## Context

A client doing its own synthesis over lcg (WebBrain's Liminis plugin, in #841) wants everything the
graph knows about one concept. It chained `knowledge_find_entities`, a 500-episode
`knowledge_get_episodes` scan, a substring match of the entity's name against episode text, and one
`knowledge_get_entity_neighbors` per seed. Every client reinvented that, and the substring step is
wrong whenever a name is ambiguous. lcg already stores the exact answers: `MENTIONS` edges and edge
provenance. This ADR adds one read that returns them.

## Decision

`knowledge_entity_context` (read scope, feature `entity_context`) composes existing queries. It adds
no storage, WAL or migration change and calls no model. Its reply is
`{found, entity, excerpts, facts, neighbors, counts, truncated, next, limits, as_of}`.

### 1. Excerpts: stored mentions, live only

`excerpts` are the newest `max_excerpts` episodes that `MENTIONS` the entity and are **live** at
`as_of`, newest first (`created_at`, then `uuid`: the order of `knowledge_get_episodes`).

**Correcting the spec's premise.** The spec said this is the same set as `knowledge_get_episodes`
with `entity_uuid`. It is not: that read deliberately keeps superseded episodes, so that its set
equals an entity's `mention_count` (ADR-1033). Changing it would break FR-018, so a private
`retrieve_episodes_page_inner(.., live_at)` adds the liveness predicate and the public query
delegates with `None` (byte-identical). The predicate is the Cypher form of
`EpisodeOriginInfo::is_live(t)`: not superseded by `t`, not in a revision that was never or only
later committed, and **ingested by `t`** (the episode analogue of an edge's `not_yet_ingested`, so
`as_of` in the past hides what was not yet known). The limit stays in storage; a separate count
query gives the live total. `excerpts` is therefore the live subset of the `get_episodes` set, in the
same order, and the continuation `next.excerpts` (which uses `get_episodes`) also yields superseded
episodes, which callers tell apart by `superseded_at`.

**`mention_count` stays the #1033 number.** `entity.mention_count` and each neighbour's count every
mentioning episode, superseded included; `counts.excerpts.total` counts live ones. They can differ,
and the docs say so. Re-deriving live counts for the mention caps would change #1033.

### 2. Excerpt `text`: a window around the name, else the leading text

`MENTIONS` stores no character offset, and an episode's `byte_start`/`byte_end` position the chunk
in its source document, not the mention. So an "offset is known" is never true. The window is placed
on the **first case-insensitive occurrence of the entity's name or any alias** in the episode's
text, starting `excerpt_chars / 4` characters before it and clamped to the text; with no occurrence
it is the leading `excerpt_chars` characters; text no shorter than the episode is returned whole.
Case folding is 1:1 per char so offsets stay valid, and the output is char-boundary safe. Each
excerpt carries `anchor: "mention" | "start"` saying which was used.

This is a name substring search, which the issue criticises, but it is used **only to position a
window**. Attribution (which episodes appear, and their count) always comes from the stored
`MENTIONS` edge, so name ambiguity can neither add nor remove an excerpt. Leading text alone was
rejected: a multi-kilobyte chunk often mentions the entity far from its start.

### 3. Facts: ranked over a bounded window

`facts` are the entity's incident edges, either direction, ranked **belief rank (believed, then
legacy, then the rest), `corroboration` descending, `created_at` descending, `uuid` descending**.
Belief and support are the existing `apply_belief` and `origin_reads::edge_support`; each fact
carries `belief`, `support`, `corroboration` and its own `episodes` /
`episode_source_descriptions`, and, as `include` is off, no endpoint mentions.

`list_relationships_page` cannot order by belief or support, so ranking runs over a candidate
window: the newest 500 incident edges (`EdgeOrder::CreatedDesc`, a new internal order that takes no
keyset and never appears in a cursor). That is exact for any entity with up to 500 edges. Beyond
that "top" means "top of the newest 500", the reply sets `facts_window_exceeded: true`,
`counts.facts.total` is a lower bound and `facts` is flagged truncated. This keeps the work at a
fixed number of batched queries and avoids loading a hub's whole edge set.

The window is taken from the raw incident edges, **before** the belief filter runs. With
`believed_only: true` (the default), newer unbelieved edges occupy window slots, so on a hub with
more than 500 incident edges an older believed fact can fall outside `facts`, and
`counts.facts.total` counts only the believed edges inside the window.

**Belief is always on** here (every fact carries `belief`): `believed_only` defaults to `true` and
`as_of` to now. `believed_only: false` annotates without filtering; unbelieved facts rank last.

### 4. Neighbours: derived from the returned facts

`neighbors` are the distinct other endpoints of the returned facts, in the order the facts first
reach them, each with capped mentions (#1033) and `relation_types` (the fact's `relation_type`,
else its `name`, sorted and de-duplicated). A self-loop is a fact, never its own neighbour; an
endpoint that is a `Merged` tombstone, missing or outside `group_ids` keeps its fact and gets no
neighbour (as `get_entity_neighbors` does). `counts.neighbors.total` is the number of resolvable
neighbours of the facts returned before the size cut; `max_neighbors` is below that only when
facts reach more distinct entities than `max_neighbors`.

### 5. Counts, `truncated` and `next`

Every list has `{total, returned, truncated}` under `counts`; `truncated` is true exactly when the
list holds fewer items than exist; the top-level `truncated` is any of them. A cut list has a `next`
hint `{method, params}` naming the existing paged read:

- excerpts: `knowledge_get_episodes` with `entity_uuid` and a `cursor` minted by the same functions
  `get_episodes` uses, after the last returned excerpt (no gap, no repeat);
- facts: `knowledge_list_relationships` with `endpoint_uuid`, which walks `created_at` ascending
  rather than the ranking, so callers de-duplicate by `uuid`;
- neighbours: `knowledge_get_entity_neighbors` with `entity_uuid`.

### 6. Params and bounds

`max_excerpts` 10 (max 50), `max_facts` 20 (max 100), `max_neighbors` 20 (max 100), `excerpt_chars`
400 (1..=4000), `mentions_limit` (the #1033 cap). Over-limit values are **clamped**, as
`mentions_limit` is; zero is a valid size for the three `max_*`; negative or non-integer is invalid
params. `entity_uuid` wins over `name`; neither is invalid params. `group_ids` omitted is every
group; `[]` is none (`found: false`); a `name` is resolved in each of `group_ids` in order, or in
the default group when omitted, exactly as `knowledge_resolve_entity` does. An unknown entity is
`found: false`, never an error.

### 7. Size guard: cut, never fail

`assemble(outcome, ceiling)` measures the reply with `read_guard::serialized_len` against
`ceiling - reserve_for(ceiling)`. The stock one-dimensional `fit_count` does not fit a three-list
reply and errors when zero items fit, so `assemble` shrinks in a fixed order, binary-searching each
stage: excerpts (bulkiest, least coupled) down to as few as zero; then neighbours; then facts
(neighbours are re-derived from the facts kept, including their `relation_types`); and as a last
resort the entity's own mention lists and the `limits` echo. Counts always report true totals; every
cut list has its flag and hint. It fails (`-32007`, the backstop) only if the bare reply is itself
over the ceiling, which the 4 KiB minimum ceiling (2 KiB effective for a standalone MCP result)
rules out for a capped-mentions entity.

### 8. Query count

All reads run in one blocking task under the read lock. The count per call, measured by a
thread-local counter on `Conn::query_params` (`db::query_count`, exposed through the test seam
`handlers::entity_context_blocking`), is **15** for the test graph (a focus entity with 26 mentions and no
mentioned neighbours), and is the
same for 10 and for 300 mentions (`tests/it/entity_context.rs`):

| Phase | Queries |
|---|---|
| Focus lookup | by uuid 1; by name a small constant |
| Entity mentions (`entity_mentions_capped`, one entity) | 1 count, plus 1 (rows) when it has any mention |
| Live excerpt count and rows | 2 |
| Incident-edge window | 1 |
| Belief (`apply_belief`) | 2 (3 when a producing episode was superseded by a document) |
| Support (`edge_support`) | 3 |
| Provenance of the kept facts (at most 100, one chunk) | 2 |
| Neighbour nodes | 1 |
| Neighbour mentions (`entity_mentions_capped`) | 1 when no neighbour has mentions, else 2, plus 1 per neighbour with more than `mentions_limit` mentions |

Nothing depends on the focus entity's mention count. The count is **bounded** (a fixed base plus at
most `max_neighbors` hub queries), not a literal constant, because the #1033 mention cap issues one
extra query per hub neighbour.

## Sketch: how #846 would sit on top (not committed)

#846 asks for a one-call budgeted context tool (passages, community pages, a character budget). It
is **not** built here. The shape leaves it room without changing this method's contract:

- `build` returns an untrimmed `Outcome` and `assemble` is a pure `(outcome, ceiling) -> reply`. A
  budgeted tool would call the same `build`, add passage and community sections of its own, and
  replace `assemble` with a step that spends a character budget across sections in a priority order
  it chooses.
- Every section already has `{total, returned, truncated}` and a `next` hint, so a budgeted tool
  reuses the convention and adds sections without renaming any of these.
- The shrink order (excerpts, then neighbours, then facts) is one policy over independent sections;
  a budget would be another.

Nothing here constrains #846 to keep `knowledge_entity_context` as a sub-call, and nothing
in this ADR commits to building it.

## Consequences

- One additive method, tool, schema pair and feature string; no existing method changes (the public
  episode query is byte-identical; `EdgeOrder` gains an internal variant).
- Excerpts are live-only while `mention_count` is not, and the `get_episodes` continuation yields
  superseded episodes. Both are documented, and a test pins the first.
- A hub with more than 500 incident edges is ranked over its newest 500; the reply says so.
- The excerpt window uses a name match for positioning only; attribution is by stored mention.
