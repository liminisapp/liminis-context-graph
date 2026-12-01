# ADR-0957: Collapse or Flag Group-Statement Cliques at Commit

**Status**: Accepted
**Date**: 2026-11-30
**Issue**: #957 (implements community report #951; builds on [ADR-0950](0950-literal-object-repoint-and-flag.md))

## Context

Under an ontology a sentence about a group of people ("A, B, C and D discussed X") is extracted as
every pairwise person-to-person edge, all with one fact text and often one relation (`DISCUSSED`,
`COLLABORATES_WITH`): *n(n-1)/2* edges per sentence, 6 for four people and 45 for ten. On one 5 KB
meeting note (strict ontology, Haiku 4.5), 26 of 51 edges were such links. They bury the useful
participant → topic facts and turn `COLLABORATES_WITH` into "were in the same room". Neither the edge
prompt nor the commit path handled group statements.

## Decision

**Prompt (ontology mode only).** A new rule, appended to the ontology-mode extraction rules, tells the
model that a group statement yields one edge from each participant to the topic (or the meeting when
the topic is not an entity), using the relation the text supports, and never the pairwise
participant-to-participant edges unless the text states a relationship between two specific people.
It has one GOOD and one BAD example using the prompt's existing fictional names. There is **no**
rule asking for attendance edges: the host asserts attendance from the note's attendee list, so a
prompt rule would create duplicates. The free-form prompt is byte-identical (golden file); the rule
is gated on the same `literal_object_edges_enabled` predicate as ADR-0823's, so prompt and commit
path cannot disagree.

**Commit.** A pure module, `lcg_core::group_statement`, detects *group cliques* among an episode's
edges: group by (relation type, normalised fact), then find, within each group, complete graphs of at
least three participants over **unordered** endpoint pairs (largest first, deterministic ties; every
edge on a clique's pairs belongs to it, including an `A→B` and `B→A` pair; extra edges in the same
group do not). A group over 64 distinct endpoints is skipped. Each clique is then:

- **collapsed** (edges not stored, counted in `edges_group_collapsed`) when every participant also
  has an edge from the same episode to an entity outside the participant set; or
- **flagged** (edges stored with `attributes.group_statement = true`, counted in
  `edges_group_flagged`) otherwise. Nothing is dropped without a fallback.

Detection is a pure pre-pass at the top of Phase C's edge loop, over edges whose endpoints resolve to
UUIDs. Working on UUIDs makes dedup merges and salvage visible; unresolvable, ambiguous and self-loop
edges take no part (neither members nor fallbacks); and the verdict cannot depend on the loop's later
direction swap, literal re-point or signature mutations, none of which changes an unordered pair or
drops an edge. A collapsed edge `continue`s before any write, so it is never WAL-logged and replay
needs no change. It is counted like the other drops, with no `dropped_edges` entry.

A fallback edge is any resolved edge of the episode from a participant to an entity outside the
participant set, of any relation or direction, **that is not itself a member of a detected clique**.
This is slightly stricter than "any edge": without it two overlapping cliques could each collapse on
the strength of the other's edges and leave neither stored.

**Reporting.** `edges_group_collapsed` and `edges_group_flagged` follow `edges_literal_misattached`
through `AddEpisodeResult`, the `knowledge_process_chunk` response, its contract mirror and published
schema, and the MCP tool description. The feature string `group_statement_collapse` is added. The
change is additive, ships as a patch, and needs no storage migration (`attributes` is a JSON string).

**Metric.** `lcg-eval graph-integrity` gains `value_facts.clique_edges` (clique edges ÷ all edges),
computed with the same detector minus the fallback test, so the metric and the commit path cannot
drift. The fixture is a hand-written `crates/eval/fixtures/meetings-v1/` rather than an extension of
`retrieval-gen`, which would change `retrieval-v2`'s corpus version, skeleton hash and cassette.

## Consequences

- A genuine triangle of three mutual same-text edges whose members all have an outside edge is
  collapsed. This is the accepted trade-off; the fallback requirement and the flagged path bound it.
- Detection is **type-agnostic**: it keys on endpoint UUIDs, relation and fact text and never
  consults entity types, so the rule is not limited to people. Three Project or Service entities
  sharing one relation and one fact text ("depend on the shared queue"), each with an edge to some
  other entity, are collapsed the same way. The spec defines participants as entities, not persons,
  and a person-only restriction would need type information the commit path does not otherwise use;
  the same accepted trade-off applies, and the flagged path still covers a clique without a full
  fallback.
- If the model gives a participant → topic edge the *same* fact text as the clique edges, the topic
  joins the complete graph and the larger clique is flagged rather than collapsed. The prompt asks for
  one fact per participant, which avoids this. The behaviour is pinned by the unit test
  `topic_edge_sharing_the_clique_fact_makes_the_topic_a_participant`: the whole K5 is flagged, no
  edge is dropped, so nothing is lost; detecting a hub vertex and treating it as the topic would
  be a different rule from the spec's and is left to a follow-up if live runs show the extractor
  copying the sentence onto each participant → topic edge.
- The `lcg-eval` clique metric runs over the whole graph, not per episode (stored edges carry no
  episode id), so on a multi-episode graph it can count cross-episode look-alikes that commit would
  not group, and a bucket over `MAX_BUCKET_VERTICES` is skipped. It is exact on single-note
  fixtures such as `meetings-v1`; see `docs/graph-integrity-evaluation.md`.
- Existing graphs are unchanged; re-process a group to pick the behaviour up.
- **Cassette keys.** The ontology-mode edge system prompt changed, so any recorded ontology-mode
  request in `retrieval-v2/cassette.jsonl` misses on replay. Free-form keys are unchanged. Nothing
  under `crates/eval/tests/` replays that cassette, so it is not re-recorded here.
