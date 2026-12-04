---
layout: default
title: liminis-context-graph
---

# liminis-context-graph

A local-first context graph engine. One Rust binary that turns a stream of text into a
queryable graph of entities, relationships, and episodes — combining property-graph storage,
HNSW vector search, and full-text search in a single embedded service, built on
[LadybugDB](https://github.com/lbugdb/lbug). No database server, no separate vector store, no
search cluster: everything runs in one process, on your machine, against files in your
workspace.

This page documents **v{{ site.version }}**, built directly from that release tag's `docs/`
tree — not from `main`. Unreleased changes merged to `main` since this tag are not reflected
here; use the version switcher in the footer to browse other published releases.

Source: [github.com/{{ site.repository }}](https://github.com/{{ site.repository }}). The
[`README`](https://github.com/{{ site.repository }}/blob/main/README.md) has a short overview
and a standalone quickstart; this site is the full reference.

## How it fits together

One process, one socket, one database directory. A client speaks JSON-RPC over a local
socket (a Unix socket on macOS and Linux, a named pipe on Windows), or MCP over stdio;
extraction calls out to an LLM; everything else — graph storage, vector index, full-text
search, the write-ahead log — is embedded.

```c4 static height=26rem
Person(user, "You", "Or an agent acting for you")
System_Ext(client, "MCP or JSON-RPC client", "Claude Desktop, an editor, your own code")

System_Boundary(proc, "liminis-context-graph (one process)") {
  Container(ipc, "IPC surface", "JSON-RPC + MCP over a Unix socket", "The whole API, and the trust boundary")
  Container(core, "Graph engine", "Rust", "Episodes, entities, relations, dedup, canonicalisation")
  Container(extract, "Extraction", "Rust", "Turns text into entities and relations")
  ContainerDb(store, "Embedded stores", "LadybugDB", "Property graph, HNSW vectors, full-text index, WAL")
}

System_Ext(llm, "LLM provider", "Local or hosted — the only network call")

Rel(user, client, "Asks questions, adds documents")
Rel(client, ipc, "JSON-RPC / MCP over a socket")
Rel(ipc, core, "Dispatches")
Rel(core, extract, "Sends episode text to")
Rel(extract, llm, "Prompts")
Rel(core, store, "Reads and writes")
```
<picture><source media="(prefers-color-scheme: dark)" srcset="./diagrams/index-1-dark.svg" /><img src="./diagrams/index-1.svg" alt="Diagram 1 from index.md" /></picture>

Everything inside that boundary is one binary and files in a directory you own. The
only arrow leaving it is the LLM call, and a local model keeps even that on your
machine.

**Multi-graph, not multi-tenant.** One process can hold many graphs, each with its own `group_id`
and its own WAL stream — see [IPC & MCP Reference: group_ids semantics](ipc-mcp-reference.md#group_ids-semantics-omitted-vs-empty)
and [Operations](operations.md) for the mechanics. That's a data-organisation capability for one
user's own workspaces and subscriptions, not tenancy: there is no authentication, no
authorisation, and no per-tenant resource isolation. Anything that can reach the socket can reach
every group in the database — treat the process boundary as the trust boundary.

## Reference pages

- **[Getting Started](getting-started.md)** — install (macOS, Linux, Windows), run, build from source, bundle in downstream apps.
- **[Integrator Guide](integrator-guide.md)** — start here to build a client: the transport, the nine-method minimal client profile, groups, ingest/update/retire/delete, search, provenance and health checks.
- **[Configuration](configuration.md)** — every environment variable and CLI flag.
- **[Embedding Options](embedding-options.md)** — one capability matrix of local and remote embedding backends: platform, install, cost, and dimension.
- **[IPC & MCP Reference](ipc-mcp-reference.md)** — the JSON-RPC and Model Context Protocol method surface.
- **[Telemetry](telemetry.md)** — structured JSONL events emitted on stderr.
- **[Ontology](ontology.md)** — the optional entity/relation type vocabulary.
- **[Operations](operations.md)** — WAL administration, degraded mode, and self-healing recovery.
- **[Testing & Evaluation](testing-and-evaluation.md)** — running lcg in your own tests, LLM cassettes, and the extraction-quality eval harness.
- **[Test Providers](test-providers.md)** — `--embedder test` / `--extractor test`: built-in deterministic, offline providers and the fact-line contract, for consumers' own tests.
- **[Full-Corpus Benchmark Runbook](eval-full-corpus-runbook.md)** — maintainer procedure for full-corpus model comparison.
- **[Extraction-Quality Evaluation](extraction-quality-evaluation.md)** — what the extraction eval measures, how to run it, and the latest recorded results.
- **[Retrieval-Quality Evaluation](retrieval-quality-evaluation.md)** — `lcg-eval retrieval` and `lcg-eval graph-qa`: what they measure on the checked-in fixtures, bootstrap confidence intervals, the question/judgement format, the LCG vs qmd comparison, and how to run them, including on a private notebook.
- **[Graph-Integrity Evaluation](graph-integrity-evaluation.md)** — `lcg-eval graph-integrity`: a deterministic report on an extracted graph (typing, links, direction, value-fact attachment, junk, signature marks) scored against a fixture skeleton, with `--compare` for before/after.
- **[Retrieval Experiments](retrieval-experiments.md)** — master record of every retrieval experiment: what was tried, the v2/v1 scores, and what was decided.
- **[WebBrain retrieval suggestions (research)](https://github.com/liminisapp/liminis-context-graph/blob/main/docs/research/webbrain-retrieval-suggestions.md)** — findings and recommendations on the OR lexical leg, score semantics and #812's floor, merge-by-similarity, and `lcg-eval` report hygiene (#843, #847, #848, #849).
- **[Release Process](release-process.md)** — maintainer checks around a release: verifying CI before tagging, release assets and post-merge packaging, and docs publishing and republishing.
- **[ADR Index](adr/index.md)** — architecture decision records (historical, not current-state, documentation — see the index for framing).

## llms.txt

[`llms.txt`](llms.txt) and [`llms-full.txt`](llms-full.txt) provide this site's content in a
form suited to LLM ingestion. `CLAUDE.md` (agent guidance for contributors working in this
repository) is referenced from `llms.txt` but is not itself published here. `llms-full.txt` is
generated when the site is built, so it exists on the published site but is not a file in the
repository (the link does not resolve on github.com).
