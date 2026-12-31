# Method contract (JSON Schemas)

[JSON Schema](https://json-schema.org/) (draft-07) files for **every method in the dispatch table**,
versioned with each release and attached to the GitHub release next to the binaries. They are the
machine-readable shape of what `liminis-context-graph` accepts and returns.

Three kinds, one file per method each:

| Kind | Path here | Release asset name | Describes |
|---|---|---|---|
| result | `<method>.schema.json` | `<method>.schema.json` | the JSON-RPC `result` of a successful call (`health_check`, `knowledge_status`, `knowledge_lint`, ... all of them) |
| params | `params/<method>.params.schema.json` | `<method>.params.schema.json` | the `params` object: every top-level key the method reads (aliases included), with types, required-ness and defaults |
| progress | `progress/<method>.progress.schema.json` | `<method>.progress.schema.json` | the `{"type":"progress",...}` frames a streaming method writes for `_progress_token`; only the nine methods that stream have one (a detached `knowledge_process_batch` call, #1039, returns once and does not stream; `knowledge_job_status` is not a streaming method, so the batch's `item` frame schema is the only batch progress schema) |

The result names are the ones published since #852 and do not change. The release carries two
manifests: `contract-manifest.json` is unchanged since #852 (result schemas only, each entry `method`,
`file` and `sha256`, no `kind`), and `contract-manifest-v2.json` lists every file of all three kinds with
its `method`, `kind` and `sha256`.

**Do not edit these files by hand.** Results and progress frames are generated from the schema-only
types in [`crates/core/src/contract/`](../crates/core/src/contract/); params come from the MCP
registry's input schemas (`crates/service/src/mcp/tools.rs`), which `lcg_core::methods` is
cross-checked against. Tests fail when a file is stale or missing:

```sh
LCG_UPDATE_CONTRACT=1 cargo test -p lcg-core --lib committed_schemas_match_generated   # results + progress
LCG_UPDATE_CONTRACT=1 cargo test -p lcg-service params_contract                        # params
```

A test (`crates/core/tests/it/contract_completeness.rs`) fails when a dispatched method has no params or
result schema, when a streaming method has no progress schema, and when a schema file exists for a
method that is not dispatched.

Every schema is open: additional properties are allowed, so adding an optional field is not a
breaking change. A request key a params schema does not list is not read by the method; lcg reports it
in the result's `warnings` (or rejects the call under `"_strict": true`). Every result schema carries
that optional `warnings` array. Formats the schemas document: `source_description` is
`<source_file>:<chunk_id>` for chunk writes, and each timestamp field says whether it is zone-less
(`YYYY-MM-DD HH:MM:SS`, UTC) or RFC 3339 with an offset.

The schemas do not describe JSON-RPC error objects or the MCP envelope. See
[IPC & MCP Reference](../docs/ipc-mcp-reference.md#response-contract-json-schemas-issues-852-and-937)
for how to fetch and use them, [ADR-0852](../docs/adr/0852-published-response-json-schemas.md) for the
result-schema design and [ADR-0937](../docs/adr/0937-publish-params-and-result-schemas-for-every-method.md)
for the rest.
