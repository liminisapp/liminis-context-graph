### Upgrade notes

- **BREAKING for raw-socket clients: `knowledge_search_passages` no longer returns superseded
  passages by default (#1054, implements #1052).** A passage whose episode is no longer believed
  at the query instant (a revised chunk's old text, a `chunk_removed` or retired chunk, a replaced
  document, an uncommitted document revision) is now left out of every mode (`vector`, `hybrid`,
  `rerank` / `expand`, `queries`) and whatever `belief_aware` or `LCG_PASSAGE_BELIEF_AWARE` says.
  Before, the stale text came back ranked about 1e-9 below its replacement, so a client that
  quoted the top passages could quote text that had been replaced. The exclusion runs before
  `num_results` is applied, so you still get up to `num_results` current passages. A supersession
  scheduled for a future instant is still believed and is still returned. Raw-socket clients, the
  liminis Electron app (`graphiti_service.py`) and `--mcp-stdio` / `--connect` MCP clients that
  show history or audit views must send **`include_superseded: true`** to get the old results
  back. Detect the new behaviour with the `passages_exclude_superseded` feature string in
  `knowledge_capabilities`.

### Added

- **`include_superseded` on `knowledge_search_passages` (#1054).** Optional boolean, default
  `false`; `true` returns the superseded passages too, each ranked below its successor when
  `belief_aware` is on. Also an MCP tool parameter.
- **`belief` on every passage (#1054).** `current` or `superseded` whenever the episode's
  supersession state is known, not only on a reranked passage. A superseded passage also carries
  `superseded_at`, `superseded_by` and `supersession_reason`. A revised chunk keeps its `name`, so
  cite and de-duplicate by `uuid`, not `name`. The response schema gains the three fields.

### Changed

- **A demoted passage's `score` is not materially lowered (#1054).** ADR-0806 said it "is lowered
  as well"; it is set to just below its successor (a margin of about 1e-9). The documentation and
  the MCP tool text now say so; read `belief` to tell a superseded passage from a current one.
- **The eval harness's `lcg-passages*` configurations send `include_superseded: true` (#1054)** so
  the committed baselines stay comparable.
