# ADR-0937: Params, Result and Progress-Frame Schemas for Every Method; Unknown-Param Reporting; Method-Not-Found Before the Degraded Guard

**Status**: Accepted
**Date**: 2026-11-30
**Issue**: #937

## Context

ADR-0852 published a result schema for seven of the roughly sixty dispatched methods. A consumer audit
(Liminis Notes against v0.21.0) found about twenty latent mismatches in the rest: wrong field names in
progress frames and edges, wrongly shaped payloads (`corrections.aliases` as objects), and request keys lcg
silently ignores (`offset` for `cursor`, `group_ids` for `group_id`, `center_node_uuid`, `corrections_file`,
`queryCypher` `params`). Silently ignored keys are the dangerous class: the call succeeds and does something
other than what the client asked. A call to a method that does not exist (`knowledge_recover_autonomous`)
also returned `DbUnavailable` in degraded mode, because the degraded guard ran before dispatch, so the missing
method looked like a transient outage.

Handlers read `req.params` as a raw `serde_json::Value` (`p["x"].as_str()`), so nothing structural says which
params a method reads, and nothing on the dispatch path may change shape (ADR-0852's no-wire-change rule).

## Decision

- **One table of dispatched methods, in `lcg-core` (`crates/core/src/methods.rs`).** A row per method:
  name, every top-level param it reads (aliases included), and whether it streams. It is the existence list
  (`Method not found`), the known-params list (unknown-param detection) and the key the published schemas are
  checked against. It is a deliberate duplicate of the MCP registry's param names: core cannot depend on
  `lcg-service`, and core-side detection serves IPC and standalone MCP alike. Duplication is guarded by tests
  rather than avoided. Rejected: installing the registry into core at startup (a forgotten install silently
  disables detection and core tests could not exercise it); typed param structs in every handler (a large
  change that risks byte-identical behaviour for known params).
- **The table cannot drift quietly.** `method_table.rs` asserts the table equals the `match` arms of
  `handlers::handle` (so a new arm without a row fails), that `streams` equals the arms that take
  `progress_tx`, and scans every handler body's literal param reads (`["x"]`, `.get("x")`) against the row
  (reads inside shared helpers are covered by the next guard). `params_contract` in `lcg-service` asserts each
  registry tool's input-schema properties equal the row's `params`. A short allowlist (`NOT_PARAMS`) names
  literal keys that are output fields, with reasons.
- **Params schemas are generated from the MCP registry**, wrapped with `$schema`/`title`/`description` plus
  the reserved keys, and committed as `contract/params/<method>.params.schema.json`. One hand-authored
  source then serves MCP clients and contract consumers; a second hand-written set would drift from it.
  `health_check`, which has no MCP tool, gets an empty-params schema.
- **Result and progress schemas follow ADR-0852**: schema-only `schemars` mirror types in
  `crates/core/src/contract/` (now grouped by area), a drift test, and real-handler validation with negative
  cases (`tests/contract_*.rs`; progress frames are captured through a `progress_tx` channel). Results at
  `contract/<method>.schema.json` keep their names; progress frames are
  `contract/progress/<method>.progress.schema.json`, a `oneOf` over the frame shapes the method emits,
  including, for `process_chunk` and `process_document` (the cooperative-cancel methods), the transport heartbeat. `knowledge_recover*` do not stream and have no progress schema.
  Every result schema gets an optional `warnings` array injected centrally. A method whose real result
  cannot be driven in a test is listed in that test file's `UNEXERCISED` with a reason (ADR-0852 allows a
  derived-from-code gap).
- **Completeness is a test, not a convention.** `contract_completeness.rs` fails, naming the method, when a
  dispatched method lacks a params or result schema, when a streaming method lacks a progress schema, and when
  a schema file has no dispatched method. There are no exclusions.
- **Unknown params: warn by default, reject on request.** A top-level `params` key that is neither in the
  method's row nor reserved (`_progress_token`, `_strict`) is added to the result's `warnings` array, one entry
  per key, merged after any `warnings` already present; nothing else about the call changes. A request with
  only known keys produces a byte-identical response (no `warnings` key at all). With `"_strict": true` the
  request is rejected with JSON-RPC `-32602` (`data.reason = "unknown_params"`) before the degraded guard, the
  write-policy check and any handler work, so it has no side effect. Detection never descends into values
  (`attributes`, `queryCypher` `params`, ontology/corrections payloads are free-form). Strict mode is per
  request; a service-wide default is not added now (the issue allows it to follow). Rejected: strict by
  default (it would break every client that sends an extra key today). A result that is not an object, or
  whose `warnings` is not an array, is left alone and the notice goes to stderr.
- **Existence is checked before the degraded guard.** `handle` first looks the method up in the table:
  unknown means `Error::Ipc("Method not found: <name>")` in every state, with the code unchanged (`-32000`).
  Existing methods keep their degraded behaviour. The MCP transports already refuse an unregistered tool before
  dispatch, so standalone and attached MCP agree. Rejected: switching the code to JSON-RPC `-32601`, which is a
  wire change for raw-socket clients that match on `-32000`; it can be its own breaking-change issue.
- **Formats are documented, not changed.** `ZonelessTimestamp` (database `TIMESTAMP`s, `YYYY-MM-DD HH:MM:SS`,
  UTC, no offset), `OffsetTimestamp` (values lcg formats, RFC 3339 with an offset) and `SourceDescription`
  (`<source_file>:<chunk_id>`, ADR-0853; free-form for `knowledge_add_episode`) are schema-only string types
  with a description and, where real output was verified, a pattern. A field that can be either stays a plain
  string whose description says so. Switching timestamps to RFC 3339 would be a wire change and is out of scope.
- **Release assets.** `scripts/stage-contract-assets.sh` flattens the three kinds into the release
  (`<method>.schema.json`, `<method>.params.schema.json`, `<method>.progress.schema.json`) and writes two
  manifests. `contract-manifest.json` is left exactly as #852 shipped it (result schemas only, one entry per
  method, no `kind`), so existing readers are unaffected and the change stays additive. The new
  `contract-manifest-v2.json` lists all three kinds, each entry tagged with its `kind`; `method` repeats across
  kinds there and entries are ordered result, params, progress per method. A missing or empty kind directory
  fails the release job.

## Consequences

- A client can contract-test its requests, responses and streamed frames for every method it calls, and a
  misspelt or unsupported param is visible at run time instead of silently dropped.
- Adding a method now also needs a table row, a registry entry, a result mirror (and a progress mirror when it
  streams), regenerated schemas and a changelog fragment; the failing test names the missing piece.
- The row's `params` can still omit a param read only inside a shared helper whose key is not in the registry;
  the registry cross-check and the handler scan make that unlikely, not impossible. The consequence is a
  false `warnings` entry in default mode, or a rejected valid request in strict mode, which is why strict mode
  is opt-in.
- `warnings` joins every result schema as an optional array, an additive change.
- Consumers of `contract-manifest.json` need no change. Readers that want params or progress schemas use
  `contract-manifest-v2.json` and select entries by `kind`.
