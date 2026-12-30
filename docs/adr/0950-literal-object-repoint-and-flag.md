# ADR-0950: Re-point or Flag Literal-Object Self-Loops That Name Another Entity

**Status**: Accepted
**Date**: 2026-11-30
**Issue**: #950 (implements community report #949; narrows [ADR-0823](0823-literal-object-edges-as-self-loops.md))

## Context

[ADR-0823](0823-literal-object-edges-as-self-loops.md) lets ontology-mode extraction store a
literal-valued fact as a self-loop marked `literal_object`. On a real workspace under a strict
ontology (30 entity types, 30 relation types, Haiku 4.5) about 10% of extracted edges were such
self-loops, and 6 of the first 14 were wrong: 5 named another entity extracted from the same
episode ("Program X has Person A as a key stakeholder" stored as `Program X RELATED_TO Program X`,
"Person B is Person C's counterpart" stored as a `COLLABORATES_WITH` self-loop), and one stated no
value at all, only a description of the page.

Three causes:

1. The prompt says to use the same-entity form only when no other listed entity takes part, but the
   model does not follow that reliably.
2. Nothing checked the edge when it was stored. The suspected-misattachment check and the
   direction/signature check both skip literal-object edges.
3. Any relation could hold a literal self-loop, including symmetric relations that can never
   sensibly point an entity at itself.

ADR-0823 considered and rejected two things this ADR now does: a per-relation ontology flag ("every
relation would need declaring"), and re-pointing a detected pin ("there is no target to re-point
to"). Both rejections hold for the *pin* case, where the fact names no second entity. They do not
hold here: when the fact names another entity of the episode there is a target, and the ADR's
Consequences section named marking such a self-loop as "the first thing to add".

## Decision

**Prompt (ontology mode only).** The same-entity form is only for a literal value: a number, amount,
date, duration, status, role or title. It is never used when the object is another entity in the
ENTITIES list or the fact names one. A description with no value is not a fact and is not
extracted ("description" and "quality" are deliberately not added to the allowed kinds). BAD/GOOD
examples are modelled on the report, with the prompt's existing fictional names. The free-form
prompt is unchanged (golden file).

**Storage check.** When an edge would be stored as `literal_object`, its fact is matched against
the *other* entities of the same episode: whole words, case-insensitive, a possessive allowed, on
the extracted name or an alias. Here an alias is another extracted name of the episode that
resolved to the same entity, because the schema has no alias column and Phase C must not read the
database for this. The subject's own entity is excluded, as is any name whose words are contained in
the subject's name ("Marlin Core" for "Marlin Core Platform"). Then:

- **exactly one candidate** → the target is re-pointed, the edge goes through the ordinary
  direction/signature check (a swap or `signature_mismatch` applies as for any two-entity edge),
  and it is stored without `literal_object` and with `attributes.repointed_from_literal = true`;
- **several candidates** → the self-loop is kept with `literal_object = true` and
  `suspected_misattachment = true`; it is never diverted, because the candidates are real entities;
- **none** → unchanged, unless the relation refuses literal objects (below).

**Ontology fields**, beside `symmetric` and `extract`:

- `literal_object` (default `true`; default `false` for `symmetric: true`; an explicit value wins):
  whether a literal self-loop may be stored on this relation.
- `literal_target` (default `false`): at most one extractable relation. A genuine value self-loop
  (no candidate) on a relation with `literal_object: false` is stored on it, keeping the model's
  relation in `attributes.original_relation_type`, with `literal_object` still `true`. With no
  `literal_target` declared the self-loop stays and is flagged. A second `literal_target` is a load
  error naming both relations; the runtime loaders log it and fall back to free-form like any other
  invalid ontology, and `load_ontology_from_path` returns the `Err`.

lcg adds no built-in relation type. Hosts declare the attribute relation; `HAS_ATTRIBUTE` with
`literal_target: true` is the recommended pattern.

Both fields enter the ontology hash under ADR-0032's append-only-when-present rule. Because the
loaded struct stores the *effective* `literal_object`, it is hashed only where it deviates from its
default (`!symmetric`), so an existing ontology, including one with `symmetric: true`, keeps its
hash.

**Reporting.** `edges_literal_repointed` and `edges_literal_misattached` join `edges_literal_object`
in the process result (`knowledge_process_chunk`, its schema, the MCP tool description). A flagged or
diverted self-loop is still stored with `literal_object = true`, so it counts in `edges_literal_object`
(which stays an upper bound) and, if flagged, in `edges_literal_misattached` as well; a re-pointed edge
is an ordinary edge and counts only in `edges_literal_repointed`. Flagged self-loops do not bump
`edges_suspected_misattachment`, which stays two-entity only. `knowledge_get_ontology` returns both
fields per relation. The feature string is `literal_object_repoint`. No telemetry event is added:
`edges_literal_object` was never in telemetry, and the counters appear in the same surfaces it does.
`lcg-eval graph-integrity` gains `value_facts.self_loop_naming_entity`.

## Consequences

- A fact that names exactly one other entity becomes a real edge. This is a text heuristic: a fact
  that names another entity only incidentally ("Marlin Core's budget was approved in Basalt
  Supply's quarter: $4,200") is re-pointed wrongly. The single-candidate rule and the orientation
  check are the only guards, and the graph-integrity metric is how it is measured.
- A value-free description that names no entity (`Product T FOCUSES_ON Product T`) is not caught at
  storage. There is no value detection; the prompt is the only defence.
- **Behaviour change for existing ontologies:** a `symmetric: true` relation now defaults to
  `literal_object: false`, so literal self-loops on it are re-pointed, diverted or flagged where
  they were stored silently. Set `literal_object: true` on the relation to keep the old behaviour.
- Existing graphs are not repaired; re-extraction picks up the new behaviour. No storage migration.
- `RelationTypeDef` gained two public fields; every struct-literal construction site was updated.
- Ontology-mode extraction prompts change, so any ontology-mode cassette keyed on the prompt text
  re-keys (ADR-0044, ADR-0900). The free-form prompt and its cassette keys are unchanged.

## Alternatives considered

- **Alias via the stored entity's canonical name.** Needs a database read per edge under the write
  lock. Rejected.
- **Falling back to a flagged self-loop when the re-pointed edge fails the signature check.** That
  discards a real relationship; the mark-never-drop precedent of ADR-0816 is to store it with
  `signature_mismatch`.
- **Diverting an ambiguous self-loop to the `literal_target`.** The candidates are real entities, so
  an attribute relation would be wrong as well; it is flagged in place.
- **A built-in `HAS_ATTRIBUTE` relation.** The ontology belongs to the host.
