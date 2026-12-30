# ADR-0959: Entity Aliases — Stored on the Entity, Recorded Only Deliberately, Matched in the Exact-Match Step

**Status**: Accepted
**Date**: 2026-12-01
**Issue**: #959 (part B of community report #952; part A is [ADR-0958](0958-short-name-resolution.md))
**Amended by**: #972 — a short-name merge no longer records an alias (see "Recording" and "Consequences")

## Context

Part A merges a first-name mention into the full-name entity within **one** episode. A later
document that says only "Dana" still creates a new Person: entities have no alias storage, and a
merged-away entity stays as a `Merged` tombstone that later extraction never uses to redirect the old
name to the survivor. Hosts also hold per-person aliases (a person page's `aliases:` frontmatter)
and had no way to hand them to the service.

## Decision

### Storage: one nullable `Entity.aliases STRING[]` column

Added to the `Entity` DDL and to `schema::migrate`'s probe-then-`ALTER` list (lbug corrupts its hash
index if `ALTER … ADD` hits an existing column, so the probe is mandatory). **No backfill**: NULL
reads as `[]` (`value_as_str_list` already maps a non-list to empty). The column is not indexed.

`EntityRow.aliases: Vec<String>` is `#[serde(default)]` and serializes on every entity read.
Every `RETURN e.…, e.ingested_at` entity projection appends `e.aliases` **last**, so existing
positional reads are unaffected. `dump_entities_page` and `dump_entity_nodes` carry it, so a dump then
rebuild does not silently drop aliases.

### One normalisation rule (`crates/core/src/aliases.rs`)

`alias_key(s)` trims, collapses internal whitespace and Unicode-lowercases; it does not strip control
characters (matching `compute_lookup_key`, not `prompts::normalize_name`). `union_aliases(existing,
incoming, own_name)` drops blank entries and any whose key equals the entity's own name, de-duplicates
by key, keeps the first-seen spelling and the order. Every writer and the resolver use these two
functions, so a stored alias and a lookup key cannot disagree.

### WAL: log the final list, never a read-modify-write

- `insert_entity` has two templates. An entity **without** aliases logs the exact statement it always
  did; one **with** aliases logs a `CREATE` that names `aliases`. A graph that never gets an alias
  therefore writes a byte-identical WAL (an older binary can still rebuild from it), and
  `knowledge_dump_wal` does the same with a second `MERGE` template.
- A new `Conn::update_entity_aliases(uuid, &[String])` runs `MATCH (e:Entity {uuid:$uuid}) SET
  e.aliases = $aliases` and logs the final list. It is its own statement, never mixed with a write to
  an HNSW-indexed column (lbug rejects a plain `SET` on those). Replaying records in order
  reproduces the same set, including when merges and assertions interleave.
- Every writer reads the stored set fresh (`get_entity_alias_state`) under `write_lock` and writes
  only when the union changed.
- Pre-change WAL records name no `aliases`, so replay leaves NULL (empty). **The reverse does not
  hold:** an older binary cannot rebuild from a WAL that names `aliases` — the statement fails to
  prepare, and under batched replay that drops every row sharing the template. This is the same
  property ADR-0853 §7 records for `source_file`/`chunk_id` and is stated in the changelog and
  `docs/operations.md`. This is why the change ships as a **minor** release (0.22.0).

### Recording

Aliases come only from deliberate sources: merges and corrections, and the host.

