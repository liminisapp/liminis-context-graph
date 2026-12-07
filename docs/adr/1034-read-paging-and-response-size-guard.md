# ADR-1034: Read Paging and a Reply-Size Guard

**Status**: Accepted
**Date**: 2026-12-05
**Issue**: #1034 (implements the community request #1023 and absorbs #691)
**Extends**: [ADR-0667](0667-read-path-paging-cursor-and-status-label.md) (the cursor),
[ADR-0293](0293-request-line-limit-and-chunk-cap.md) (the byte-limit variable model),
[ADR-1033](1033-lean-edge-and-entity-reads.md) (the reply-size reduction this makes bounded)

## Context

Only `knowledge_get_episodes` and `knowledge_list_entities` could be paged. Every other read that
returns edges or entities emitted its whole result as one JSON-RPC line (about 20 MB for 15.3k edges
in #691, tens of megabytes for a hub's neighbors in #1023), and neither side got an error: a host's
line buffer or tool-result limit failed far from the cause. The only size guard protected the
server from large *requests* (`request_too_large`, `-32005`).

ADR-1033 removed most of the bytes. This decision makes whatever remains bounded and gives hosts a
way to walk a group or a hub in pages.

## Decision

### 1. A reply ceiling

`LCG_RESPONSE_MAX_BYTES`: the largest serialized reply of any read-only method, measured on the
whole JSON-RPC line (envelope and `warnings` included). Same grammar and strict startup validation
as `LCG_REQUEST_MAX_BYTES`; **default 16 MiB**, minimum 4 KiB (so the envelope reserve stays small
beside it and a page can carry at least a tiny item), maximum 2 GiB.

**Why 16 MiB.** It matches `LCG_REQUEST_MAX_BYTES` for symmetry, and a reply that size is already
past what most hosts' line buffers and tool-result limits take. It is a safety net, not a tuning
knob: a caller that wants smaller replies pages with `num_results` or projects with `fields`, and an
operator whose host is stricter lowers the variable. No row ceiling: the page size (`num_results`,
at most `max_page_size` = 10,000) is the row bound, and `knowledge_capabilities` reports
`row_ceiling: null`.

### 2. Two layers, one funnel

- **Handlers budget their own pages** (`read_guard::fit_prefix` / `fit_count`). A pageable read
  measures items with an early-aborting counting writer and keeps the longest prefix that fits under
  the ceiling minus an envelope reserve, then mints the cursor for the cut and sets `truncated:
  true`. If the first item alone does not fit it fails with `response_too_large`, never an empty page
  that cannot advance. Replies whose size is not a sum over items (a neighbors page whose nodes depend
  on its edges, a walk with hop headers) binary-search the item count.
- **A backstop in `dispatch_inner`** serializes the finished response into the same counting writer
  and fails a read-only method over the ceiling with `response_too_large`. It applies only to methods
  that `write_policy::CLASSIFICATION` marks `ReadOnly`: failing a write after it committed would
  misreport it. Socket, named pipe, standalone MCP and attached MCP all dispatch through (or proxy
  to) that funnel.
- **MCP.** `rmcp` repeats the structured result as a text copy, so the wire size of a tool result is
  about 2-3x the payload. The standalone backend lowers the effective ceiling by `MCP_WIRE_FACTOR` =
  3 for its handlers (a task-local divisor, pinned by a test), so pageable reads are cut before the
  wire check; `ipc_response_to_call_tool_result` is the backstop for reads that cannot be paged and
  for attached mode, where the factor is unknown and a reply between a third and the whole ceiling
  fails with `response_too_large`.

**Error.** JSON-RPC `-32007`, `error.data = {reason: "response_too_large", limit_bytes,
actual_bytes, setting: "LCG_RESPONSE_MAX_BYTES", method}`. Unlike `request_too_large` it keeps the
request `id`, since the request was parsed.

Assignment of every read-only method: **pageable, truncate with a cursor**: the seven new reads plus
`knowledge_get_episodes` and `knowledge_list_entities`; **not pageable, fail**: `knowledge_lint`,
`knowledge_search_passages`, `knowledge_get_edges_by_uuids`, `knowledge_get_entities_by_source`,
`knowledge_resolve_entity`, `knowledge_get_correction_changes`, `knowledge_get_affected_work`,
`knowledge_validate_corrections`, `knowledge_preview_chunks`, `knowledge_get_ontology` and the
status-like reads. A test enumerates `CLASSIFICATION` so a new read cannot ship unassigned.

### 3. Cursor protocol for the seven reads

The ADR-0667 cursor (hex JSON `{v, t, shape, pos}`) is extended, not changed: the existing
`shape_hash` and the `episodes` / `entities` / `lint` hashes are byte-identical (a pinned test).
A generic `shape_of(tag, canonical params)` hashes the membership- and order-affecting params
(group scope, filters, query, hops, `origins`, and `as_of` / `believed_only` when given); `fields`,
`include`, `mentions_limit` and `num_results` are excluded. New tags: `relationships`,
`edges_by_group`, `nodes_by_group`, `neighbors`, `walk`, `find_entities`, `find_relationships`.

- **Emission.** `next_cursor` appears when the request carries `cursor` (an empty string counts) or
  when the guard cuts (`fields` alone does not page the seven new reads, so their #1033 `fields`
  replies stay byte-identical; `get_episodes` / `list_entities` keep ADR-0667's `cursor`, `fields`
  or `name_prefix` rule); `truncated: true` only on a guard cut. A plain call under the
  ceiling is byte-identical to before (SC-007).
- **Errors.** A bad cursor is `-32602` with `reason: "invalid_cursor"` (new `Error::InvalidCursor`);
  other bad arguments on these reads are `-32602` / `"invalid_params"` (`Error::InvalidArgument`).
  `get_episodes` and `list_entities` **stay on `-32000`**: changing an observable code that hosts may
  match is out of scope, and the inconsistency is recorded here rather than hidden.
- **Page size.** `num_results`, `<= 0` invalid, clamped to 10,000 in paged mode only (an unpaged call
  is never clamped, for byte-identity).

### 4. Per read

- **Keyset reads** (`list_relationships`, `get_edges_by_group`, `get_nodes_by_group`): position
  `(created_at µs | NULL, uuid)`, ascending, NULL `created_at` last; the keyset and `LIMIT limit+1`
  are pushed into Cypher so a page never loads the result set. The bind parameter is named
  `created_at` so it is coerced to a typed `Timestamp`, and the cursor carries microseconds because
  the rendered string is second-precision.
- **Order versus byte-identity.** Unpaged `list_relationships` keeps `uuid DESC` and unpaged
  neighbors keep out-then-in; a guard cut of such a call mints a cursor in the legacy order (a `uuid`
  keyset, as `list_entities` has). A cut unpaged `list_relationships` also records, in the
  position, the `uuid` of the last row its `num_results` selected (`e`, inclusive), and a
  continuation drops rows past it, so following the cursor to `null` yields exactly the rest of
  that original selection and not the whole remaining graph. Paged mode uses `created_at, uuid`. Ascending was chosen so that
  rows appended to a growing graph land at the tail of a walk. `get_*_by_group` had no defined order,
  so it moves to `created_at, uuid` unconditionally (called out in the changelog).
- **Neighbors:** each direction is keyset-limited to one page and merged in Rust; a page carries its
  edges and the nodes they reach (a node reached on several pages repeats; callers dedupe by uuid).
- **Ranked searches and the walk are snapshot cursors.** The first page ranks once (a fixed pool of
  500 in paged mode, instead of the legacy `3 x num_results`) and encodes the ranked uuids
  (`(hop, uuid)` pairs for the walk) in the cursor, hex-encoded (about 90 bytes per walk edge and over 200 per ranked hit) and at most
  5000 entries. A cursor may take at most half the ceiling: a paged ranked read carries as many of the
  top hits as fit in a quarter of it, so a small ceiling shortens the ranked set instead of failing the
  read; a paged walk, or a cut unpaged walk or neighbors read, whose cursor would pass half the
  ceiling fails with `response_too_large` naming the cursor size. Later pages
  fetch rows by uuid and do not re-rank or re-embed. The `origins` and belief post-filters run on each
  page's window against the current graph, not on the snapshot. Rejected alternatives: a `(score, uuid)` bound re-rank drifts with concurrent writes, the
  pool size and a non-deterministic embedder; a server-side snapshot cache adds state to a stateless
  read path. A row deleted between pages drops out and the cursor still advances. Every walk page
  carries the envelope (`start_entities`, `fallbacks`, `completion_hop_ran`, `dead_end_at`); only
  `hops` (that page's edges with their hop numbers) and `facts_text` (rebuilt per page) differ.
- **Belief and `origins` post-filters** run over the fetched page, so a page may hold fewer than
  `num_results` items while the cursor still advances.
- **Filters on `list_relationships`** (absorbing #691): `relation_types`, `source_uuid`,
  `target_uuid`, `endpoint_uuid` (either side), `source_kind`, `target_kind` (the `KIND_PRED` shape on
  the endpoint nodes), `valid_at` (point in time: valid-from at or before it, not invalid by it) and
  `invalid_at` (invalidated at or before it); all enter the shape hash.

### 5. Capabilities

`knowledge_capabilities` gains `limits` (`response_max_bytes`, `response_max_bytes_setting`,
`row_ceiling: null`, `max_page_size`, `default_page_size` per read) and the feature string
`read_paging`.

## Consequences

- A host can walk a group or a hub in bounded pages and discover the limits; no reply from any read
  exceeds the ceiling (socket or MCP).
- **Behavioural change for existing callers:** a reply over the ceiling is truncated (pageable) or
  refused (otherwise) where it used to be emitted whole; `get_*_by_group` has a defined order. Both are
  in the changelog.
- FR-009 holds on well-formed graphs: a `RelatesToNode_` whose endpoint entity is gone is counted by
  `relationship_count` but not listed (the read matches both endpoints). `OPTIONAL MATCH` was not
  introduced to cover it.
- The guard costs one extra bounded serialization per read-only reply, aborting at the ceiling.
- Reads only: no storage, WAL or migration change.
