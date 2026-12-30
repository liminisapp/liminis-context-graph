# ADR-0958: Resolve a First-Name Mention to the One Full-Name Entity of the Same Type in the Same Episode

**Status**: Accepted
**Date**: 2026-11-30
**Issue**: #958 (part A of community report #952; part B, entity aliases, is a separate issue)

## Context

An episode that names a person in full once and by first name afterwards produces two Person
entities ("Dana W." and "Dana"). After about 100 episodes of a real rebuild, 18 of 100 Person entities
were first-name duplicates of a full-name Person. Phase B resolution tries an exact case-insensitive
name match, then embedding candidates with the identifier veto
([ADR-0650](0650-identifier-mismatch-veto-for-extraction-dedup.md)), then the LLM check
([ADR-0652](0652-llm-verified-extraction-dedup-via-extractor.md)). Nothing ties a bare first name to
a longer name of the same type, and "Dana" and "Dana W." embed too far apart to become candidates.
Phase B also resolves each extracted entity independently against the *persisted* graph; entities
of one batch are never related to each other.

## Decision

An opt-in, deterministic rule for **one episode**, driven by a new entity-type flag
`short_name_resolution: bool` (default `false`, not inherited through `parent`, hashed only when
set — [ADR-0032](0032-ontology-parent-edges-conditional-hash-segment.md) /
[ADR-0637](0637-extract-false-assert-only-types.md) style).

For each extracted entity whose type has the flag, if its name is a whole-token prefix (case
folded, whitespace collapsed, strictly fewer tokens) of **exactly one distinct** other name of the
same normalized type in the same episode, merge it into that entity. Two or more distinct
candidates: merge nothing and count `short_name_ambiguous`.

The planner is a pure function in `crates/core/src/short_name.rs` (`plan_short_name_merges`) that
evaluates all pairs against the original list, so output order cannot change the result. A merged-away
name still counts as a candidate for a shorter name (`Dana`, `Dana W.`, `Dana W. Smith`: `Dana` is
ambiguous, `Dana W.` merges). A unique target is never itself a merge source, so no transitive
resolution is needed. The matching helpers are public so part B can reuse them.

### Where it runs: a rewrite before anything index-aligned exists

`add_episode` applies the plan right after relation-type normalization and **before** the entity
names, kinds, embeddings and Phase B decisions are built. The short entity is removed from
`extraction.entities`, its summary is appended to the target's when it adds something, and edge
endpoints naming it are rewritten to the target's name. The alternative — keep both entities and
alias their decisions after Phase B — would need a new `DedupDecision` variant, handle the `Insert`
case where a UUID only exists in `make_insert_row`, and still send the short name's embedding
through Phase B, where it could wrongly merge elsewhere. Rewriting first means the full-name entity
resolves against the graph by the unchanged normal steps, the WAL logs ordinary post-decision
statements (replay is unaffected, no migration), and index alignment holds by construction.
`nodes_extracted` counts the post-merge entities.

### Edges carry names only: the shared-name guard

Phase C maps a *name* to a UUID per kind, and a name used by two kinds is `Ambiguous`. Rewriting
every edge naming "Dana" is therefore wrong when an entity of another type is also named "Dana": its
edges are indistinguishable from the Person's. In that case the short name is **not merged and is
counted as ambiguous** — no new counter, and a wrong re-point never happens. (The guard looks at any
other-type entity of that name, merged or not, since a merged one would claim the same edges.)

### Merge-induced self-edges are dropped

An edge between the two mentions ("Dana" → "Dana Whitfield") becomes a same-name edge. Under an ontology a
same-name edge is normally the sanctioned literal-object self-loop
([ADR-0823](0823-literal-object-edges-as-self-loops.md), [ADR-0950](0950-literal-object-repoint-and-flag.md)),
but this one is a relation between two mentions of one entity, so it is dropped silently in every
mode and never counted as a literal object. An edge that was *already* a name-level self-reference
keeps its shape and is rewritten consistently.

### Reporting

`DedupPathCounts` gains `short_name` (merges) and `short_name_ambiguous`; they reach the
`knowledge_process_chunk` result and its published schema (additive, both `required`). A merged
mention no longer reaches Phase B, so it increments only `short_name` — the one exception to "each
entity increments one path or none". `knowledge_get_ontology` entity types carry
`short_name_resolution`, and the feature string `short_name_resolution` is advertised. Nothing else
serializes `dedup_paths` (`telemetry.rs` and `lcg-eval` have no reference), so the process result
and its schema are the full reporting set.

## Consequences

- Opt-in per type; with no flag set the path does no work and behaviour, hashes and counters are
  unchanged (both new counters are `0`). Patch release; no migration; `PROTOCOL_VERSION` unchanged.
- Cross-episode mentions, initials, surname-only mentions and nicknames are not handled; that is
  part B (entity aliases). Mentions across the episodes of one *document* are handled by
  [ADR-0973](0973-document-scoped-short-name-resolution.md) (#973), which adds a Phase B step for
  them. Existing graphs are not repaired. Part B does not record aliases for
  short-name merges (amended by #972, see [ADR-0959](0959-entity-aliases.md)).
- A pair whose only difference is a shared name with another type is skipped rather than guessed:
  a missed merge is the status quo, a wrong one corrupts the graph.
