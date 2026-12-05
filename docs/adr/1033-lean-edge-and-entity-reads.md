# ADR-1033: Lean Edge and Entity Reads — Opt-In Endpoint Mentions, Capped Entity Mentions, `fields`

**Status**: Accepted
**Date**: 2026-12-04
**Issue**: #1033 (implements the community report #1022; paging and a response-size guard are
#1023, which this blocks)

## Context

Every edge a read returned carried the mention lists of **both of its endpoint entities**
(`episode_uuids`, `source_descriptions`), and every entity carried its full mention list. On a hub
entity those lists run to thousands of entries and repeat on every edge. On lcg 0.24.1 (about 21k
entities, 24k episodes) `knowledge_get_entity_neighbors` with `num_results: 150` returned 7 MB for
a small entity, 45 MB for a medium one and over 50 MB for a hub; one edge with one producing
episode listed 3,357 endpoint mentions and one entity has 10,279 mentions. A host that buffers one
JSON-RPC line never finishes such a reply, and MCP agents exceed tool-result limits.

The edge lists are **not provenance.** [ADR-0012](0012-edge-episode-via-entity-traversal.md)
(cited as "ADR-0001" in the issue: the pre-consolidation number, see the *Historical numbering*
appendix in `docs/adr/index.md`) defines them by either-endpoint traversal: any episode that
mentions the edge's source *or* target is attributed to the edge, so they say nothing about that
specific relationship. The edge's own provenance is `episodes`, `episode_source_descriptions` and
`belief` (#705, #953, #960), which are small and stay in the default shape.

Findings that shaped the decision:

- `knowledge_walk` edges (`WalkEdgeOut`) never carried endpoint mentions; its provenance is behind
  `include_provenance`. The issue's list of reads that carry them is wrong for walk.
- `knowledge_find_relationships`, `knowledge_get_edges_by_group` and `knowledge_get_edges_by_uuids`
  never populated the lists either (always `[]`, #410); only `knowledge_list_relationships` and
  `knowledge_get_entity_neighbors` do.
- Entity mention order was whatever the database returned (no `ORDER BY`).

## Decision

**Endpoint mentions are opt-in on edge reads.** `knowledge_get_entity_neighbors`,
`knowledge_find_relationships`, `knowledge_list_relationships`, `knowledge_get_edges_by_uuids` and
`knowledge_get_edges_by_group` omit `episode_uuids` and `source_descriptions` from each edge unless
the request carries `include: ["endpoint_mentions"]`. `include` is an array so later values fit;
an unknown value or a non-array is an invalid-params error. With the include the lists are
returned exactly as before and **uncapped** (bounding them is #1023). On the three reads that never
populated the lists, the include returns the keys as `[]`, which is "exactly as before"; no new
enrichment query is added. The default shape on those three differs only by the absent keys.
`knowledge_walk` accepts and ignores `include` (a walk reply never changes) and takes `fields`.
A test derives the edge-returning methods from the published result schemas and compares them to
an explicit list, so a new edge read cannot ship without the include.

**Entity mention lists are capped, with a count.** Every read that populates an entity's mentions
(`knowledge_get_entity_neighbors` nodes, `knowledge_list_entities`,
`knowledge_get_entities_by_source`, and `knowledge_find_entities` with `include_episodes`) returns
at most `mentions_limit` mentions, newest first (`created_at DESC, uuid DESC`), `episode_uuids`
and `source_descriptions` index-aligned, plus `mention_count` (the total) and `mentions_truncated:
true` only when the list was cut. **Default 20, maximum 500**; a larger value is clamped, a
negative or non-integer value is an error, `0` lists nothing but still counts. Reads that never
populate mentions (`knowledge_get_nodes_by_group`, `knowledge_resolve_entity`) are unchanged and
report no `mention_count` (a `0` there would be wrong).

`mention_count` is the number of distinct episodes with a `MENTIONS` relationship to the entity,
superseded ones included. That equals what `knowledge_get_episodes` with the new `entity_uuid`
filter pages, which is the way to read every mention: it composes with `cursor`, `fields`, `uuids`
and `group_ids`, and its cursor is bound to the entity. `knowledge_find_entities` keeps its own
live-only list (ADR-0857): its `mentions_limit` defaults to 50 (not 20) and replaces that fixed cap, `mention_count` is the
live total, and `mentions_truncated` is emitted beside the existing `episodes_truncated`. Without
`include_episodes` its lists are `[]` and no count query runs, so there is no `mention_count`.

**The cap is applied in the query (limit plus count)**, not by loading the full list. One batched
`count(DISTINCT ep.uuid)` aggregate covers all entities; entities at or under the limit share one
batched row query (at most `limit x entities` rows); each entity over the limit gets one
`ORDER BY ... LIMIT` query, so a 10k-mention hub is never materialised in Rust. Per read: neighbour
nodes, `list_entities` and `get_entities_by_source` use this query-level cap;
`find_entities` truncates the already-loaded live rows in Rust (as before, it reads all of an
entity's mention rows for `support`); the edge opt-in lists use the old uncapped batched query.
The default edge path skips the mention query entirely.

**`fields` projection** (key filter over the serialized item, as ADR-0667) is accepted on the five
edge reads, on `knowledge_walk` (per hop edge, applied after `facts_text` is built), and on the
entity reads. Because `episode_uuids` exists on both shapes, `knowledge_get_entity_neighbors` takes
`fields` for edges and `node_fields` for nodes. `fields` never implies paging: on reads without a
`cursor` it adds no `next_cursor`. **`fields` composes with `include` by erroring**: naming
`episode_uuids` or `source_descriptions` on an edge without the include is an invalid-params error
that names the include; it is never silently dropped and never silently enables the include.
`mentions_truncated` is absent when false, so projecting it on an untruncated entity yields
nothing.

**Compatibility.** The default reply shape changes, so this is a minor release, announced by the
feature string `lean_reads` in `knowledge_capabilities`; `PROTOCOL_VERSION` stays 1 and no extra
transition flag is added: `include: ["endpoint_mentions"]` plus `mentions_limit: 500` restores the
old shape (entity lists up to 500). Published result and params schemas are regenerated
(ADR-0852, ADR-0937). Entity mention lists are now newest first on every enriching read (previously
unspecified order). Clients that index `edge["episode_uuids"]` directly see a missing key.

## Consequences

- Measured on the test fixture (debug build, 10,000-mention hub, 150 edges): the default
  `knowledge_get_entity_neighbors` call took about 34 ms (count aggregate, batched rows, one
  per-hub `LIMIT` query); the same call with `include: ["endpoint_mentions"]` took about 1.5 s,
  dominated by the uncapped mention query and its serialisation.
- A default `knowledge_get_entity_neighbors` reply is proportional to its edges and nodes: the test
  fixture (one entity with 10,000 mentions, 150 edges) stays under 3 KB per edge, versus tens of
  megabytes before.
- A caller that opts in to endpoint mentions on a hub still gets an unbounded reply; #1023 owns
  paging and a size guard.
- Per-hub queries cost one round trip each; they are bounded by `num_results` neighbour nodes
  (default 50) and only issued for entities over the limit.
- The published result schemas describe the default shape; with `fields` only the named keys are
  present (as for `ListedEntity` since ADR-0667).
- `lcg-eval`'s entity-to-note confirmation asks `knowledge_get_entities_by_source` for
  `mentions_limit: 500` and treats a truncated list with no match as unconfirmed.
