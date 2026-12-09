# Liminis Context Graph

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

**A local-first context graph engine.** One Rust binary that turns a stream of text into a queryable graph of entities, relationships, and episodes — combining property-graph storage, HNSW vector search, and full-text search in a single embedded service. No database server, no separate vector store, no search cluster: everything runs in one process, on your machine, against files in your workspace.

Originally inspired by the knowledge-graph ideas in [graphiti](https://github.com/getzep/graphiti), then deliberately narrowed: instead of a general framework over pluggable backends, `liminis-context-graph` is a purpose-built engine with one storage layer, one wire protocol, and a local-first design from top to bottom.

## Why

- **One embedded engine.** [LadybugDB](https://github.com/lbugdb/lbug) (the community continuation of KuzuDB) provides the property graph, HNSW vector indices, and full-text search in a single embedded database — no server process, no network hop, data in ordinary files under your workspace.
- **The write-ahead log is the source of truth — and it's just JSON.** Every mutation is appended to plain JSONL files under `.lcg/wal/` before it touches the database. The database is a derived index — delete it and `knowledge_rebuild_from_wal` reconstructs the entire graph from the log.
- **One database, many graphs.** `.lcg/wal/` is a WAL *root*: each `group_id` owns its own stream in `.lcg/wal/<group_id>/`, independently replayable and independently discardable. One process can hold several graphs at once without them bleeding into each other, and because a stream is just a directory of JSONL files it can be versioned, shipped, and replayed somewhere else.
- **Models stay out of process.** Embedding and LLM inference are reached through narrow adapters over the `/v1/embeddings` and `/v1/chat/completions` wire shapes OpenAI's API speaks. Embedding runs fully local out of the box on macOS; extraction can run fully local too, or against the hosted Anthropic API. The embedder also supports Bearer-token auth (`LCG_EMBEDDING_API_KEY`), so a hosted endpoint speaking that same shape and accepting a Bearer token is reachable too — OpenAI's own `/v1/embeddings` is the verified case; see [Configuration: Embedder sidecar](https://docs.liminis.app/liminis-context-graph/configuration#embedder-sidecar) or the full [Embedding Options](https://docs.liminis.app/liminis-context-graph/embedding-options) capability matrix for what to run on your platform.

The result is a context graph you can treat like the rest of your local tooling: a single process, a directory of files, versionable with git, rebuildable from its own log.

## How it works

```
                      ┌─────────────────────────────────────────────────┐
   text chunks        │  liminis-context-graph (one process)            │
  ──────────────────► │                                                 │
   JSON-RPC 2.0       │  extraction LLM ──► entities + relations        │
   over Unix socket   │  (out-of-process)   dedup + resolution          │
                      │                          │                      │
   search queries     │           1. append ┌────▼───────┐ .lcg/wal/    │
  ──────────────────► │           ────────► │ WAL (JSONL)│  <group_id>/ │
   hybrid results     │                     └────┬───────┘ one stream   │
  ◄────────────────── │           2. apply       │         per graph,   │
                      │                          │         source of    │
                      │                          │         truth        │
                      │           ────────► ┌────▼───────┐              │
                      │                     │ LadybugDB  │ .lcg/db/     │
                      │  embedder sidecar   │ graph+HNSW │ derived      │
                      │  (out-of-process)   │ +FTS       │ index        │
                      └─────────────────────┴────────────┴──────────────┘
```

**Ingestion**: `knowledge_process_chunk` sends a chunk of text through the extraction LLM, which returns typed entities and relationships (optionally constrained by your [ontology](https://docs.liminis.app/liminis-context-graph/ontology)). New facts are deduplicated against the existing graph, appended to the WAL, then written to the database with embeddings from the sidecar. Every chunk becomes a time-stamped **episode** linked to the facts it produced. Recommended maximum `chunk_text` size is 8,000 characters (default, overridable via `LCG_CHUNK_TEXT_ADVISORY_MAX_CHARS` — see [Configuration](https://docs.liminis.app/liminis-context-graph/configuration)): extraction quality degrades well before any context-window limit is reached, and a whole document or long page belongs in `knowledge_process_document`, which chunks it for you. The call still succeeds above the threshold — nothing is truncated, split, or rejected — but the result gains a `warning` field naming the actual size and the recommended maximum, and pointing at `knowledge_process_document`. Both `knowledge_process_chunk` and `knowledge_add_episode` also accept an optional `attributes` object — arbitrary structured metadata stored directly on the resulting episode, retrievable via `knowledge_get_episodes` and `knowledge_search_passages` alongside the facts extracted from the same chunk.

**Document mode: send the whole note, the server works out what changed.** With `knowledge_process_chunk` you chunk a document yourself, a section you stop sending stays believed for ever, a heading rename orphans the chunk ids under it, and every chunk you resend is re-extracted. `knowledge_process_document` takes the whole document (`doc_id`, `content`, optional `title`, `source_path`, `origin`, `effective_at`, `attributes`) as a completeness claim: the server chunks it by section, extracts only the sections whose text changed (an identical resubmission makes zero extraction calls), gives the extractor the title, heading path and a document map as context, and — only once every changed section has succeeded — supersedes the old versions and retires the sections that are gone. A failed call retires nothing. Each episode records its server-minted `revision_id` and its `byte_start`/`byte_end` span in the document. `knowledge_preview_chunks` (read scope) shows the chunking without writing anything, so a client needs no chunker of its own. Documents are capped by `LCG_DOCUMENT_MAX_BYTES` (2 MiB by default, checked once at startup); a larger one is refused with `document_too_large`, never truncated. A request line over `LCG_REQUEST_MAX_BYTES` (16 MiB by default) is refused with `-32005`, and `knowledge_process_chunk` refuses a `chunk_text` over `LCG_CHUNK_TEXT_MAX_BYTES` (512 KiB by default). See the [IPC & MCP Reference](https://docs.liminis.app/liminis-context-graph/ipc-mcp-reference).

**Corrections end belief, not history.** Resubmitting a `chunk_id` with changed content to `knowledge_process_chunk` supersedes that chunk's earlier episodes (in the same group, once the new ingest has succeeded) instead of leaving a corrected-away fact believed forever (an *identical* resubmission is a free no-op returning `status: "unchanged"`, so clients need no hash ledger), and `knowledge_mark_chunk_removed` does the same for a chunk that disappeared from its document. `knowledge_retire_document` does it for a whole document that disappeared (reason `document_removed`; idempotent, nothing deleted), and the hard deletes (`knowledge_delete_by_source`, `knowledge_delete_chunk_episode`) now report the entities they strand as `orphaned_entity_uuids`, deleting them only with `prune_orphans: true`. Nothing is deleted and `valid_at`/`invalid_at` are never written — belief time is separate from validity. Pass `believed_only` or `as_of` to the relationship reads to see what the graph believed, now or at any past time; by default reads are unchanged. To review a correction, `knowledge_get_correction_changes` shows the facts a superseded episode supported versus what its replacement supports, and `knowledge_get_affected_work` lists the episodes written while a dropped fact was believed that mention its entities — candidates by entity overlap, not proof of dependence. Both are read-only (MCP `read` scope). See the [IPC & MCP Reference](https://docs.liminis.app/liminis-context-graph/ipc-mcp-reference).

**Rename or move a note without re-extracting it.** Renaming a note changes its path, not its words, so removing it and ingesting it again under the new path would pay for the same extraction twice. `knowledge_move_document` (`write` scope; feature `move_document`) re-keys a document's existing episodes from an old `doc_id` / source path to a new one: no extractor, LLM or embedder call, and entities, relationships, embeddings and belief history stay as they are. Pass many moves in one call to rename a whole folder: they are applied all together or not at all, and a move into a document that already holds episodes (a merge, not a move), an unknown source or a source in another group is refused with nothing changed. Origin is not touched by a move; run `knowledge_stamp_origin` afterwards if the new location implies a different one. See the [IPC & MCP Reference](https://docs.liminis.app/liminis-context-graph/ipc-mcp-reference).

**Derived pages never corroborate themselves.** If an agent writes summary and synthesis pages back into the same notebook as your notes, those pages would otherwise come back as second, independent-looking sources for facts they only restated. Pass `origin` (`primary` — the default, `external`, `derived` or `answer`) to `knowledge_process_chunk` and `knowledge_add_episode`. Facts from `derived` and `answer` episodes stay linked for provenance but are counted separately: relationship and entity reads carry `support` (distinct source documents per origin; give a chunked note a `doc_id`) and `corroboration` (`primary` + `external`). Pass `origins: ["primary", "external"]` to `knowledge_find_relationships`, `knowledge_find_entities` or `knowledge_search_passages` to leave an agent's own pages out of what it reads back. A derived episode can neither rewrite an entity that has primary or external support nor end belief in a primary episode (such submissions are refused with an `origin_conflict:` error and write nothing), and a rebuild from the WAL preserves it all. For an existing graph, `knowledge_stamp_origin` (admin scope; dry-run first) stamps origin by source-path prefix or `attributes.kind` without re-extraction. Origin is the caller's claim; LCG does not authenticate it. See the [IPC & MCP Reference](https://docs.liminis.app/liminis-context-graph/ipc-mcp-reference).

**A deterministic health report, with no LLM.** "LLM wiki" systems check a notebook's health by having a model re-read the notes — slow, nondeterministic and growing with the notebook. `knowledge_lint` (read scope) answers the same questions from what the graph already records: currently-believed facts that conflict on a relation you declare single-valued, derived pages whose primary evidence was since corrected or superseded, facts backed only by derived content or a single source, orphan and near-duplicate entities, and entities mentioned in notes that never link to their page. Every finding has a stable id (so an app can track and dismiss it), a reason, the numbers behind it and citations to the episodes, documents, entities and facts involved; the report is paged and carries per-category counts. It makes no model call, never changes anything and suggests no fix. Origin is the caller's claim; LCG does not authenticate it. See the [IPC & MCP Reference](https://docs.liminis.app/liminis-context-graph/ipc-mcp-reference).

**Superseded is not the same as corrected.** A decision record replaced by a newer one *was* true until the replacement. Give episodes a `doc_id`, then call `knowledge_supersede_document` (`superseding_doc_id`, `superseded_doc_id`, `effective_at`) to say so explicitly — the graph never infers it. The old document's facts stop being believed once the supersession is recorded, but relationship reads report them as *in force* until the effective date (`belief.in_force`, `belief.supersession`), so a corrected fact (`cause: corrected`) and a superseded one (`cause: document_superseded`) can be told apart, and an as-of read between the effective and recording dates shows what the graph believed before it learned. The relation survives rebuild and checkpoint restore, and `valid_at`/`invalid_at` are never written.

**Search** is hybrid by default: `knowledge_find_entities` combines full-text search with two vector similarity signals (an entity's name and its summary, so a query that paraphrases an entity's summary — sharing no vocabulary with it — still finds it) via Reciprocal Rank Fusion; `knowledge_find_relationships` combines full-text and vector similarity; both return a per-result `search` object (`text_match`, `bm25_score`, cosine similarities) so you can tell a real match from top-k filler, and accept an optional `min_similarity` floor that drops distant vector neighbours before fusion; `knowledge_search_passages` does semantic passage retrieval, with an opt-in `mode: "hybrid"` that fuses BM25 over episode text with the vector ranking (weighted RRF plus belief-aware re-ranking; default set by `LCG_PASSAGE_SEARCH_MODE`, `vector` until the eval says otherwise); belief-aware re-ranking (a derived page below the primary note it cites, a superseded passage below its successor) is on by default and can be turned off per request with `belief_aware: false` or per workspace with `LCG_PASSAGE_BELIEF_AWARE=off`; passages whose episode has been superseded (a revised chunk's old text, a replaced document) are left out by default and come back, marked with `belief: "superseded"`, `superseded_at`, `superseded_by` and `supersession_reason`, only with `include_superseded: true`; it also takes an optional `queries` array of up to 5 caller-written rewrites of the question (keywords, a likely name, a hypothetical answer) that run the same pipeline and are fused with weighted RRF (the primary query keeps at least two-thirds of the weight), each result reporting which queries matched it (`matched_queries`) — LCG runs no model for this; `knowledge_get_entity_neighbors` and `knowledge_query_cypher` traverse the graph directly. For questions that are chains, lists or joins, `knowledge_walk` follows typed relations from a start entity along hops **the calling agent plans** from `knowledge_get_ontology` (relation types, a ranking phrase and a direction per hop, an optional answer type) and returns the chosen edges with typed endpoints plus a ready-to-read `facts_text` (with `include_provenance: true`, each edge also lists the live episodes that produced it and their source files, so a walk result can be cited); LCG makes no LLM call for it. Entities created before this summary-vector capability existed become semantically retrievable by summary via the `knowledge_backfill_summary_embeddings` admin tool. Rows that ended up with a zero-vector embedding because the embedder failed during WAL replay (counted per group as `zero_vector_rows` in `knowledge_status`) are invisible to vector search until repaired; the `knowledge_reembed_missing` admin tool re-embeds exactly those rows, for any of the four embedding kinds, without a full rebuild.

**Graphs are separated by `group_id`, and each one owns its WAL stream.** A `group_id` is a real isolation boundary, not a filter applied after the fact: entity resolution, dedup, merge, and purge are all scoped to it, so one graph's ingest cannot rewrite or delete another's data. Each group's mutations land in `.lcg/wal/<group_id>/`, which makes a single graph independently replayable (`knowledge_rebuild_from_wal`), independently disposable (`knowledge_delete_by_group`), and independently shippable — a stream is a directory of JSONL files, so it can be committed to git, distributed, and hydrated into someone else's database.

That is what makes **replication and layering** practical. A consumer can hydrate several upstream streams into one local database, each keeping its own `group_id`, and still query any one of them in isolation or all of them together. A stream carries a **generation identity** (`wal.generation`) so a consumer can tell a forward advance from a reset and never mistakes a rebuilt upstream for an extension of the one it already replayed. Because entities in different groups stay distinct at the graph layer, references *between* graphs are expressed as resolvable pointers (`knowledge_add_cross_group_edge`, `knowledge_rebind_pointers`) rather than raw edges — so a **layer graph** can carry its own `group_id` and connect entities across two source graphs without either source having to know about it, and without the link dangling when a source is re-ingested.

**Two transport surfaces.** By default the engine serves the Unix-socket JSON-RPC protocol shown above. It can equally run as a native **[Model Context Protocol](https://modelcontextprotocol.io) server over stdin/stdout** (`--mcp-stdio`), pointing any MCP client straight at the graph with no app or custom client in between. See the [IPC & MCP Reference](https://docs.liminis.app/liminis-context-graph/ipc-mcp-reference).

## Quickstart

### Install prebuilt binary

No Rust toolchain required:

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/liminisapp/liminis-context-graph/releases/latest/download/lcg-service-installer.sh | sh
```

Prebuilt binaries are published for **macOS (Apple Silicon)**, **Linux x86_64**, and **Linux ARM64** on every tagged release. If macOS blocks the binary, clear the quarantine attribute: `xattr -d com.apple.quarantine ~/.cargo/bin/liminis-context-graph`.

> **OpenSSL 3 is required at runtime.** lcg links it dynamically so your package manager's security updates reach it — we do not bundle it, and neither does LadybugDB upstream ([ladybug#681](https://github.com/LadybugDB/ladybug/issues/681)). Most systems already have it.
>
> - **macOS:** `brew install openssl@3`. The published Apple Silicon binary resolves OpenSSL at Homebrew's prefix (`/opt/homebrew/opt/openssl@3/lib`), so **Homebrew specifically** is required — a MacPorts install at `/opt/local` will not satisfy it. Building from source works with either.
> - **Debian/Ubuntu:** `apt install libssl3` — normally present already.
>
> If it is missing, the binary fails at launch with `Library not loaded: /opt/homebrew/opt/openssl@3/lib/libssl.3.dylib` (macOS) or `error while loading shared libraries: libssl.so.3` (Linux). See [Troubleshooting](#troubleshooting). Design rationale: [ADR-0550](docs/adr/0550-openssl-dynamic-linkage-via-rpath.md).

> **An embedder is required at runtime** — see [Configuration: Embedder sidecar](https://docs.liminis.app/liminis-context-graph/configuration#embedder-sidecar).

### Run it

```sh
# start your embedding service first — see Configuration: Embedder sidecar
cd your-workspace/            # the directory whose content you're indexing
liminis-context-graph         # creates .lcg/, binds .lcg/service.sock
```

### Talk to it

The service speaks newline-delimited JSON-RPC 2.0 over the socket — from any language:

```python
import socket, json

s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(".lcg/service.sock")
f = s.makefile("r", encoding="utf-8")

def call(method, params, id=1):
    s.sendall((json.dumps({"jsonrpc": "2.0", "id": id, "method": method, "params": params}) + "\n").encode())
    return json.loads(f.readline())["result"]

# ingest a chunk of text
call("knowledge_process_chunk", {
    "chunk_text": "Ada Lovelace wrote the first program for Babbage's Analytical Engine.",
    "chunk_id": "notes-0001",
    "source_file": "notes.md",
})

# hybrid (full-text + vector) entity search
print(call("knowledge_find_entities", {"query": "early computing pioneers", "num_results": 5}, id=2))

# graph + WAL health at a glance
print(call("knowledge_status", {}, id=3))
```

Or run it as a native MCP server instead — add to your client's MCP config:

```json
{
  "mcpServers": {
    "liminis-context-graph": {
      "command": "liminis-context-graph",
      "args": ["--mcp-stdio", "--scope=read,write"],
      "cwd": "/path/to/your-workspace"
    }
  }
}
```

### Build from source

Requires [Rust/Cargo](https://rustup.rs/), a C++20 compiler, and OpenSSL 3. The first build downloads a prebuilt lbug bundle (LadybugDB bindings), so the graph engine itself is never compiled — no `cmake` build step and no C++ dependency tree. lbug's `build.rs` does still compile its own small cxx FFI bridge locally at `-std=c++2a`, which is why a C++20 compiler is needed (GCC 13+ / a recent Clang; Ubuntu 22.04's GCC 11 is too old, as it lacks `<format>`). The bundle statically ships its other third-party dependencies, but since lbug 0.18.0 it links OpenSSL externally, so you also need `openssl@3` (macOS: `brew install openssl@3`; Debian/Ubuntu: `apt install libssl-dev`).

Released binaries need OpenSSL 3 too — they link it dynamically rather than bundling it, so the same `openssl@3` / `libssl3` requirement applies at runtime as well as at build time. See [ADR-0550](docs/adr/0550-openssl-dynamic-linkage-via-rpath.md).

```bash
cargo build --release                         # build both crates
cargo test -p lcg-core                        # integration tests (LadybugDB round-trip)
cargo run --example basic_ingest -p lcg-core  # example: ingest 3 docs, search, print
cargo run -p lcg-service                      # run the service binary
```

See [Getting Started](https://docs.liminis.app/liminis-context-graph/getting-started) for downstream-app bundling and pinned-release tarball URLs.

## Troubleshooting

### Offline / air-gapped startup

On a machine that has never run lcg before, `Db::open` would otherwise run `INSTALL vector` /
`INSTALL fts`, which lbug resolves by downloading those extensions from
`extension.ladybugdb.com` — a problem on an air-gapped host, behind an egress-restricted proxy,
or during a CDN outage. The published release archive bundles both extension binaries for its
target platform, so a fresh install never needs that download:

- **Default (bundled)**: the release archive ships a `.lbdb/extension/<version>/<platform>/`
  directory alongside the binary. `Db::open` finds it automatically (resolved relative to the
  running executable's own location) and loads each extension directly by its absolute path
  (`LOAD EXTENSION '<path>'`) — no `INSTALL`, no network call, no configuration needed.
- **`LCG_LBUG_HOME`**: set this environment variable to a directory containing your own
  `.lbdb/extension/<version>/<platform>/{vector,fts}/lib{vector,fts}.lbug_extension` tree to
  override the bundled location — useful for a custom packaging layout, a shared read-only
  mount, or staging extensions somewhere other than next to the binary. Takes precedence over
  the bundled path.
- **Neither available**: if `LCG_LBUG_HOME` is unset and no bundled directory is found relative
  to the running executable (e.g. running from a `cargo build` dev binary, or a release archive
  that wasn't extracted intact), behavior is unchanged from before this feature: lbug installs
  the extensions via its own default `INSTALL`/download path, which requires network access to
  `extension.ladybugdb.com` on first use.

A partial bundle or override directory (one of the two extension files present, the other
missing) is treated as a configuration error and fails loudly with the resolved path and the
missing file named, rather than silently falling through and reaching the network in what you
expect to be an offline deployment.

See [ADR-0559](docs/adr/0559-bundle-lbug-extensions.md) for the full design.

### `Library not loaded: /opt/homebrew/opt/openssl@3/lib/libssl.3.dylib` (macOS)

### `error while loading shared libraries: libssl.so.3` (Linux)

lcg links OpenSSL 3 dynamically rather than bundling it, so that your package
manager's security updates reach it — see
[ADR-0550](docs/adr/0550-openssl-dynamic-linkage-via-rpath.md) for why, and
[ladybug#681](https://github.com/LadybugDB/ladybug/issues/681) for upstream's
matching position. Both errors mean OpenSSL 3 is not installed where the binary
looks for it.

```sh
# macOS — Homebrew, required for the published Apple Silicon binary
brew install openssl@3

# Debian / Ubuntu
sudo apt install libssl3
```

Check what the binary actually wants with
`otool -L $(which liminis-context-graph)`. The published Apple Silicon binary
names Homebrew's stable prefix, `/opt/homebrew/opt/openssl@3/lib/libssl.3.dylib`
— that path is a symlink Homebrew maintains across `openssl@3` patch upgrades,
so it keeps working as OpenSSL is updated.

**MacPorts, or Homebrew somewhere non-standard?** The published binary will not
find OpenSSL there. Either symlink it into place, or build from source
(`cargo install --path crates/service`), which links against whatever your
package manager provides. Making the published binary relocatable across all
three prefixes is tracked in
[#550](https://github.com/verveguy/liminis-context-graph/issues/550).

This surfaces most confusingly under an MCP client, which usually reports only
"server failed to start" and discards the underlying dyld message. If an MCP
server fails to start with no explanation, run the binary directly from a
terminal first — the real error appears there.

## Scope

**In scope**: a single-user, local-first context graph engine, shipped as a library crate (`lcg-core`) and an IPC binary (`lcg-service`) that are peers — embed it in a Rust application, or drive it from any language over the socket.

**Multi-graph, not multi-tenant.** One process can hold many graphs, each with its own `group_id` and its own WAL stream, and a graph can be replicated into another database by shipping that stream. That is a data-organisation capability for one user's own workspaces and subscriptions — it is not tenancy. There is no authentication, no authorisation, and no per-tenant resource isolation: anything that can reach the socket can reach every group in the database. Treat the process boundary as the trust boundary.

**Out of scope, by design:**

- Storage engines other than LadybugDB — the single-engine bet is what keeps the service embedded, fast, and simple to operate.
- In-process ML runtimes (`tch`, `candle`, `onnxruntime`) — embeddings and extraction stay behind out-of-process adapters.
- Hosted or multi-tenant deployment — this is local-first infrastructure: one process, on your machine, serving one user. Groups separate that user's graphs from each other; they do not separate users from each other, and are not a security boundary.

## Documentation

Full reference documentation is published at **[docs.liminis.app/liminis-context-graph](https://docs.liminis.app/liminis-context-graph)**:

- [Getting Started](https://docs.liminis.app/liminis-context-graph/getting-started) — install, run, build from source, bundle in downstream apps.
- [Integrator Guide](https://docs.liminis.app/liminis-context-graph/integrator-guide) — building a client: the nine-method minimal profile, transport, groups, ingest/update/retire/delete, search, provenance and health checks.
- [Configuration](https://docs.liminis.app/liminis-context-graph/configuration) — every environment variable and CLI flag.
- [IPC & MCP Reference](https://docs.liminis.app/liminis-context-graph/ipc-mcp-reference) — the JSON-RPC and Model Context Protocol method surface.
- [Telemetry](https://docs.liminis.app/liminis-context-graph/telemetry) — structured JSONL events emitted on stderr.
- [Ontology](https://docs.liminis.app/liminis-context-graph/ontology) — the optional entity/relation type vocabulary.
- [Operations](https://docs.liminis.app/liminis-context-graph/operations) — WAL administration, degraded mode, and self-healing recovery.
- [Testing & Evaluation](https://docs.liminis.app/liminis-context-graph/testing-and-evaluation) — LLM cassettes and the extraction-quality eval harness.
- [Retrieval-Quality Evaluation](https://docs.liminis.app/liminis-context-graph/retrieval-quality-evaluation) — `lcg-eval retrieval`: LCG vs qmd on a notebook corpus (a fast 31-note smoke fixture and a realistic 408-note one), with confidence intervals so noise is labelled as noise.
- [ADR Index](https://docs.liminis.app/liminis-context-graph/adr/index) — architecture decision records (historical, not current-state, documentation).

The site documents the version stated on its home page and may lag `main` between releases; this README's quickstart always works against `main`.

## Repository layout

```
crates/core/             # lcg-core: library crate — all DB interaction
crates/core/benches/     # performance benchmarks (criterion)
crates/core/examples/    # standalone consumers demonstrating the library API
crates/service/          # lcg-service: binary crate — IPC service (builds `liminis-context-graph`)
crates/eval/             # lcg-eval: binary crate — extraction-quality and retrieval-quality (`retrieval`) eval harness
native/local-inference/  # Swift CoreML embedding/LLM sidecar for macOS
docs/                    # documentation site source (published at docs.liminis.app/liminis-context-graph)
docs/adr/                # architecture decision records (index at docs/adr/index.md)
specs/                   # feature specifications
```

## Dependencies

| Crate | Version | Role |
|-------|---------|------|
| `lbug` | `=0.21.2` | LadybugDB Rust bindings (pinned) |
| `thiserror` | `2` | Error type generation |

No ML-runtime dependencies (`tch`, `candle`, `onnxruntime`) are permitted — embeddings are produced out-of-process.

## Architecture decisions

See [`docs/adr/`](docs/adr/) for recorded architecture decisions ([index](docs/adr/index.md)). The project constitution lives at [`.specify/memory/constitution.md`](.specify/memory/constitution.md).

## Contributing

Contributions are welcome. See [`CONTRIBUTING.md`](CONTRIBUTING.md) for how to file issues, submit pull requests, and the required pre-commit checks. No CLA or DCO sign-off is required — contributions are accepted under the project's MIT license by inbound=outbound convention.

## Security

To report a security vulnerability, please use [GitHub's private vulnerability reporting](https://github.com/liminisapp/liminis-context-graph/security/advisories/new) rather than filing a public issue. See [`SECURITY.md`](SECURITY.md) for supported versions, response time, and disclosure policy.