1. **A short-name merge records nothing (amended by #972).** The first design recorded each merged
   short form as an alias of the surviving entity. That was dropped before 0.22.0 was final.
   Aliases match **group-wide**, by exact match, and **persist**, so one within-episode merge of
   "Dana" into "Dana Whitfield" would make every later bare "Dana", in any document, resolve to
   Dana Whitfield. A first name is a weak identifier: the `alias_ambiguous` guard only fires when
   two entities carry the same alias, and a second Dana almost never gets one. The alias would also
   outlive the evidence, staying after the episode that justified it is edited or removed. That is
   cross-document resolution, which nobody asked for and which is riskier than the within-episode
   merge. The merge itself (edges re-pointed, summary folded, `dedup_paths.short_name`) is
   unchanged; `apply_short_name_resolution` just returns nothing. Document-scoped short-name
   resolution is a separate design (#971).
2. **`knowledge_merge_entities` and `same_as`.** `corrections::record_merged_aliases` adds each
   merged-away entity's name and its own aliases to the survivor, so a chain (B into A, A into C)
   stays resolvable. The spec names only `knowledge_merge_entities`; `same_as` tombstones the same
   way and its goal ("no merge is undone by the next extraction") is identical, so it records too. A
   dry run records nothing.
3. **`knowledge_assert_entity`** takes an optional `aliases` array. On create the row carries them;
   on update they are **added** to the stored set (unlike `summary`/`attributes`/`labels`). Omitted,
   `null` and `[]` are no-ops; a non-array or non-string entry is a validation error. There is no
   ownership check: an alias already held by another entity is accepted, and the collision surfaces
   at resolution as `alias_ambiguous`.

### Resolution (Phase B)

In `resolve_phase_b`, for each extracted name:

1. **Primary-name exact match** as before. A live hit returns `NameMatch`, unchanged (FR-012, FR-017).
2. **A hit on a `Merged` tombstone follows `merged_into`** (`follow_merged_into_chain`) to the live
   survivor and returns `AliasMatch`. Research found that a merged-away name hits its tombstone as a
   primary-name match, which is why the duplicate re-appears; recording an alias on the survivor
   alone cannot fix that, because the tombstone would still win. Following the pointer also covers
   graphs merged before this change (no stored alias needed), `same_as` and chains. A dead-end chain
   (dangling, cyclic, cross-group) or a survivor of another kind keeps today's behaviour.
3. **Alias scan, only when step 1 missed.** Once per `resolve_phase_b` call, load the group's
   alias-bearing entities (`Conn::entities_with_aliases`), drop `Merged` rows (FR-013), and index them
   by `(kind, alias_key)`. One holder: `AliasMatch`. Two or more: `AliasAmbiguous`.
4. Otherwise the embedding / LLM steps, as before.

`AliasMatch` takes the exact-name path in the decision loop (origin guard, `link_only` and
`protected` handling included), counts `dedup_paths.alias`, and skips the embedding, identifier-veto
and LLM steps, because the host or an earlier merge asserted the identity. `AliasAmbiguous` counts
`alias_ambiguous` and is forced to an `Insert`: letting the embedding or LLM step pick one of two
alias holders would defeat the ambiguity rule and make the result non-deterministic.

**Scoping is kind-only**, identical to the exact-name step ([ADR-0615](0615-kind-scoped-entity-identity.md)/0616):
same group, same kind. Requiring the extracted type in the target's labels would be stricter than the
primary step and make the two diverge.

### Why a Rust-side scan, not an index

lbug has no index over list elements, and Cypher `lower()` is avoided deliberately for Unicode
consistency (see `compute_lookup_key`). A hidden normalised `alias_keys` column would duplicate state
in the WAL and dump and could drift from `aliases`; a separate indexed table adds DDL, WAL and replay
surface. A single column keeps the migration trivial. The cost is one filtered scan of the group per
`resolve_phase_b` call, and only when some name misses the primary match; alias-bearing rows are few
(a few aliases per person). If benchmarks show a regression, the fallback is a per-`Db` index cached
and invalidated on alias writes. That is not built now.

### Reporting

`DedupPathCounts` gains `alias` and `alias_ambiguous`; they reach the `knowledge_process_chunk`
result and its published schema (additive, both `required`). Nothing else serializes `dedup_paths`
(`telemetry.rs` and `lcg-eval` have no reference), so the process result and its schema are the full
reporting set; no telemetry event changes. The result schemas for `knowledge_get_nodes_by_group`,
`knowledge_resolve_entity`, `knowledge_find_entities`, `knowledge_list_entities` and
`knowledge_get_entity_neighbors` declare `aliases`; the `knowledge_assert_entity` params schema and
MCP tool declare the input. The feature string is `entity_aliases`. No method is added, so the MCP
registry count (60) and scope buckets are unchanged.

## Consequences

- Merged-away names stop re-creating the duplicate; hosts can seed aliases. A person named in full
  in one episode and by first name only in a later one is **not** resolved by an alias: the bare
  first name is a new entity, as before #959. A host that wants cross-document resolution passes
  `aliases` to `knowledge_assert_entity`; document-scoped resolution is #971.
- Graphs and WALs from `v0.22.0-rc.1` may already hold aliases recorded by short-name merges. They
  are not cleaned up and still replay.
- Aliasless graphs behave, and log, exactly as before; the new counters are `0`.
- Minor release with a storage migration. Downgrade is unsupported once an alias exists.
- Out of scope: fuzzy, nickname, initial or surname-only matching; removing or editing an alias;
  repairing existing graphs (the host merges existing duplicates with `knowledge_merge_entities`).
- Two entities holding the same alias make every later mention of it an `alias_ambiguous` insert;
  merging the holders is the remedy.
