# meetings-v1: a meeting note with group statements (#957)

A fictional, single-note corpus for measuring **group-statement cliques**: the pairwise
person↔person edges, all with one fact text, that a sentence such as "A, B, C and D discussed X" is
sometimes extracted as. It contains no real or private data.

The note, `notes/meeting-marlin-core-sync-1.md`, has an attendee list in its frontmatter, five group
statements over four to five people, and two explicit pairwise statements as controls ("Bram Ellery
reports to Lena Moreau", "Priya Nandakumar and Aiko Osei will pair on …") that must survive.
Attendance edges are not asserted by this repo: the host does that from the frontmatter, and the
extraction prompt deliberately has no rule for them.

The fixture is hand-written and sits outside `retrieval-gen`, so `retrieval-v2`'s `corpus_version`,
`skeleton.sha256` and cassette are untouched. `skeleton.json` carries entities only (no value
facts), so the `value_facts.stated` and `misattached` ratios read 0/0; the metric of interest is
`value_facts.clique_edges`.

## Running it

Live extraction needs a model, so this is a maintainer step. Use the same model before and after a
change, and name it when posting the numbers:

```sh
lcg-eval retrieval --corpus crates/eval/fixtures/meetings-v1 \
  --ontology crates/eval/fixtures/retrieval-v2/ontology-v3.1.yaml \
  --keep-workspace /path/to/ws
lcg-eval graph-integrity --workspace /path/to/ws \
  --skeleton crates/eval/fixtures/meetings-v1/skeleton.json \
  --mapping crates/eval/fixtures/meetings-v1/graph-mapping.json --out /path/to/report
```

See [docs/graph-integrity-evaluation.md](../../../../docs/graph-integrity-evaluation.md#clique-edges-957).
