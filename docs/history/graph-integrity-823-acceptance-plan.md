# Graph-integrity evaluation: E13 reconciliation and the #823 acceptance plan (2026-11)

**Status: superseded, kept for history.** This text was part of
[`graph-integrity-evaluation.md`](../graph-integrity-evaluation.md) until #1024 moved it here. It
reconciled the command's first figures with the E13 baseline (#819, PR #822) and set out the
before/after runs that were to accept #823. Those runs were never made as written, so the
`_pending_` cells below were never filled in. The effect of #823 was measured instead by E17
(2026-11-22), a fresh ontology extraction compared with the E13 graph, which predates #816, #823
and #824, so it is not the same-commit before/after this plan called for. For recorded results, see
[Latest recorded results](../graph-integrity-evaluation.md#latest-recorded-results) and
[retrieval-experiments.md](../retrieval-experiments.md#current-standing). The text below is
unchanged, except that the ADR link was adjusted for this directory.

---

## Reconciliation with the E13 baseline

The E13 table in #819 came from a one-off script outside LCG that is not in this repository.

> **Provenance of the figures below.** The numbers in this section are **maintainer-reported**: the
> maintainer ran the command on three kept v2 workspaces (free-form, ontology v3.1, v3.1 after the
> #816 repair) and reported the results on PR #822, including that the workspaces were byte-identical
> afterwards and that a run takes about 0.14 s. The kept workspaces and the E13 script are not in
> this repository, so these figures cannot be reproduced from the repo alone, and SC-001 is not
> verified by anything committed here. The repo's own checks are the unit tests (including the
> hand-built graph and the shipped-mapping coverage test).

**Denominators.** The command finds **60** true links (five attributes × 12 pairs) and **440**
literal value facts; E13 used 72 and 428 (the same sum of 500). The difference is the 12 `Location`
links: E13 scored them as links because the value resolves to a graph node, while here a skeleton
fact is a link only when its value is a skeleton entity, so `Location` counts as a value fact. Excluding
`Location` from E13's figures gives this command's link rows:

| | expected relation type | direction correct |
|---|---|---|
| ontology v3.1 | 59/60 | **44/59** (Account manager 6/12, Exception approver 5/12) |
| v3.1 after #816 repair | 59/60 | **59/59** |
| free-form | 53/60 | 53/53 |

As reported, these equal E13's 56/71 → 44/59 and 71/71 → 59/59 once its 12 `Location` links are removed. Scoring
`Location` as a link (`LOCATED_IN`, subject to object, when its value resolves to a graph node, as E13
did) is a possible later extension of the mapping and the scoring rule.

**Other rows (maintainer-reported).** Typing is 47/48 on the ontology graphs with all 48 entities found; junk nodes are 13
on the ontology graphs (the same list as E13); value facts are 293/440 stated with 27 misattached,
against E13's 290/428 and 29 under its looser matching; all 975 `signature_mismatch` marks written by
the #816 repair are read on the repaired workspace.

**The mapping must name the ontology's relation types.** A link attribute whose mapping lists only
free-form names scores 0/12 expected type and 0/0 direction on an ontology graph, which hides the
defect the report exists to catch. This happened for `Account manager` (`CONTACT_FOR`) and
`Exception approver` (`APPROVES`) until they were added. The unit test
`shipped_v2_mapping_covers_the_ontology_relation_types` requires every v2 ontology relation type
(`OWNS`, `SUPPLIED_BY`, `CONTACT_FOR`, `APPROVES`, `REPORTS_TO`) to be in the mapping with the
expected direction. A mapping for another corpus needs the same check against its ontology.

Remaining residuals come from the string rules above: the junk count depends on the note-ID rule (an
exact ID or a prefixed slug with a digit segment), and free-form typing depends on the `node_types`
list in the mapping, which is the tuning point for a free-form graph's labels.

## Value-fact misattachment (#823)

Under an ontology, value facts were pinned to unrelated entities (27 of 440 misattached on the
ontology v3.1 graph above, against 2 free-form). #823 stores a literal-valued fact as a self-loop on
the entity it describes ([ADR-0823](../adr/0823-literal-object-edges-as-self-loops.md)). The acceptance
targets: misattached at most 3 under ontology v3.1, stated not lower than the baseline, and the other
metrics within ±1 of a baseline from the same commit (direction-correct compared as a rate when the
denominators differ), with free-form unchanged within ±1.

### Why value facts are not stated: free-form proxy

> **Provenance.** Research for #823 analysed the checked-in free-form v2 cassette
> (`crates/eval/fixtures/retrieval-v2/cassette.jsonl`, recorded 2026-11-18 with Haiku 4.5, from
> prompts that predate #816 and #824) with a script kept outside the repository. It counts the
> *union of extractions* across the cassette's 1,006 calls, not a stored graph, so its figures
> approximate the command's rather than reproduce them (252/440 stated, against E13's free-form
> 259/428; 2 misattached, matching E13). The ontology v3.1 graph is not in the
> repository; its breakdown comes from `--unstated-breakdown` on the maintainer's kept workspace
> (below).

Of the 440 value facts, 201 were not stated on any edge of their entity in the stating note:

| Cause | Facts |
|---|---|
| Only in the entity's node summary | **138** |
| On another entity: an edge not incident to it | 23 |
| On another entity: another node's name or summary | 13 |
| Present in another surface form | 3 |
| Absent | 24 |

Most of the gap is not missing data: two thirds of it sits in the entity's summary, which "stated"
does not read. Only about 24 facts (5%) look genuinely absent, so a follow-up fix for the gap is
warranted only if the ontology graph's breakdown differs materially. 335 of the 1,006 chunks had
fewer than two entities, which the free-form prompt gives no way to carry an edge for.

### Before and after (maintainer-reported, pending)

> **Provenance.** To be filled in from the figures the maintainer reports on the #823 PR. Like
> #819's, these runs need kept v2 workspaces and live extraction, which the repository alone cannot
> reproduce. The repository's own checks are the deterministic tests (`crates/core/tests/it/literal_object_edges.rs`,
> the prompt golden file, and the graph-integrity unit tests).

Produce each arm from a fresh extraction with the same model and settings. **Before** is `main` at
the merge base without this change, **after** is this branch. Ontology-mode ingest uses
`lcg-eval retrieval --ontology` and kept workspaces (#821, ADR-0821), now on `main`:

```sh
# per arm and mode: extract v2 into a kept workspace, then
target/release/lcg-eval graph-integrity --workspace <ws-before> --unstated-breakdown --out <dir-before>
target/release/lcg-eval graph-integrity --workspace <ws-after>  --unstated-breakdown --out <dir-after> \
  --compare <dir-before>/report.json
```

Also read a sample of the after-change `HAS_MEASURE`, `HAS_TERM` and `SCHEDULED_FOR` edges: a pin
moved into a compound fact that names the other entity passes the metric while staying wrong.

**Ontology v3.1**

| Metric | Before | After | Target |
|---|---|---|---|
| Value facts stated | _pending_ | _pending_ | ≥ before |
| Value facts misattached | _pending_ | _pending_ | ≤ 3 |
| Self-loops naming another entity | _pending_ | _pending_ | lower |
| Entities found | _pending_ | _pending_ | ±1 |
| Typed as expected | _pending_ | _pending_ | ±1 |
| True links present | _pending_ | _pending_ | ±1 |
| Expected relation type | _pending_ | _pending_ | ±1 |
| Direction correct | _pending_ | _pending_ | ±1 (rate) |
| Junk nodes | _pending_ | _pending_ | not higher |
| `edges_literal_object` / `edges_literal_repointed` / `edges_literal_misattached` / `edges_suspected_misattachment` (ingest totals) | — | _pending_ | reported |

**Free-form**

| Metric | Before | After | Target |
|---|---|---|---|
| Every graph-integrity metric | _pending_ | _pending_ | ±1 |
| Value facts misattached | _pending_ | _pending_ | ≤ 3 |
| Junk nodes | _pending_ | _pending_ | not higher |

**Ontology v3.1, not-stated value facts by cause (`--unstated-breakdown`)**

| Cause | Before | After |
|---|---|---|
| Only in the entity's node summary | _pending_ | _pending_ |
| On another entity | _pending_ | _pending_ |
| Present in another surface form | _pending_ | _pending_ |
| Absent | _pending_ | _pending_ |
