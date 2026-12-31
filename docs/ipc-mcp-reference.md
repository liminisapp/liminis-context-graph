---
layout: default
title: IPC & MCP Reference
---

# IPC & MCP Reference

`liminis-context-graph` serves the same graph over **three transport surfaces**, all routed
through the same core dispatch in
[`crates/core/src/handlers.rs`](https://github.com/liminisapp/liminis-context-graph/blob/main/crates/core/src/handlers.rs) —
no graph logic is duplicated between them:

- **JSON-RPC 2.0 over a local socket** (default). Newline-delimited requests/responses over `.lcg/service.sock` — a Unix domain socket on macOS/Linux, a named pipe on Windows (see [Windows: named pipe](#windows-named-pipe)).
- **The same JSON-RPC over an opt-in loopback TCP listener** (`--listen-tcp`, macOS and Linux), beside the socket, for clients that cannot open it — chiefly sandboxed macOS apps. Every TCP connection must first authenticate with a token (see [Loopback TCP](#loopback-tcp-issue-1042)).
- **[Model Context Protocol](https://modelcontextprotocol.io) over stdin/stdout** (`--mcp-stdio`). Any MCP client — Claude Code, Claude Desktop, other agents — can query and mutate the graph directly.

### Windows: named pipe

On Windows the service serves the identical protocol over a named pipe, because `AF_UNIX` is not
usable from Rust's tokio, Node or CPython there (issue #581). `LCG_SOCKET_PATH` keeps its meaning —
it still names the workspace's endpoint — and maps to a pipe:

- **Discovery.** At bind the service writes the pipe name to `.lcg/service.endpoint` (the socket
  path with its extension replaced). Clients should read that file.
- **Name.** `\\.\pipe\lcg-<16 hex digits>`: FNV-1a 64-bit over the UTF-8 bytes of the absolute
  socket path, lower-cased, with `/` replaced by `\`. Stable per workspace, so a client that cannot
  read the file can compute it. A `LCG_SOCKET_PATH` (or `--connect`) that is already a
  `\\.\pipe\…` name is used as-is.
- **Access.** Only the user the service runs as (and SYSTEM) can connect; remote clients are
  refused, and a second process cannot bind the same pipe name.
- **Signals.** Closing the console, logoff/shutdown, Ctrl+Break and Ctrl+C all trigger the same
  graceful shutdown SIGTERM/SIGINT do on Unix.

A pipe opens like a file, so a client needs no socket library:

```python
import json
endpoint = open(".lcg/service.endpoint").read().strip()      # \\.\pipe\lcg-…
with open(endpoint, "r+b", buffering=0) as pipe:
    pipe.write((json.dumps({"jsonrpc": "2.0", "id": 1, "method": "health_check", "params": {}}) + "\n").encode())
    print(json.loads(pipe.readline()))
```

In Node, `net.createConnection(endpoint)` accepts the pipe name directly.

### Loopback TCP (issue #1042)

The macOS App Sandbox refuses `connect()` to a Unix socket outside the app's container, and no
entitlement lifts that, so a sandboxed app (and any helper it spawns) cannot reach the socket. For
those clients the service can also serve the identical newline-delimited JSON-RPC on a **loopback
TCP port**, beside the socket, with a token in place of the socket's filesystem permission check
([ADR-1042](adr/1042-opt-in-loopback-tcp-listener-token-auth.md)). It is **off by default**; with it
off nothing is bound and no file is created.

- **Enable it** with `--listen-tcp <ip>:<port>` or `LCG_LISTEN_TCP` (the flag wins). Only a
  loopback IP literal is accepted — any address in `127.0.0.0/8`, or `[::1]`; port `0` picks a free
  port. A wildcard (`0.0.0.0`, `[::]`), any other address, an IPv4-mapped address
  (`[::ffff:127.0.0.1]`), a hostname (`localhost` is not resolved), a missing port or an empty value
  fails startup naming the setting, before anything is bound. So does a port already in use. Not
  available on Windows (startup error) or with `--mcp-stdio` (CLI error). See
  [Configuration](configuration.md#cli-flags).
- **Readiness** is the socket's: the listener is bound before the database opens, so
  `health_check` and the recovery methods are reachable over TCP while the service is degraded.
- **Token file.** At start the service reads the token from `.lcg/service.token` (beside the
  socket; set another path with `--tcp-token-file` / `LCG_TCP_TOKEN_FILE`), or creates the file
  with mode `0600` and 32 random bytes as 64 hex characters if it is absent. A file that is a
  symlink, not a regular file, owned by another user, readable or writable by group or others,
  empty or malformed is **refused at startup** (never tightened); the error names the file and,
  for a loose mode, the mode and `chmod 600`. A token is 32–256 characters from
  `A–Z a–z 0–9 . _ ~ + / = -`; trailing whitespace (a newline) is ignored.
- **Endpoint file.** Once bound, the service writes `.lcg/service.tcp.json` (the socket path with
  its extension replaced by `tcp.json`) — never the token:

  ```json
  {"transport": "tcp", "address": "127.0.0.1", "port": 54321,
   "token_file": "/Users/me/.lcg/service.token", "pid": 4242, "version": "0.24.2"}
  ```

  `token_file` is absolute. The file is removed on a graceful shutdown (and kept if a newer
  instance has rewritten it); a crash can leave it stale, so treat it as a hint: a stale port gives
  connection-refused, or, if another process now owns it, a peer that cannot prove it holds the
  token. That peer learns nothing about the token from the handshake below, and cannot complete
  it: a client that checks the server's proof sends it no request. Because both proofs cover the
  port, this holds even if the peer relays the handshake to the real service on its new port; the
  service refuses a proof made for the old port with `auth_failed`. Still, re-read the endpoint
  file before every dial rather than reusing an old port (see
  [the threat model](operations.md#loopback-tcp-listener-threat-model)). It is unrelated to
  Windows' `.lcg/service.endpoint`, which holds a pipe name. While one instance is live (its pid
  is running and its port answers), a second instance with the same socket path refuses to start,
  whatever port it asks for. So the file, and the socket beside it, are never taken over. The
  "port answers" check is a real connection that closes without authenticating, so each refused
  second start shows up once in the live instance's refusal log (usually as `closed_before_auth`).

**Authenticating (mutual challenge-response).** The token never crosses the connection. Each side
proves it holds the token with HMAC-SHA256 over the service's port and two fresh nonces, so a
client can tell the real service from a process that took over its port (even one relaying to
the service on another port), and a captured proof is useless on a later connection.

1. **Greeting.** On accept, the server sends a notification carrying a fresh random 32-byte nonce:

   ```json
   {"jsonrpc": "2.0", "method": "auth_challenge", "params": {"server_nonce": "<64 hex chars>"}}
   ```

2. **Client proof.** The client's **first line** must be `auth`, carrying its own fresh random
   32-byte nonce and its proof:

   ```json
   {"jsonrpc": "2.0", "id": 1, "method": "auth",
    "params": {"client_nonce": "<64 hex chars>", "proof": "<64 hex chars>"}}
   ```

   `proof = HMAC-SHA256(key = token, msg = "lcg-tcp-client" || port || server_nonce || client_nonce)`.

3. **Server proof.** The server checks the proof in constant time, then replies:

   ```json
   {"jsonrpc": "2.0", "id": 1, "result": {"authenticated": true, "server_proof": "<64 hex chars>"}}
   ```

   `server_proof = HMAC-SHA256(key = token, msg = "lcg-tcp-server" || port || client_nonce || server_nonce)`.

   `port` is the service's TCP port as 2 bytes, big-endian (port 44100 is `ac 44`). The client
   uses **the port it dialled**; the server uses **its own bound port**, never the client's. A
   proof made for any other port is refused with `auth_failed`.

4. **Client check.** The client checks `server_proof` in constant time **before sending any
   request**. If the greeting is missing or malformed, or `server_proof` is missing or wrong, the
   client closes the connection: the peer is not the lcg service holding this token.

How the values are encoded:
- **Key:** the token's UTF-8 bytes, as read from the token file with trailing whitespace removed.
- **Nonces:** the raw 32 bytes of each, not their hex, are concatenated after the ASCII label.
- **Proofs and nonces on the wire:** lower-case hex; the server also accepts upper case.

Both labels are 14 bytes and both nonces exactly 32, so the message is unambiguous. The labels
differ, so neither side's proof can be reflected back as the other's.

From then on the connection is exactly a socket connection: every method, streaming,
cancel-on-disconnect, deadlines and the request-line limit, and every service-wide policy
(`--writable-groups` and its cypher refusal). Anything else on the first line is refused, the reply
(where one can be written) is followed by closing the connection, and no method runs:

| First line | Code | `error.data.reason` | Reply |
|---|---|---|---|
| Any other method, invalid JSON, a non-JSON line such as `GET / HTTP/1.1`, a JSON value that is not an object, or a line over 4096 bytes | `-32008` | `auth_required` | written, with the request's `id` if it is a string or number, else `null` |
| `method: "auth"` whose `params.proof` is wrong, or whose `params.client_nonce` or `params.proof` is missing or not 64 hex characters. This includes the plain `{"token": …}` form, which is not accepted | `-32009` | `auth_failed` | written, with the request's `id`; no `server_proof` |
| Not valid UTF-8 | — | `auth_required` (logged) | none; closed |
| No complete line within 10 s of accept | — | `auth_timeout` (logged) | none; closed |

The messages are fixed strings: nothing from the client's line is echoed but its `id`. Each
refusal is logged as `tcp connection from <peer> refused: <reason>` (also `closed_before_auth`, for
a client that disconnects without sending a line), never with the token. These lines are
rate-limited to 10 per 10 s; beyond that, refusals are counted by reason and reported in one
summary line at the first refusal of a later window (counts are not flushed otherwise, so a
flood followed by silence is logged only up to the limit). A request sent in the same
write as the `auth` line is kept and served after it, but a client that does this has sent the
request before checking `server_proof`, so a well-behaved client waits for the reply first. A
request sent behind a refused line is never run.

**Pre-auth bounds.** The greeting write and the client's first line share one **10 s** bound from
accept, so a peer that never reads cannot hold the connection open by stalling the greeting. The
first line may be at most **4096 bytes** (far below `LCG_REQUEST_MAX_BYTES`). At most **64**
connections may be awaiting authentication at once; a connection beyond that is closed at accept
and logged as `auth_backlog`. These are constants, not settings. Once authenticated there is no
idle timeout, as on the socket.

**`auth` is a no-op elsewhere.** A second `auth` on an authenticated connection, and `auth` on the
socket or named pipe, answers `{"authenticated": true}` without looking at its params. There is no
greeting and no `server_proof` there, so a connection can never de-authenticate. The socket never
requires it: its filesystem permissions already authenticate the server. `auth` and the greeting
are handled by the connection layer, not the dispatcher, so neither is listed in
`knowledge_capabilities.methods`; detect the listener with the `tcp_listener` feature.

**No scopes, no TLS.** An authenticated TCP connection has the socket's full method surface (the
socket has no scopes either); for read-only access go through an MCP helper with `--scope=read`
(attached mode reaches TCP too: `--connect tcp://…`, see [Flags](#flags)). Traffic never leaves
loopback and the token never crosses the connection, so there is no TLS. Requests after the
handshake are not encrypted or MAC'd: the handshake authenticates the peer, not each message. The
threat model and token rotation are in [Operations](operations.md#loopback-tcp-listener-threat-model).

```python
import hashlib, hmac, json, secrets, socket

ep = json.load(open(".lcg/service.tcp.json"))
key = open(ep["token_file"]).read().rstrip().encode()

port = ep["port"].to_bytes(2, "big")  # the port dialled, bound into both proofs

def mac(label, a, b):
    return hmac.new(key, label + port + a + b, hashlib.sha256).digest()

with socket.create_connection((ep["address"], ep["port"])) as s:
    f = s.makefile("rw")
    greeting = json.loads(f.readline())
    assert greeting["method"] == "auth_challenge"
    server_nonce = bytes.fromhex(greeting["params"]["server_nonce"])
    client_nonce = secrets.token_bytes(32)
    proof = mac(b"lcg-tcp-client", server_nonce, client_nonce)
    f.write(json.dumps({"jsonrpc": "2.0", "id": 1, "method": "auth", "params": {
        "client_nonce": client_nonce.hex(), "proof": proof.hex()}}) + "\n")
    f.flush()
    reply = json.loads(f.readline())
    if "error" in reply:  # -32009 auth_failed: wrong token
        raise PermissionError(reply["error"]["message"])
    expected = mac(b"lcg-tcp-server", client_nonce, server_nonce)
    if not hmac.compare_digest(bytes.fromhex(reply["result"].get("server_proof", "")), expected):
        raise ConnectionError("endpoint is not the lcg service holding this token")
    f.write(json.dumps({"jsonrpc": "2.0", "id": 2, "method": "health_check", "params": {}}) + "\n")
    f.flush()
    print(json.loads(f.readline()))
```

### Connections, concurrency and timeouts (issue #861)

**One request at a time per connection.** The service handles the requests on a single connection
strictly in order: it reads one line, runs it to completion, writes the response, then reads the
next. Pipelined requests wait unserved until the current one finishes (while a
`knowledge_process_chunk` or `knowledge_process_document` is running, the service watches the socket
and holds up to 8 pipelined lines in memory; it stops reading beyond that). So a `knowledge_find_entities` sent on the same
connection as a slow `knowledge_process_chunk` **waits behind the ingest**; a read is only fast on
a connection that is not busy ingesting. Connections do not block one another (reads never take the
write lock, and each connection has its own task), so:

- **Open several connections** to run ingest in parallel, or to keep reads responsive while an
  ingest is running: one connection per concurrent request, or a small pool. Requests that write
  still serialise on the per-group write lock inside the service; parallelism pays off in the
  embed/extract phase, which is the slow one.
- Correlate by connection, not by id: `_progress_token` frames (below) do not echo the token, which
  is safe because a connection never has two requests in flight.
- **Pipelining on one connection was considered and declined** (issue #914,
  [ADR-0914](adr/0914-declined-pipelining-on-one-connection.md)): the service will not run several
  requests on one connection and answer them out of order, so "open one connection per concurrent
  request" stays the rule. Bound a slow ingest with `deadline_ms` and retry it safely instead
  (below).

**Disconnect cancels an in-flight ingest (feature `cancel_on_disconnect`).** While a
`knowledge_process_chunk` or `knowledge_process_document` request is running, the service watches
its connection. If the client disconnects (the socket closes, errors, or a progress write fails),
the request is cancelled at its next cancellation point **before commit** and the service logs
`client disconnected; cancelling in-flight <method> (cause=client_disconnect)`. A cancelled
`knowledge_process_chunk` writes no episode, entity, edge or WAL record; a cancelled
`knowledge_process_document` leaves the units it had already extracted as pending rows, never
believed and not reused by a retry (see below). Either
way the request releases its locks and leaves the service healthy.
**Once the commit has started it finishes**, whether or not the client is still there: the commit
is never interrupted. This applies to streaming (`_progress_token`) and plain requests alike, and
to requests queued behind another on the same connection (they do not start). Other methods are
not cancelled on disconnect and run to completion as before.

- An in-flight LLM call is abandoned at the next cancellation point, not aborted instantly; a
  provider may still bill for a request it had already received.
- `knowledge_process_document` commits per extraction unit's episode as it goes; units that were
  already written stay written, and the revision itself is only committed in its final step, so a
  cancelled document ingest retires nothing. Resubmit the document to finish it.
- **A half-close is supported.** A client that sends its request and then half-closes its write
  side (`shutdown(SHUT_WR)`, `socat`, `nc -N`, `printf '{...}\n' | nc -U ...`) can still receive,
  so its `process_chunk` / `process_document` request runs to completion and is answered, and
  the connection then closes. The service cancels only when the peer has *fully* closed (it can
  no longer receive: Python's `socket.close()` after a timeout is the case this exists for), and
  it keeps checking while the request runs, so a client that half-closes and later closes fully
  is cancelled then. On a Windows named pipe there is no half-close: EOF means the client closed.
  **Over loopback TCP there is no half-close either**: TCP cannot tell `close()` from
  `shutdown(SHUT_WR)` without writing, so read EOF on a TCP connection cancels the in-flight
  request. A TCP client must keep its write side open until it has read the response
  ([ADR-1042](adr/1042-opt-in-loopback-tcp-listener-token-auth.md)).
  A socket read error while the request runs is treated as a disconnect. (A pipelined line that
  is not valid UTF-8 is not: the in-flight request finishes and is answered, then the connection
  closes.)
- **Keep reading while a request runs.** Progress and heartbeat frames are written while the
  request executes, and a frame that cannot be written within 5 s (a client that has stopped
  reading and let its socket buffer fill) is treated as a disconnect, so the request is cancelled
  before commit. A commit that has already started still finishes.

**Choosing a timeout and retrying.** Ingest latency is dominated by the embedder and the LLM, so
set the client timeout to the slowest chunk you expect (or stream with `_progress_token` and treat
silence between frames as the timeout). Prefer passing the same budget as **`deadline_ms`** (feature
`process_deadline`; see [Deadline](#deadline-deadline_ms-issue-914)): the service then abandons the
request before commit and answers with a structured `deadline_exceeded` error instead of leaving you
to infer what happened from a dropped connection. Retrying the same chunk while the first attempt is
still running is cheap: an identical request **joins** the one in flight rather than extracting again
(feature `chunk_join_inflight`; see [Joining a duplicate in-flight request](#joining-a-duplicate-in-flight-request-issue-914)).
If you time out on the client side instead, close the connection and retry on a new one:

- If the timeout fired during embed or extract, the disconnect cancelled the original, so the retry
  extracts the chunk **once**, not twice.
- If it fired during commit, the original finishes anyway and **may have succeeded**. "During
  commit" starts when the `commit` frame is sent (the group write lock is held). A request that is
  still waiting for the lock behind another writer has not committed and is cancelled like one in
  embed or extract. The retry is
  still safe: an identical resubmission is a no-op (`unchanged_noop`, issue #858) that returns the
  existing episode, and a changed one supersedes it as usual.

## IPC methods (65)

The socket dispatch handles **65 methods**: 64 `knowledge_*` methods plus `health_check`.
`health_check` is the one method not prefixed `knowledge_*`, and it is the reason the IPC
surface (65) and the MCP tool registry (64, below) differ by exactly one — `health_check` is
not exposed as an MCP tool. MCP clients have no health tool; the `ok` / `healthy` /
`ready_for_reads` semantics they would otherwise look for are in the
[Health check contract](#health-check-contract) below
([ADR-0855](adr/0855-health-check-ready-for-reads.md)).

| Category | Methods |
|----------|---------|
| Health | `health_check` |
| Capabilities | `knowledge_capabilities` |
| Status | `knowledge_status`, `knowledge_rebuild_status`, `knowledge_job_status` |
| Ingestion | `knowledge_process_chunk`, `knowledge_process_document`, `knowledge_process_batch`, `knowledge_job_cancel`, `knowledge_add_episode` |
| Document chunking (read-only) | `knowledge_preview_chunks` |
| Direct assertion | `knowledge_assert_entity`, `knowledge_assert_relationship` |
| Search | `knowledge_find_entities`, `knowledge_resolve_entity`, `knowledge_find_relationships`, `knowledge_search_passages`, `knowledge_query_cypher` |
| Typed walk (read-only) | `knowledge_get_ontology`, `knowledge_walk` |
| Graph reads | `knowledge_get_episodes`, `knowledge_get_nodes_by_group`, `knowledge_get_edges_by_group`, `knowledge_get_edges_by_uuids`, `knowledge_list_entities`, `knowledge_list_relationships`, `knowledge_get_entity_neighbors`, `knowledge_entity_context`, `knowledge_get_entities_by_source` |
| Correction reads | `knowledge_get_correction_changes`, `knowledge_get_affected_work` |
| Notebook health | `knowledge_lint` |
| Deletion | `knowledge_delete_episode`, `knowledge_delete_by_source`, `knowledge_delete_chunk_episode`, `knowledge_delete_by_group`, `knowledge_clear_all` |
| Supersession | `knowledge_mark_chunk_removed`, `knowledge_supersede_document`, `knowledge_retire_document` |
| Episode origin | `knowledge_stamp_origin` |
| Document rename / move | `knowledge_move_document` |
| Curation | `knowledge_merge_entities`, `knowledge_validate_corrections`, `knowledge_apply_corrections`, `knowledge_reprocess_entity_types` |
| Ontology | `knowledge_reload_ontology` |
| Relation typing | `knowledge_canonicalize_relations`, `knowledge_backfill_relation_types` (deprecated), `knowledge_reprocess_relation_types` |
| Semantic search maintenance | `knowledge_backfill_summary_embeddings`, `knowledge_reembed_missing` |
| Cross-group pointers | `knowledge_add_cross_group_edge`, `knowledge_rebind_pointers` |
| WAL administration | `knowledge_dump_wal`, `knowledge_strip_wal_embeddings`, `knowledge_prepare_checkpoint`, `knowledge_wal_mark_create`, `knowledge_wal_mark_list`, `knowledge_wal_mark_delete`, `knowledge_rebuild_from_wal`, `knowledge_build_indices` |
| Recovery / lifecycle | `knowledge_recover`, `knowledge_recover_full`, `knowledge_close` |

For request/response shapes and parameter details, the dispatch `match` arms in
[`handlers.rs`](https://github.com/liminisapp/liminis-context-graph/blob/main/crates/core/src/handlers.rs)
and their handler functions are the source of truth — this page is the method index, not a
copy of each handler's parameter parsing.

`knowledge_status` and `health_check` also carry an additive top-level `providers` object,
`{"embedder": "test" | "real", "extractor": "test" | "real" | "none"}` (#851), so a test can confirm
it is talking to the built-in providers started with `--embedder test` / `--extractor test`
rather than real ones; `"none"` means no extractor is configured. See
[Test Providers](test-providers.md).

`knowledge_status` also carries an additive top-level integer `consolidation_concurrency` (#1012,
[ADR-1012](adr/1012-concurrent-consolidation-of-distinct-entities.md)), in every response shape:
the effective `LCG_CONSOLIDATION_CONCURRENCY` (see [Configuration](configuration.md#environment-variables)),
the most summary consolidations for different entities one unit's resolution step runs at once.
The graph does not depend on it.

`knowledge_status`'s WAL fields — including `wal.hydration_status` (issue #456), which
distinguishes a genuinely empty group from one whose WAL holds unapplied content — are documented
field-by-field in [Operations: `knowledge_status` health fields](operations.md#knowledge_status-health-fields)
rather than here.

**`knowledge_status` episode breakdown (issue #884, [ADR-0884](adr/0884-status-episode-breakdown-opt-in.md)).**
`knowledge_status` accepts an optional boolean `include_episode_breakdown` (default `false`; only a
literal `true` enables it). The feature is advertised as `status_episode_breakdown` by
`knowledge_capabilities`. It is opt-in because it scans every episode, `MENTIONS` edge and edge
while holding the read lock, which blocks writers for its duration; a call without it runs no extra
query and is unchanged. With it, the response gains:

```json
"episode_breakdown": {
  "as_of_us": 1763844000000000,
  "groups": [
    {"group_id": "g1", "live": 10, "superseded": 25, "pending": 0,
     "only_superseded_entities": 4, "only_superseded_edges": 7}
  ]
}
```

- `live` / `superseded` / `pending` partition a group's episodes. Liveness is the belief/search
  predicate (`EpisodeSupersession::live_at`) evaluated at `as_of_us`; `pending` is an uncommitted
  document revision (ADR-0785), never counted as live or superseded. Unattributed episodes are never
  superseded, so they are live. A future-dated supersession counts as live until its instant.
- `only_superseded_entities`: entities with at least one `MENTIONS` from a superseded episode and
  none from a live one (pending mentions are neutral). `only_superseded_edges`: edges whose belief
  state is `superseded` (every surviving producing episode superseded), counted by producer and not
  by fact text. Each is attributed to the entity's / edge's own `group_id` and counted once.
- Every field is present even at `0`; groups are sorted by `group_id`; the superseded : live ratio
  is `superseded / live`, computed by the client.
- When the database is not open, not queryable or the scan fails, `episode_breakdown` is `null` and
  `episode_breakdown_unavailable` is a reason string; the rest of the status response is unaffected.
- A workspace rebuilt from `knowledge_dump_wal` has no native `MENTIONS` (ADR-0828 finding F1), so
  `only_superseded_entities` reads `0` there.

The ten long-running methods above (the three ingestion methods `knowledge_process_chunk`,
`knowledge_process_document` and `knowledge_process_batch`, plus the seven WAL-rebuild,
reclassification and re-embedding operations listed under [Response contract](#response-contract-json-schemas-issues-852-and-937))
accept a `_progress_token` and stream `{"type":"progress",...}` frames before the terminal
result — see [Progress notifications](#progress-notifications) below.

### Readiness

A successful connection to `.lcg/service.sock` is **not** evidence the service is ready. The
socket is bound before the database opens — deliberately, so `health_check` and recovery IPC stay
reachable during degraded-mode recovery ([ADR-0009](adr/0009-degraded-mode-startup-recovery.md))
— and issue #378's WAL-root migration also runs in that same pre-open window, after the bind.
(Legacy `.graphiti/`→`.lcg/` workspace migration runs earlier still, before the socket is even
bound.) The process's own accept loop only starts once startup work has fully resolved, so a
request sent immediately after `connect()` queues in the kernel rather than racing the migration
with stale state — the real risk is a client that treats `connect()` succeeding as readiness by
itself and acts on that assumption (e.g. inspecting on-disk state) without waiting for a
`health_check` round-trip.

The correct readiness signal is a `health_check` round-trip reporting `"healthy"`:
`handle_health_check` only returns `healthy` once `Db::open()` has succeeded, which is after
migration has completed. Poll `health_check` until it reports `healthy` (or `knowledge_status`
until `connected` and `queryable` are both `true` and `initializing` is `false` —
`knowledge_status` has no `healthy` field of its own) before sending real work; see
[Operations: Self-healing and degraded mode](operations.md#self-healing-and-degraded-mode)
for the full rationale. A `degraded` response after startup has otherwise settled is a legitimate
outcome (e.g. unrecovered corruption) — not something to retry indefinitely.

A `busy` response (see [Health check contract](#health-check-contract)) is **not** a *write*
readiness signal: it means the service is alive but a write is holding or waiting for the write
lock — most importantly a long `knowledge_rebuild_from_wal`. Pollers that need to send writes keep
waiting on `busy` (gate on `result.healthy == true`) and must not treat it as failure. A client that
only reads gates on `result.ready_for_reads == true` instead, which stays `true` while `busy`.

### Capabilities

`knowledge_capabilities` (read scope; IPC and MCP; [ADR-0854](adr/0854-knowledge-capabilities-protocol-version-and-feature-registry.md), #854)
lets a client ask the running service what it is and what it supports. It takes no parameters
(an unknown one adds a `warnings` entry, as on every method; see
[Unknown params](#unknown-params-warnings-and-_strict)), reads no database and takes no lock, so it answers in degraded mode,
during a rebuild and under any `--writable-groups` policy.

```json
{"server_version": "0.24.2", "protocol_version": 1,
 "features": ["belief_aware_passages", "cancel_on_disconnect", "chunk_join_inflight",
              "chunk_progress", "chunk_supersede", "delete_orphan_prune", "detached_batch",
              "document_max_bytes_env", "document_resume_partial", "edge_provenance_descriptions",
              "embedding_profiles",
              "entity_aliases", "entity_context", "entity_provenance", "episode_source_fields", "exact_source_match",
              "group_statement_collapse", "hybrid_passage_search", "implicit_default_group_warning", "lean_reads", "lint",
              "literal_object_edges", "literal_object_repoint", "move_document", "ontology_edge_direction", "ontology_hash",
              "ordered_ingest", "origin", "passage_expansion", "passage_legs", "passage_query_variants",
              "passage_rerank", "passages_exclude_superseded", "process_deadline", "process_document", "read_paging", "ready_for_reads",
              "reprocess_partial_failure", "request_size_limits", "retire_document", "search_min_score_env",
              "short_name_resolution", "short_name_resolution_document", "status_episode_breakdown", "strict_params",
              "tcp_listener", "test_providers", "unchanged_noop",
              "unknown_method_degraded", "unknown_params_warnings", "walk", "walk_provenance",
              "writable_groups", "zero_vector_record"],
 "methods": ["health_check", "knowledge_add_episode", "…"],
 "limits": {"response_max_bytes": 16777216, "response_max_bytes_setting": "LCG_RESPONSE_MAX_BYTES",
            "row_ceiling": null, "max_page_size": 10000,
            "default_page_size": {"knowledge_list_relationships": 1000, "knowledge_get_entity_neighbors": 50, "…": 0}}}
```

| Field | Meaning |
|---|---|
| `server_version` | The crate version, exactly as `--version` and MCP `initialize` report it (no `v` prefix; pre-release suffixes kept). |
| `protocol_version` | Integer, `1` today. Bumped **only** on a breaking change to the socket protocol (a removed or renamed method, a changed default scope or response semantics). A new method, field or feature does not bump it. Compare it for compatibility; do not infer features from it. |
| `features` | Sorted, duplicate-free `lower_snake_case` strings, one per capability. Append-only: a string is never renamed or removed once shipped. Test for the one you need; **ignore strings you do not recognise**. |
| `limits` | The read limits in force (feature `read_paging`). `response_max_bytes` is the byte ceiling on any read reply (`LCG_RESPONSE_MAX_BYTES`, default 16 MiB; named in `response_max_bytes_setting`). `row_ceiling` is always `null`: the page size is the row bound. `max_page_size` is the largest `num_results` a paged call accepts (a larger value is clamped), and `default_page_size` gives the default `num_results` of each read that takes it as its page size and clamps it (the seven #1034 reads); `knowledge_get_episodes` (`last_n`) and `knowledge_list_entities` size their pages with their own parameters, are not clamped and are not listed. Absent on a server without `read_paging`. |
| `methods` | Sorted, duplicate-free names of every IPC method the dispatcher accepts, including `health_check` and `knowledge_capabilities`. It lists a method even if a particular call would currently be refused (degraded mode, write policy). |

**Old servers.** A server that predates this method answers `knowledge_capabilities` with its
ordinary unknown-method error: JSON-RPC code `-32000` and a message beginning `Method not found:`.
Treat that as "older than the capabilities method" and fall back to your own probing.

#### Feature strings

Every string in `features`, with the issue that introduced it. A string advertises that **this
build supports** the capability; it never reports run-time state (whether a mode is active, what
an operator configured) and does not promise a field is populated on every call. Strings added
by #885 name capabilities that were added in 0.20.0 without one.

| Feature | Introduced | Meaning |
|---|---|---|
| `belief_aware_passages` | #806 ([ADR-0806](adr/0806-belief-aware-passage-ranking-default.md)) | `knowledge_search_passages` accepts `belief_aware` and applies it by default in `vector` and `hybrid` mode: a derived page ranks below the primary note it cites and a superseded passage below its successor. `belief_aware: false` or `LCG_PASSAGE_BELIEF_AWARE=off` restores the previous order. |
| `cancel_on_disconnect` | #861 ([ADR-0861](adr/0861-process-chunk-progress-and-cancel-on-disconnect.md)) | A client disconnect cancels an in-flight `knowledge_process_chunk` or `knowledge_process_document` before commit; a commit that has started finishes. |
| `chunk_join_inflight` | #914 ([ADR-0914](adr/0914-process-deadline-and-inflight-join.md)) | A `knowledge_process_chunk` identical to one already in flight for the same `(group_id, chunk_id)` waits for it instead of extracting again and returns the same result with `joined: true`. A cancelled first request is not inherited: the joined one takes over. |
| `chunk_progress` | #861 ([ADR-0861](adr/0861-process-chunk-progress-and-cancel-on-disconnect.md)) | `knowledge_process_chunk` streams `embed`, `extract` and `commit` progress frames when given a `_progress_token`. |
| `chunk_supersede` | closest known origin: #785 ([ADR-0292](adr/0292-chunk-ingest-never-supersedes-unattributed-episodes.md)); seeded by #854 | Chunk ingest can supersede earlier episodes of the same document. |
| `delete_orphan_prune` | #859 ([ADR-0859](adr/0859-retire-document-and-orphan-reporting.md)) | `knowledge_delete_by_source` and `knowledge_delete_chunk_episode` report `orphaned_entity_uuids`, `orphaned_entity_count`, `pruned_entity_count` and `pruned_edge_count`, and accept `prune_orphans: true`. |
| `detached_batch` | #1039 ([ADR-1039](adr/1039-detached-ingest-jobs.md)) | `knowledge_process_batch` accepts `detach: true`: it validates the whole request, returns `{job_id, total}` at once and runs the batch in the background, so a disconnect does not cancel it. `knowledge_job_status` (read) and `knowledge_job_cancel` (write) read and stop the job; `health_check` and `knowledge_status` report a running ingest job. See [Detached batches](#detached-batches-issue-1039-feature-detached_batch). |
| `document_max_bytes_env` | #862 ([ADR-0862](adr/0862-document-max-bytes-strict-2mib-default.md)) | `knowledge_process_document` accepts documents up to a 2 MiB default that the operator can change with `LCG_DOCUMENT_MAX_BYTES`, validated strictly at startup. The configured value is not exposed. |
| `document_resume_partial` | #998 ([ADR-0998](adr/0998-resume-partial-document-ingest.md)) | A `partial: true` `deadline_exceeded` from `knowledge_process_document` is resumable: resubmitting the same document adopts the units the abandoned attempt already extracted (no extractor call) and the commit reclaims the pending rows it did not adopt. The success result carries `units_adopted` and `units_reclaimed`; the `-32006` `error.data` carries `units_done` and `units_remaining`; the `chunked` progress frame carries `units_adopted`. Nullable `Episodic.extraction_fingerprint` column, no backfill. |
| `edge_provenance_descriptions` | #960 | `knowledge_list_relationships` and `knowledge_get_entity_neighbors` return `episodes` (the producing episodes) and `episode_source_descriptions`, index-aligned with it, on every edge that has one. `episode_uuids` and `source_descriptions` remain endpoint mentions. |
| `embedding_profiles` | #790 ([ADR-0790](adr/0790-embedder-roles-and-instruction-profiles.md)) | Embed calls carry a query or document role, and the operator can choose role prefixes with `LCG_EMBEDDING_PROFILE` (and the prefix overrides). `knowledge_status` reports `embedding_instructions` and `embedding_doc_prefix`. The configured profile is not exposed here. |
| `entity_aliases` | #959 ([ADR-0959](adr/0959-entity-aliases.md)) | Entities carry `aliases` (alternative names). `knowledge_assert_entity` accepts `aliases`; `knowledge_merge_entities` and `same_as` corrections record the merged-away name (a short-name merge records no alias); the exact-match step of entity resolution also matches aliases (same group and kind, case-insensitive). `knowledge_process_chunk` reports `dedup_paths.alias` and `dedup_paths.alias_ambiguous`. Ships as a minor release with a storage migration. |
| `entity_context` | #1041 ([ADR-1041](adr/1041-entity-context-read.md)) | `knowledge_entity_context` returns an entity, its newest live mentioning-episode excerpts, its top facts and their neighbours in one LLM-free read, with per-list `counts`, `truncated` and `next` hints ([details](#one-entity-in-one-call-knowledge_entity_context-issue-1041-feature-entity_context)). Additive; no storage change. |
| `entity_provenance` | #857 ([ADR-0857](adr/0857-find-entities-episode-provenance.md)) | `knowledge_find_entities` can return episode provenance, and `knowledge_get_episodes` can filter by `uuids`. |
| `episode_source_fields` | #853 ([ADR-0853](adr/0853-episode-source-identity-and-exact-source-matching.md)) | Episodes carry stored `source_file` and `chunk_id`. Independent of `exact_source_match`. |
| `exact_source_match` | #853 ([ADR-0853](adr/0853-episode-source-identity-and-exact-source-matching.md)) | `knowledge_delete_by_source` matches the source exactly, with the safe legacy rule for episodes that predate stored source fields. |
| `group_statement_collapse` | #957 ([ADR-0957](adr/0957-group-statement-collapse.md)) | Under an ontology, a pairwise clique of edges between the members of a group (one relation, one fact text, every pair of three or more entities; detection does not look at entity types) extracted from a group statement is dropped when every participant has an edge to the topic or meeting, and stored flagged `group_statement` otherwise. `knowledge_process_chunk` reports `edges_group_collapsed` and `edges_group_flagged`. |
| `hybrid_passage_search` | #789 ([ADR-0789](adr/0789-hybrid-passage-search-rrf-top-rank-bonus.md)) | Passage search offers the hybrid BM25 + vector mode. |
| `implicit_default_group_warning` | #856 | A write that omits `group_id` gets a `warnings` entry; pass an explicit `group_id` to avoid it. |
| `lean_reads` | #1033 ([ADR-1033](adr/1033-lean-edge-and-entity-reads.md)) | Edge reads omit `episode_uuids` / `source_descriptions` unless `include: ["endpoint_mentions"]`; entity reads cap their mention lists (default 20, `mentions_limit` up to 500) and carry `mention_count` / `mentions_truncated`; `fields` projects edge and entity reads; `knowledge_get_episodes` gains `entity_uuid`. |
| `lint` | #755 ([ADR-0755](adr/0755-knowledge-lint-deterministic-health.md)) | `knowledge_lint` deterministic graph-health checks. |
| `literal_object_edges` | #823 ([ADR-0823](adr/0823-literal-object-edges-as-self-loops.md)) | Under an ontology, a literal-valued fact can be stored as a self-loop on its entity marked `literal_object`, and an edge whose value fact names only one endpoint is marked `suspected_misattachment`. `knowledge_walk` returns such self-loops on the last hop of a value walk. |
| `literal_object_repoint` | #950 ([ADR-0950](adr/0950-literal-object-repoint-and-flag.md)) | A literal-object self-loop whose fact names exactly one other entity of the episode is re-pointed at it (`repointed_from_literal`); one naming several is kept and flagged `suspected_misattachment`. Relation types gain `literal_object` and `literal_target`. `knowledge_process_chunk` reports `edges_literal_repointed` and `edges_literal_misattached`; `knowledge_get_ontology` relation entries carry `literal_object` and `literal_target`. |
| `move_document` | #903 ([ADR-0903](adr/0903-move-document-rekey.md)) | `knowledge_move_document` re-keys a document's episodes to a new `doc_id` / source path without re-extraction. |
| `ontology_edge_direction` | #816 ([ADR-0816](adr/0816-ontology-edge-direction-check-and-repair.md)) | Ontology relation types accept `source_type` / `target_type` lists, `inverse_aliases` and `symmetric`; ingest swaps reversed edges or marks `signature_mismatch`, and `knowledge_canonicalize_relations` applies the same rules and reports `swapped_count` and `signature_mismatch_count`. |
| `ontology_hash` | #881 ([ADR-0881](adr/0881-eval-verifies-service-reported-ontology.md)) | `knowledge_get_ontology` returns `ontology_hash`, the semantic hash of the loaded ontology (`"none"` without one). |
| `ordered_ingest` | #1006 ([ADR-1006](adr/1006-ordered-extraction-pipeline.md)) | `knowledge_process_batch` ingests an ordered list of document and chunk items, extracting up to `extraction_concurrency` at once and committing in list order (the N = 1 graph). `knowledge_process_document` accepts `extraction_concurrency` (default `LCG_EXTRACTION_CONCURRENCY`, else 4). Under a replayed cassette `knowledge_status` carries `cassette_misses`. |
| `origin` | #752 ([ADR-0752](adr/0752-episode-origin-and-corroboration.md)) | Episodes record an `origin`, distinguishing primary sources from corroboration. |
| `passage_expansion` | #796 ([ADR-0796](adr/0796-passage-rerank-and-query-expansion.md)) | `knowledge_search_passages` accepts `expand`. Whether the stage runs depends on the operator's expander configuration; each call reports it with `applied`. |
| `passage_legs` | #871 | Hybrid passage results carry `legs` (per-leg evidence). Present on hybrid results only; absent or null in other modes. |
| `passage_query_variants` | #802 ([ADR-0802](adr/0802-caller-supplied-query-variants-weighted-rrf.md)) | `knowledge_search_passages` accepts `queries` (caller-written variants of `query`, fused by weighted RRF), and each passage then carries `matched_queries`. |
| `passage_rerank` | #796 ([ADR-0796](adr/0796-passage-rerank-and-query-expansion.md)) | `knowledge_search_passages` accepts `rerank` and `rerank_candidates`. Whether the stage runs depends on the operator's reranker configuration; each call reports it with `applied`. |
| `passages_exclude_superseded` | #1054 ([ADR-1054](adr/1054-passage-search-excludes-superseded-by-default.md)) | `knowledge_search_passages` leaves out passages whose episode is no longer believed (a revised chunk's old text, a retired or replaced document, an uncommitted document revision) in every mode, and accepts `include_superseded: true` to return them. Every passage carries `belief`; a superseded one also carries `superseded_at`, `superseded_by` and `supersession_reason`. **Default results change.** |
| `process_deadline` | #914 ([ADR-0914](adr/0914-process-deadline-and-inflight-join.md)) | `knowledge_process_chunk` and `knowledge_process_document` accept `deadline_ms`; a request that cannot reach commit in time returns error code `-32006` with `reason: "deadline_exceeded"` and writes nothing, and a deadline that passes once commit has started marks the completed result with `deadline_exceeded: true`. |
| `process_document` | #785 | `knowledge_process_document` document mode. |
| `read_paging` | #1034 ([ADR-1034](adr/1034-read-paging-and-response-size-guard.md)) | Seven reads (`knowledge_list_relationships`, `knowledge_get_edges_by_group`, `knowledge_get_nodes_by_group`, `knowledge_get_entity_neighbors`, `knowledge_walk`, `knowledge_find_relationships`, `knowledge_find_entities`) take a `cursor` and return `next_cursor`; `knowledge_list_relationships` takes filters; and every read reply is held under `LCG_RESPONSE_MAX_BYTES` (a pageable read is cut with `truncated: true`, any other fails with `response_too_large`, `-32007`). `knowledge_capabilities` reports the values in force under `limits`. See [Read paging and the reply-size guard](#read-paging-and-the-reply-size-guard-issue-1034-feature-read_paging). |
| `ready_for_reads` | #809, #855 ([ADR-0855](adr/0855-health-check-ready-for-reads.md)) | `health_check` carries `ready_for_reads`, present in every state. |
| `reprocess_partial_failure` | #936 ([ADR-0936](adr/0936-classify-truncation-recovery.md)) | `knowledge_reprocess_entity_types` and `knowledge_reprocess_relation_types` report `failed_batches` and `failed_count` on every success-shaped response (`0` when nothing failed). `success: true` can therefore mean a **partial** run: classification batches that fail (truncated output, provider error) are left unchanged while the other batches are applied or planned, and `success: false` is returned only when every batch fails. Clients that need a complete run check `failed_count == 0`. |
| `request_size_limits` | #293 ([ADR-0293](adr/0293-request-line-limit-and-chunk-cap.md)) | The socket and named-pipe transport refuses a request line over `LCG_REQUEST_MAX_BYTES` (default 16 MiB) with error `-32005` and a null `id`, and `knowledge_process_chunk` refuses a `chunk_text` over `LCG_CHUNK_TEXT_MAX_BYTES` (default 512 KiB) with `chunk_text_too_large`. The configured values are not exposed. See [Request limits](#request-limits). |
| `retire_document` | #859 ([ADR-0859](adr/0859-retire-document-and-orphan-reporting.md)) | `knowledge_retire_document` supersedes every live episode of a document with reason `document_removed`, deleting nothing. |
| `search_min_score_env` | #812 ([ADR-0812](adr/0812-search-min-score-env-default.md)) | The default passage-search `min_score` floor can be set by the operator with `LCG_SEARCH_MIN_SCORE`. The configured value is not exposed. |
| `short_name_resolution` | #958 ([ADR-0958](adr/0958-short-name-resolution.md)) | An ontology entity type can set `short_name_resolution: true`: within one episode a first-name mention merges into the one same-type entity whose name it is a whole-token prefix of. `knowledge_process_chunk` reports `dedup_paths.short_name` and `dedup_paths.short_name_ambiguous`; `knowledge_get_ontology` entity types carry `short_name_resolution`. |
| `short_name_resolution_document` | #973 ([ADR-0973](adr/0973-document-scoped-short-name-resolution.md)) | The short-name rule also applies across the episodes of one document: with a `doc_id`, a first-name mention resolves to the one same-type entity, mentioned by a live episode of the same document, whose name it is a strict whole-token prefix of (forward references only; no alias is recorded). `knowledge_process_chunk` and `knowledge_process_document` report `dedup_paths.short_name_document`; two or more qualifying full names count in `dedup_paths.short_name_ambiguous` instead. No storage migration. |
| `status_episode_breakdown` | #884 ([ADR-0884](adr/0884-status-episode-breakdown-opt-in.md)) | `knowledge_status` can report a per-group live/superseded episode breakdown. |
| `strict_params` | #937 ([ADR-0937](adr/0937-publish-params-and-result-schemas-for-every-method.md)) | A request carrying `"_strict": true` is rejected with `-32602` (`data.reason: "unknown_params"`) when it has a top-level param the method does not read, before any side effect. `_strict` must be a JSON boolean; any other value is `-32602` with `data.reason: "invalid_strict"`. |
| `tcp_listener` | #1042 ([ADR-1042](adr/1042-opt-in-loopback-tcp-listener-token-auth.md)) | This build supports the opt-in loopback TCP listener (`--listen-tcp`) with token authentication; see [Loopback TCP](#loopback-tcp-issue-1042). Reported whether or not the listener is enabled. Absent on Windows builds, which have no TCP listener. |
| `test_providers` | #851 ([ADR-0851](adr/0851-test-providers-mode.md)) | This build supports the built-in deterministic `--embedder test` / `--extractor test` mode. It does not mean the mode is active; the active providers are visible in `providers`. |
| `unchanged_noop` | #858 ([ADR-0858](adr/0858-unchanged-chunk-resubmission-noop.md)) | Resubmitting an unchanged chunk is a no-op reported with status `unchanged`. |
| `unknown_method_degraded` | #937 ([ADR-0937](adr/0937-publish-params-and-result-schemas-for-every-method.md)) | A method lcg does not have answers `Method not found: <name>` (`-32000`) in degraded mode as well; the method-existence check runs before the degraded guard. Before, such a call answered `DbUnavailable` (`-32001`). Existing methods keep their degraded behaviour. |
| `unknown_params_warnings` | #937 ([ADR-0937](adr/0937-publish-params-and-result-schemas-for-every-method.md)) | A request carrying a top-level param the method does not read still runs as before, and the result gains a `warnings` array naming each such param. A request with only known params gets no `warnings` key from this. |
| `walk` | #820 ([ADR-0820](adr/0820-caller-plans-walk-no-lcg-llm.md)) | `knowledge_walk` follows typed relations from an entity. |
| `walk_provenance` | #860 | `knowledge_walk` can include provenance episodes. |
| `writable_groups` | #742 ([ADR-0742](adr/0742-per-group-write-allow-list.md)) | The `--writable-groups` per-group write allow-list policy. |
| `zero_vector_record` | #808, #810 ([ADR-0808](adr/0808-replay-embed-retry-and-zero-vector-record.md)) | `knowledge_status` reports `wal_groups.<gid>.zero_vector_rows`, the record of rows stored with a zero vector. |

#### Changes deliberately not advertised

- **`knowledge_reembed_missing`** (#809, [ADR-0809](adr/0809-reembed-missing-zero-vectors.md), PR #826):
  a new method is already visible by membership in `methods`, so a string adds nothing. The status
  record it repairs has its own string, `zero_vector_record`.
- **Bug fixes that restore documented behaviour** carry no string, because there is nothing new
  for a client to detect: `knowledge_walk` reaching an answer through a sibling edge (#912),
  `knowledge_dump_wal` keeping uuid-less MENTIONS edges (#882), the pending-revision liveness of
  `find_entities` provenance and support counts (#883), the D1 identity-removal check with a missing
  stamp (#778), dropping extracted entities named after the episode's own source ID (#824),
  a document revision superseding doc-less chunk-mode episodes of the same source (#1055; the
  documented ADR-0785 transition now also covers rows written without `doc_id`, reported in the
  existing `mode_transition_superseded_episode_uuids`), and decoding a string-encoded
  `entities`/`edges` array from the model instead of failing the unit (#1056).
- **Concurrent summary consolidation** (#1012, [ADR-1012](adr/1012-concurrent-consolidation-of-distinct-entities.md)):
  the graph and every request are the same as before, so there is no behaviour for a client to
  detect. The setting is visible as `knowledge_status.consolidation_concurrency`.
- **Extractor retry on throttling and transient connection failures** (#1015, [ADR-1015](adr/1015-shared-transient-retry-for-extractor-backends.md)):
  it is an operator setting with no new socket behaviour for a client to branch on. A call that
  used to fail on a 429 or a dropped connection now succeeds after retries. Operators see it in the
  `llm_retry` telemetry event.
- **`knowledge_recover` no longer restarts the service** (#1088, [ADR-1088](adr/1088-set-database-files-aside-and-recover-a-frozen-log-without-its-shadow.md)):
  `restart_required` keeps its place and type and is always `false`, so a client that branches on it
  already does the right thing.
- **`lcg-eval` changes** (#821, #847, #872, #881's eval checks, #900, #907, #915, #1010, #1031) and the published
  response schemas (#852) are not socket capabilities.

### Health check contract

`health_check` never waits on the write lock, so it answers promptly even during a long WAL
rebuild ([ADR-0628](adr/0628-health-check-busy-state.md), #628). The response's `state` is one of:

| `state` | `ok` | `healthy` | `ready_for_reads` | Meaning | Supervisor action |
|---|---|---|---|---|---|
| `healthy` | `true` | `true` | `true` | Alive and ready: DB open, no write in progress or pending. | Ready — send work. |
| `busy` | `true` | `false` | `true` | Alive, reads served, **not ready for writes**: a write is pending or in progress. | Alive — keep waiting for writes; reads may proceed; do not restart. |
| `degraded` | `false` | `false` | `false` | Alive but unusable: DB not loaded. `reason` says why. | Recover (`knowledge_recover`) or investigate. |
| *(no answer)* | — | — | — | Dead or wedged. | Restart. |

The three fields carry three different facts ([ADR-0855](adr/0855-health-check-ready-for-reads.md)):

- **`ok`** — liveness: the process is alive and answered. Gate on it for restart decisions.
- **`healthy`** — idle and ready for writes: DB loaded and no write pending or in progress. Gate on
  it before sending writes, or to wait for a rebuild to finish. It is **not** a liveness signal.
- **`ready_for_reads`** — reads are served now: the database is loaded. `true` while `busy`, `false`
  only when `degraded`. Gate on it before sending reads. It means "loaded", not "every read will
  succeed": indexes may still be rebuilding, and a read racing a mid-clear rebuild can fail.

Since ADR-0628 (0.16 era) `healthy` stopped meaning liveness. Raw-socket clients written before then
should use `ok` for liveness and `ready_for_reads` for read availability.

`busy` carries an `activity` field. While a `knowledge_rebuild_from_wal` job is running:

```json
{"ok": true, "healthy": false, "state": "busy", "ready_for_reads": true,
 "activity": "rebuilding", "job_id": "…",
 "progress": {"mutations_replayed": 48210, "wal_files_processed": 3,
              "wal_files_total": 12, "elapsed_seconds": 91.4}}
```

`progress` uses the same values as `knowledge_rebuild_status`. While a **detached ingest job**
([`knowledge_process_batch` with `detach: true`](#detached-batches-issue-1039-feature-detached_batch))
runs, the state is `busy` with `activity: "ingesting"`, the job's `job_id`, and
`progress: {"done": 212, "total": 1000, "elapsed_seconds": 842.7}` (`done` counts entries released in
list order). It is reported even while the job is only extracting and the write lock is free. `ok`
and `ready_for_reads` stay `true`, so a supervisor must not restart the service for it. If a rebuild
and an ingest job both run, the one that started first is reported. For any other writer the response
is `{"ok": true, "healthy": false, "state": "busy", "ready_for_reads": true, "activity": "writing"}`
with no `job_id` or `progress`. The busy path never connects to or queries the database.

Every `health_check` response, in every state, also carries `server_version` and
`protocol_version` (issue #854), with the same values as
[`knowledge_capabilities`](#capabilities). They are additive; no existing field changed.

Notes:

- `healthy: false` for the whole of a detached job (which can last hours) is deliberate and follows
  ADR-0628/0855: the job is a writer. Pollers that gate on `healthy` before sending writes keep
  waiting; liveness probes use `ok`. `knowledge_status` carries the same `activity`, `job_id` and
  `progress` while a rebuild or ingest job runs, and none of them otherwise.
- `busy` means "a write is pending **or** in progress": a writer queued behind readers also makes
  the lock unavailable, so an otherwise idle service can briefly report `busy`.
- Batched passes ([ADR-0030](adr/0030-batched-write-lock-for-long-running-passes.md)) release the
  lock between batches, so during one the state alternates between `busy` and `healthy`.
- A streaming rebuild (`_progress_token`) is not registered as a job: it reports
  `activity: "writing"` without `progress`.
- Startup work (legacy and WAL-root migration, startup recovery) runs before the accept loop, so a
  probe sent then queues in the kernel and gets no answer until startup finishes.
- `healthy` can be reported in the short window after a rebuild job is registered but before it
  takes the write lock.
- `busy` has `healthy: false` on purpose: existing pollers that gate on `healthy` keep waiting.
  A liveness probe that only needs "is the process alive" should accept `ok: true`, and a read-only
  client should gate on `ready_for_reads: true`.

### Request limits

(The mirror image, a ceiling on **replies**, is in [Read paging and the reply-size guard](#read-paging-and-the-reply-size-guard-issue-1034-feature-read_paging).)

Two size limits protect the service from a request it should not have to buffer or process
([ADR-0293](adr/0293-request-line-limit-and-chunk-cap.md), #293). Both are operator settings,
validated once at startup; a client cannot change them. Their defaults, maxima and value grammar
are in [Configuration](configuration.md#environment-variables). Detect them with the
`request_size_limits` capability feature.

| Limit | Setting | Applies to |
|-------|---------|------------|
| Request line | `LCG_REQUEST_MAX_BYTES` (default 16 MiB) | every method on the socket / named pipe / loopback TCP, including `--connect` attached clients (not `--mcp-stdio`) |
| First line before authentication | 4096 bytes (fixed) | loopback TCP only; over it the connection is refused (`-32008`) and closed, see [Loopback TCP](#loopback-tcp-issue-1042) |
| `chunk_text` | `LCG_CHUNK_TEXT_MAX_BYTES` (default 512 KiB) | `knowledge_process_chunk` |

**Request line.** The limit is on the bytes of one request line before its `\n`; the terminator does
not count, a trailing `\r` does. A line of exactly the limit is accepted and one byte more is
refused. The service stops buffering at the limit, so memory held for one line is bounded by it
whatever the client sends, and the refusal is written as soon as the limit is crossed, without
waiting for the end of the line. It happens before JSON parsing and dispatch: no handler runs and no
state changes. The error is:

```json
{"jsonrpc": "2.0", "id": null,
 "error": {"code": -32005,
           "message": "request line is more than 16777216 bytes (limit set by LCG_REQUEST_MAX_BYTES); send smaller requests, or raise LCG_REQUEST_MAX_BYTES (and keep it at least 6 x LCG_DOCUMENT_MAX_BYTES + 64 KiB if you handle large documents)",
           "data": {"reason": "request_too_large", "limit_bytes": 16777216,
                    "setting": "LCG_REQUEST_MAX_BYTES"}}}
```

The `id` is `null` because the line was never parsed, as for a `-32700` parse error: match it by
`error.code` / `error.data.reason`, not by id. The message always says "more than N bytes", never an
exact size. **After the refusal the connection stays open**: the rest of that line is discarded
without being kept and the next line is served normally. If the oversized line runs on past four
times the limit without a newline, the connection is closed instead. When a request is already
running on the connection (`knowledge_process_chunk` or `knowledge_process_document`) and a client
pipelines an oversized line behind it, the refusal is written after that request's response, so
responses stay in order. The default carries a maximal `knowledge_process_document` (2 MiB of body,
about 12 MiB after worst-case JSON escaping); startup refuses a request-line limit too small to carry
the configured document cap (see [Configuration](configuration.md#environment-variables)).

**`chunk_text`.** A `chunk_text` over the cap is refused before any extraction or write with a
`-32000` error whose message starts `chunk_text_too_large:` and names the size, the cap, the
variable and `knowledge_process_document`. A `chunk_text` at or under the cap behaves as before,
including the advisory `warning` (see `knowledge_process_chunk`).

## Response contract (JSON Schemas, issues #852 and #937)

Method *names* are discoverable from the dispatch table; method *param and result shapes* used to be
known only from the code that read and built them, so consumers guessed key names. Guesses shipped
bugs: a notebook-health view read `knowledge_lint` details by the wrong keys, and an audit of one
consumer against v0.21.0 found about twenty latent mismatches (a progress counter read as
`mutations_replayed` instead of `mutations_replayed_so_far`, `corrections.aliases` sent as objects,
`offset` sent where lcg reads `cursor`, a method that does not exist). lcg now publishes
[JSON Schemas (draft-07)](https://json-schema.org/draft-07/schema) for **every method in the
dispatch table**, in three kinds, and its own test suite fails when a real request, response or
progress frame stops validating:

| Kind | File in the release | What it describes |
|---|---|---|
| `result` | `<method>.schema.json` | The JSON-RPC `result` of a successful call |
| `params` | `<method>.params.schema.json` | The `params` object: every top-level key the method reads (aliases included), types, required-ness, defaults and units |
| `progress` | `<method>.progress.schema.json` | The `{"type":"progress",...}` lines a streaming method writes before its result (only the ten methods that stream: `knowledge_process_chunk`, `knowledge_process_document`, `knowledge_process_batch`, `knowledge_rebuild_from_wal`, `knowledge_reprocess_entity_types`, `knowledge_canonicalize_relations`, `knowledge_backfill_relation_types`, `knowledge_reembed_missing`, `knowledge_backfill_summary_embeddings`, `knowledge_reprocess_relation_types`) |

A test fails when a method in the dispatch table lacks a params or result schema (or a streaming
method lacks a progress schema), and when a schema file exists for a method that is not dispatched,
so a new method cannot ship without them. See the
[adding-a-method checklist](https://github.com/liminisapp/liminis-context-graph/blob/main/CONTRIBUTING.md#published-response-schemas).

The schemas live in [`contract/`](https://github.com/liminisapp/liminis-context-graph/tree/main/contract)
(results at the top level, `params/` and `progress/` beneath it) and are attached to every GitHub
release, flattened next to the binaries under the names above, together with a
two manifests that name the lcg version they belong to:

- `contract-manifest.json` is unchanged from before #937: **result schemas only**, one entry per method,
  each `{method, file, sha256}` with no `kind`. Existing readers, including ones that key a map by
  `method`, keep working.
- `contract-manifest-v2.json` is the complete index: every result, params and progress schema, each
  tagged with its `kind`.

```json
{ "lcg_version": "0.24.2", "tag": "v0.24.2", "draft": "draft-07",
  "schemas": [ { "method": "knowledge_lint", "kind": "result", "file": "knowledge_lint.schema.json", "sha256": "..." },
               { "method": "knowledge_lint", "kind": "params", "file": "knowledge_lint.params.schema.json", "sha256": "..." } ] }
```

In the v2 manifest `method` repeats across kinds; entries are ordered by method and then result,
params, progress. Select by `kind` (`jq '.schemas[] | select(.kind == "params")'`) rather than assuming
one entry per method.

**Fetch them at the version you pin**, exactly as you fetch the binary:

```sh
V=v0.24.2   # the lcg version you run
BASE=https://github.com/liminisapp/liminis-context-graph/releases/download/$V
curl -fsSLO $BASE/contract-manifest-v2.json
for f in $(jq -r '.schemas[].file' contract-manifest-v2.json); do curl -fsSLO "$BASE/$f"; done
```

**Validate a recorded response offline** with any draft-07 validator (no engine, no source
checkout). The schemas are self-contained: the only `$ref`s are internal (`#/definitions/...`).

```sh
# the recorded response is the JSON-RPC `result` value, saved to lint-result.json
npx ajv-cli validate -s knowledge_lint.schema.json -d lint-result.json
```

```python
import json, jsonschema   # pip install jsonschema
schema = json.load(open("knowledge_lint.schema.json"))
jsonschema.Draft7Validator(schema).validate(json.load(open("lint-result.json")))
```

**Generate types** from them with a stock generator, for example
`npx json-schema-to-typescript knowledge_lint.schema.json > knowledge-lint.d.ts` or
`quicktype -s schema knowledge_lint.schema.json -o knowledge_lint.rs`.

What the schemas say, and do not say:

- Result schemas describe a method's successful `result` only; params schemas the `params` object;
  progress schemas the streamed `{"type":"progress",...}` lines. None describes JSON-RPC error
  objects or the MCP envelope (the MCP tools return the same result inside their own wrapper).
- Params schemas are **open** too: a key that is not listed still validates, because the run-time
  contract for a stray key is a `warnings` entry (or a rejection under `_strict`), described
  [below](#unknown-params-warnings-and-_strict), not a schema failure. Use the params schema to
  check the names and shapes *you* send; a key it does not list is a key lcg does not read.
- Every result schema carries an optional `warnings` array of strings (see below).
- A field that is always present is `required`. A field that is sometimes omitted is optional
  (`index_created_at` on an empty graph, `source_files` without `include_episodes`, `belief`
  without `believed_only` / `as_of`, `warning` on a normal `process_chunk`, `wal.scope` without a
  WAL root). A field that is always present but may be `null` is `required` and nullable
  (`derived_document`, `valid_at`, `embedding_cosine`, `next_cursor`).
- Alternatives are modelled as `oneOf` / `anyOf`: `health_check` by `state`, `knowledge_status`
  as degraded / queryable / not queryable, `knowledge_lint` findings by `category`.
- Free-form members stay loose on purpose (`attributes` is a JSON string, `rerank` / `expansion`
  are objects, `causes` is a map from cause to count), so they can grow without a breaking change.
- **Additional properties are allowed.** Validate with a stock validator and an unknown extra field
  still passes; do not turn on "additional properties: false" yourself unless you want every
  additive release to break you.

**Compatibility policy.** The schemas describe what lcg *emits*, so "breaking" is judged from the
reader's side. Removing or renaming a field, widening a type (`string` to `string|null`, `integer`
to `number`), making an always-present field optional, or adding an alternative to a `oneOf` /
`anyOf` is a **breaking change** to a published schema and is announced in the release notes as
such: a consumer that reads the old shape can crash or mis-parse the new one. Adding an optional
field, narrowing a type (`string|null` to `string`) or making an optional field always present is
not breaking: every response that validated against the new schema still validates for readers of
the old one. Every release that changes a schema lists the
change in the CHANGELOG. Contributors: see
[CONTRIBUTING.md](https://github.com/liminisapp/liminis-context-graph/blob/main/CONTRIBUTING.md#published-response-schemas).

### Unknown params: warnings and `_strict`

Handlers read the `params` object key by key, so a misspelled or unsupported key used to be dropped
without a word: `offset` where lcg reads `cursor`, `group_ids` where `knowledge_reprocess_entity_types`
reads `group_id`, `center_node_uuid`, `corrections_file`, `params` on `knowledge_query_cypher`. The call
succeeded and did something other than what the client asked.

- **Default: warn and continue.** A top-level `params` key that the method does not read, and that is
  not reserved, is named in the result's `warnings` array, one entry per key
  (`unknown param 'offset' for knowledge_get_episodes: ignored`). The call otherwise runs exactly as
  before. Entries are appended to any `warnings` the method already returns (for example the
  implicit-default-group warning). A request with only recognised keys gets a byte-identical
  response: no `warnings` key is added, not even an empty one. The warning is also added to
  `{"success": false, …}` soft failures (unlike the implicit-default-group warning): a misspelled
  param is often why the call failed, so `warnings` does not imply success. If a method's result cannot carry
  `warnings` (not an object, or a `warnings` of another type) the notice is written to the service's
  stderr instead and the result is left alone.
- **Strict mode, opt-in per request.** Send `"_strict": true` and the same request is rejected with
  JSON-RPC error `-32602` (`data: {"reason": "unknown_params", "params": ["offset"]}`) **before any
  side effect**: no embedding, extraction, database write or WAL event, and before the degraded-mode
  and write-policy checks. `_strict` is advertised on every MCP tool's input schema and in every
  params schema. It must be a JSON boolean: any other type (`"true"`, `1`, `null`) is rejected with
  `-32602` (`data: {"reason": "invalid_strict"}`) instead of silently running in lenient mode.
- **Reserved keys** `_progress_token` and `_strict` are never reported. Only top-level keys count: the
  insides of free-form members (`attributes`, `knowledge_query_cypher`'s `query`, ontology and
  corrections payloads) are never inspected, and an accepted alias (`group_id` next to `group_ids`) is
  a known key.

### Unknown methods

A method name lcg does not have is answered `Method not found: <name>` (JSON-RPC code `-32000`,
unchanged) in every state. Method existence is checked **before** the degraded-mode guard, so in
degraded mode an unknown method no longer looks like a transient `DbUnavailable` outage: a missing
method (such as a client's `knowledge_recover_autonomous`) fails the same way whether or not the
database is open. Existing methods keep their degraded behaviour (`DbUnavailable`, or exempt). An
unknown tool over MCP is reported as an unknown tool before it reaches the service, in standalone and
attached mode alike.

### String and timestamp formats

The schemas document the formats; nothing on the wire changed.

- **`source_description`** (and each entry of `source_descriptions`) is `<source_file>:<chunk_id>`
  for chunks written by `knowledge_process_chunk` and document ingest, by construction
  ([ADR-0853](adr/0853-episode-source-identity-and-exact-source-matching.md)). For `knowledge_add_episode` it is whatever the caller
  supplied (free-form, possibly empty).
- **Timestamps** come in two forms, and each schema field says which: values read from the database
  are UTC `YYYY-MM-DD HH:MM:SS` with **no zone offset** (a `.ffffff` fraction only when non-zero);
  values lcg formats itself carry an offset (`2026-01-01T00:00:00.000000+00:00` or `...Z`). A field
  that can be either, or echoes caller input, is a plain string whose description says so. Switching
  the zone-less form to RFC 3339 would be a wire change and is deliberately out of scope.

## MCP-over-stdio transport

`liminis-context-graph --mcp-stdio` starts a native [Model Context Protocol](https://modelcontextprotocol.io)
server over stdin/stdout, using the official Rust SDK (`rmcp`). Any MCP client (Claude Code,
Claude Desktop, other agents) can query and mutate the knowledge graph directly — no Electron
app, no Node, no custom JSON-RPC client required. This is an *additional* external-facing
surface; the Unix-socket JSON-RPC protocol above is unchanged.

Every MCP tool is derived from the `knowledge_*` dispatch methods above — tool names match the
IPC method names verbatim, and each `tools/call` is translated into an `IpcRequest` and routed
straight through the same core dispatch the socket service uses. Tool descriptions and JSON
schemas are maintained in the
[`ToolSpec` registry in `crates/service/src/mcp/tools.rs`](https://github.com/liminisapp/liminis-context-graph/blob/main/crates/service/src/mcp/tools.rs) —
that file is the canonical source for per-tool descriptions; they are not duplicated here.

### Flags

This table lists the MCP-specific flags; [Configuration: CLI flags](configuration.md#cli-flags) is
the complete list of service flags.

| Flag | Description |
|------|-------------|
| `--mcp-stdio` | Starts the MCP server over stdin/stdout instead of binding the Unix socket. |
| `--scope=<list>` | Comma-separated list of scopes to advertise in `tools/list` (default `all`). See [Scopes](#scopes) below. |
| `--connect <path>` | Attached mode: forward every `tools/call` as JSON-RPC over the given Unix socket to an already-running service, instead of opening the database directly. By default the socket is dialled lazily, on the first `tools/call` — see [DB-access modes](#db-access-modes) below. |
| `--connect tcp://<ip>:<port>` | Attached mode over the daemon's [loopback TCP listener](#loopback-tcp-issue-1042), for a helper that cannot open the socket (a sandboxed app's). Needs `--tcp-token-file` or `LCG_TCP_TOKEN_FILE`; the same loopback-only rule as `--listen-tcp` applies, and the port must not be `0`. Not available on Windows. |
| `--tcp-token-file <path>` | With `--connect tcp://…` only: the token file the helper authenticates with on every dial (re-read each time, so a rotation plus a daemon restart is picked up). Only the token's format is checked here; the daemon owns the mode and owner checks. |
| `--connect-eager` | Attached mode only: dial `--connect`'s socket at startup and exit immediately if it's unreachable, restoring the behavior attached mode had before issue #575. No effect without `--connect`. |
| `--allow-remote-close` | Attached mode only: advertise and allow `knowledge_close`, forwarding the shutdown to the remote service. No effect in standalone mode (no `--connect`). |

### DB-access modes

- **Standalone (default, no `--connect`)**: the MCP process opens the `.lcg` database directly,
  reusing the same startup and self-recovery path as the socket service ([ADR 0009](adr/0009-degraded-mode-startup-recovery.md)).
  Zero-dependency — works with no other process running.
- **Attached (`--connect <socket-path>`)**: the MCP process never opens the database; it
  forwards each call over the given socket to a service that already has it open. Use this to
  add MCP access to a workspace where another socket-service instance is already running,
  without contending for lbug's single-writer lock.
  - **Lazy connect by default (issue #575).** The socket is not dialled during startup —
    `initialize` and `tools/list` succeed immediately, serving the tool set from the compiled-in
    registry, regardless of whether the daemon at `--connect`'s path is up. The first
    `tools/call` triggers a dial; if it fails, that call returns a tool result with `isError:
    true` naming the socket path and suggesting you start the daemon, but the MCP process itself
    stays up and the client's session is unaffected — no protocol error, no exit. This avoids
    two failure modes a client can otherwise get stuck in for the client's own cached-failure
    window: registering a native MCP server before its daemon has started (first install,
    post-reboot), and the client caching a failed attach for several minutes even after the
    daemon comes up. Pass `--connect-eager` to restore the pre-#575 behavior of dialling at
    startup and exiting immediately (before `initialize`) if the socket is unreachable — useful
    if you rely on that fail-fast behavior as an external health check (e.g. a supervisor that
    restarts the front until the daemon is ready).
  - **Idle timeout.** `LCG_ATTACHED_CALL_TIMEOUT_MS` (default in
    [Configuration](configuration.md#environment-variables)) is a **per-read-line** idle
    timeout, not a whole-call timeout: it resets on every line read off the socket, including
    `{"type":"progress"}` lines. A call that keeps emitting progress is never bounded by it, no
    matter how long the call runs in total — only genuine silence (no output at all for the full
    timeout window) trips it. If the remote stops responding mid-call (e.g. it crashes), the
    attached client fails that call with a clean timeout error rather than blocking forever.
    Keep it comfortably **above 10 s**: for `knowledge_process_chunk`,
    `knowledge_process_document` and `knowledge_process_batch` the attached client asks the remote
    for progress frames, and the
    remote's only sign of life during a long silent stretch (e.g. LLM extraction) is a fixed
    10 s `heartbeat` frame. A shorter timeout drops the connection mid-ingest, and the remote
    then cancels that ingest before commit (cancel-on-disconnect, ADR-0861) instead of finishing
    it in the background as it did before.
  - **Over loopback TCP (`--connect tcp://<ip>:<port>`, issue #1042).** Each dial — the first
    lazy one, a redial, or `--connect-eager`'s — connects to the daemon's TCP listener and sends
    the `auth` line first, using the token read from `--tcp-token-file` / `LCG_TCP_TOKEN_FILE` at
    that moment. An unreadable or malformed token file, a refused token (`auth_failed`), a closed
    connection or a timeout fails that call with an `isError` result (or, with `--connect-eager`,
    exits) naming `tcp://<addr>` and the token file — never the token — and the next call dials
    again. `--scope` limits the helper's tools exactly as over the socket, and the daemon's
    `--writable-groups` applies. Use a **fixed** `--listen-tcp` port for a helper: a port-`0`
    daemon gets a new port on each restart. One difference from the socket under the retry rule
    below: a write to a daemon that has restarted usually succeeds on TCP (the reset arrives
    later), so the failure surfaces while reading and that call is not retried; the next call
    redials.
  - **Reconnect and retry.** If the connection to the remote breaks, the client transparently
    re-dials the same socket path rather than staying wedged. If the break is detected while
    writing the outgoing request — treated as safe to retry, since the write failing is the
    client's best available signal that the request didn't get through — the client
    automatically retries that request exactly once over the freshly-dialed connection. If the
    break is detected only after the request was fully written — while waiting for or reading
    the response — the call is **not** retried automatically, since the remote's execution
    status is unknown and blind retry could double-apply a non-idempotent write (e.g.
    `knowledge_add_episode`); that call fails with a clear "connection lost mid-call" error, but
    the connection is marked dead so the *next* call reconnects fresh. If a reconnect attempt
    itself fails (no listener at that path), the call fails with a clear, descriptive error —
    never a hang — and a later call will try reconnecting again. See
    [ADR-0040](adr/0040-attached-mode-reconnect-retry-boundary.md) for the full rationale.

### Scopes

Scopes are additive and composable (e.g. `--scope=read,admin`). `tools/list` advertises the
union of all active scopes.

| Scope | Methods |
|-------|---------|
| `read` | `knowledge_status`, `knowledge_capabilities`, `knowledge_find_entities`, `knowledge_resolve_entity`, `knowledge_find_relationships`, `knowledge_get_episodes`, `knowledge_get_nodes_by_group`, `knowledge_get_edges_by_group`, `knowledge_get_edges_by_uuids`, `knowledge_search_passages`, `knowledge_list_entities`, `knowledge_list_relationships`, `knowledge_get_entity_neighbors`, `knowledge_entity_context`, `knowledge_get_ontology`, `knowledge_walk`, `knowledge_get_entities_by_source`, `knowledge_rebuild_status`, `knowledge_job_status`, `knowledge_validate_corrections`, `knowledge_get_correction_changes`, `knowledge_get_affected_work`, `knowledge_lint`, `knowledge_preview_chunks` |
| `write` | `knowledge_process_chunk`, `knowledge_process_document`, `knowledge_process_batch`, `knowledge_job_cancel`, `knowledge_add_episode`, `knowledge_delete_episode`, `knowledge_delete_by_source`, `knowledge_delete_chunk_episode`, `knowledge_mark_chunk_removed`, `knowledge_supersede_document`, `knowledge_move_document`, `knowledge_retire_document`, `knowledge_clear_all`, `knowledge_apply_corrections`, `knowledge_merge_entities`, `knowledge_reprocess_entity_types`, `knowledge_canonicalize_relations`, `knowledge_backfill_relation_types`, `knowledge_reprocess_relation_types`, `knowledge_add_cross_group_edge`, `knowledge_assert_entity`, `knowledge_assert_relationship` |
| `cypher` | `knowledge_query_cypher` |
| `admin` | `knowledge_dump_wal`, `knowledge_strip_wal_embeddings`, `knowledge_prepare_checkpoint`, `knowledge_wal_mark_create`, `knowledge_wal_mark_list`, `knowledge_wal_mark_delete`, `knowledge_rebuild_from_wal`, `knowledge_recover`, `knowledge_recover_full`, `knowledge_close`, `knowledge_build_indices`, `knowledge_rebind_pointers`, `knowledge_delete_by_group`, `knowledge_backfill_summary_embeddings`, `knowledge_reembed_missing`, `knowledge_reload_ontology`, `knowledge_stamp_origin` |
| `all` | every scope above (default) |

**`cypher` is a power scope, not bundled into anything else.** `knowledge_query_cypher` executes
raw Cypher with no param interpolation or value coercion — despite being a "query" method, it can
perform arbitrary mutations, and it bypasses the WAL-ordering and embedding invariants that the
structured write tools maintain. It is never implicitly included in `read`, `write`, or `admin`;
operators must opt in explicitly (or via `all`).

**Scopes belong to the MCP process.** The IPC socket has no scopes, and neither does the loopback
TCP listener: an authenticated TCP connection can call every method a socket connection can. A
client that should only read goes through an MCP helper started with `--scope=read`, over whichever
transport that helper uses (`--connect <socket>` or `--connect tcp://…`).

#### Per-group write allow-list

`--scope` decides which *tools* a connection sees; it does not limit *which groups* a
write-capable connection may change. When one daemon holds groups with different owners — say
layer groups hydrated from streams other parties publish, beside the group the local user
authors — start it with `--writable-groups=<g1,g2,…>` (or `LCG_WRITABLE_GROUPS`; see
[Configuration](configuration.md)). The list is enforced **inside the daemon**, at the one point
every request reaches, so it holds for the IPC socket (which has no scopes at all), the loopback
TCP listener, standalone `--mcp-stdio` and attached `--mcp-stdio --connect` alike. It is one list per daemon: there is no
per-client identity, and per-group *read* restriction is out of scope. Unset, nothing changes.

The check is made against the groups a call **actually changes**, not every group it mentions:

- An omitted (or `null`/non-string) `group_id` resolves to the default group, `liminis` — **the
  default group must be listed to stay writable.** `group_id: ""` is a distinct group that can
  never be listed, so it is always refused. A write that falls back to the default group also
  carries an [implicit default-group warning](#implicit-default-group-writes).
- `knowledge_add_cross_group_edge` is checked against the edge's own `group_id`. The
  `source_group_id` of a foreign endpoint is a read-only pointer and is not checked: with
  `--writable-groups=a`, `{group_id: "a", target: {source_group_id: "b", …}}` succeeds and
  `{group_id: "b", …}` is refused.
- A call that changes several groups needs **every** one listed, otherwise it is refused whole
  and nothing is written.
- The check runs before any handler work, so a refused call does no embedding or extraction and
  writes no database row and no WAL event. Reads of any group, and read-only tools, are never
  affected. `dry_run` gets no special case: a dry run on a non-listed group is refused too.
- Daemon-internal work — startup WAL replay, auto-heal index builds, degraded-mode recovery — is
  not a client request and is not blocked.

| Tool(s) | Group(s) that must be listed |
|---------|------------------------------|
| `knowledge_add_episode`, `knowledge_process_chunk`, `knowledge_process_document`, `knowledge_assert_entity`, `knowledge_assert_relationship`, `knowledge_merge_entities`, `knowledge_add_cross_group_edge`, `knowledge_reprocess_entity_types`, `knowledge_reprocess_relation_types` | `group_id` (default group if omitted) |
| `knowledge_supersede_document`, `knowledge_retire_document`, `knowledge_stamp_origin`, `knowledge_move_document`, `knowledge_canonicalize_relations`, `knowledge_backfill_relation_types`, `knowledge_backfill_summary_embeddings`, `knowledge_reembed_missing`, `knowledge_reload_ontology` | the required `group_id` |
| `knowledge_delete_by_source`, `knowledge_delete_chunk_episode` | every entry of `group_ids`; with `prune_orphans: true`, **also** every group owning a cross-group pointer row into them (the prune re-checks and rewrites those rows — issue #859, ADR-0385) |
| `knowledge_mark_chunk_removed` | every entry of `group_ids` |
| `knowledge_delete_episode` | the group that owns the episode (looked up; a missing episode is a no-op) |
| `knowledge_delete_by_group`, `knowledge_rebuild_from_wal` (every call, not just `force_clear`) | the target group(s) **and** every group owning a cross-group pointer row into them (ADR-0385: the purge/replay rebinds those rows) |
| `knowledge_rebind_pointers` | every group that owns a pointer row into `source_group_id` (those rows are what it rewrites; `source_group_id` itself is not written) |
| `knowledge_clear_all`, `knowledge_apply_corrections` | **every group present** (DB groups plus WAL directories). `apply_corrections` carries no group in its request and resolves names across all groups, so it fails closed |
| `knowledge_query_cypher` | refused entirely — see below |
| `knowledge_recover` | **while the database is degraded: exempt**, because a degraded database must stay recoverable ([ADR-0009](adr/0009-degraded-mode-startup-recovery.md)). **While it is healthy: every group present must be listed**, like `knowledge_clear_all`, because its strategies (`restore_from_backup`, `rebuild_from_workspace_wal`, `drop_lbug_wal`) replace or rewind every group's data |
| `knowledge_recover_full` | exempt: a no-op on a healthy database, and on a degraded one it only restores previously accepted state |
| `knowledge_strip_wal_embeddings`, `knowledge_build_indices`, `knowledge_prepare_checkpoint`, `knowledge_dump_wal`, `knowledge_wal_mark_*`, `knowledge_close` | exempt: they touch only WAL/checkpoint files, indices or process state, never group rows |
| `knowledge_job_cancel` | exempt: it stops a detached job whose items' groups were checked when it was submitted, and writes nothing itself |

A consequence worth knowing: purging or rebuilding a listed group is refused while a non-listed
group still holds a pointer into it — list the owner too, or remove the pointer first.
(`force_clear` has been group-scoped since #378, not whole-database; only `knowledge_clear_all`
and `knowledge_recover`'s `rebuild_from_workspace_wal` span every group.)

**Raw Cypher is refused while a list is set.** `knowledge_query_cypher` cannot be scoped by group
— any statement can write anywhere — and the IPC socket and attached MCP have no scopes to turn
off, so the daemon refuses the method outright, reads included, with reason `raw_cypher_disabled`.
Use the structured `knowledge_*` read tools instead. It is refused rather than filtered because
no keyword scan can reliably tell a read from a write in Cypher (`CALL` procedures, `COPY`,
`LOAD`, `ALTER`, …). With the list unset, `cypher` scope is unchanged.

**Error shape.** A refused call fails with JSON-RPC code `-32004` and structured `data`; over MCP
the same object arrives as the tool error's `data`:

```json
{"code": -32004,
 "message": "knowledge_assert_entity refused: group 'b' not writable: not in --writable-groups (LCG_WRITABLE_GROUPS); writable groups: [a]",
 "data": {"reason": "group_not_writable", "group_ids": ["b"],
          "setting": "--writable-groups", "env": "LCG_WRITABLE_GROUPS",
          "writable_groups": ["a"]}}
```

`reason` is `group_not_writable`, `all_groups_required` (a whole-database operation with unlisted
groups present), `raw_cypher_disabled`, or `unclassified_method` (a method with no write
classification is refused rather than assumed safe). An attached MCP process cannot enforce the
list itself and rejects `--writable-groups` alongside `--connect`; set it on the daemon. See
[ADR-0742](adr/0742-per-group-write-allow-list.md).

**`knowledge_close` in attached mode is a footgun without `--allow-remote-close`.** In
**standalone** mode, `knowledge_close` is always advertised under `admin` scope and shuts down
only this MCP process's own DB connection. In **attached** mode, calling it would shut down the
*running remote service*. Without `--allow-remote-close`, `knowledge_close` is omitted from
`tools/list` entirely in attached mode (not merely rejected when called). Pass
`--allow-remote-close` only when you specifically intend this MCP connection to be able to stop
the remote service.

**Recovery and export live under `admin`.** `knowledge_rebuild_from_wal` (rebuild one group's data
from its own WAL directory — `group_id`, default `"liminis"`), `knowledge_dump_wal`
(snapshot/export the graph into a fresh compacted WAL directory), `knowledge_strip_wal_embeddings`
(rewrite existing WAL files in place to remove the embedding-vector `params` fields a pre-0.14
WAL still carries — see [Operations](operations.md#wal-administration)), `knowledge_wal_mark_create` /
`_list` / `_delete` (name a retained WAL position within one group's stream, without a full
snapshot — each also takes `group_id`, default `"liminis"`, and `_list` reports only that one
group's marks, never an aggregate across groups), and `knowledge_recover` / `knowledge_recover_full`
are all `admin`-scope tools — an attached client only sees them when launched with `--scope=admin`
(or `all`). If a mutation goes wrong, this is the recovery path. See [Operations](operations.md)
for the recovery model in full. The recovery methods keep what they replace: a rebuild or restore
moves the old database into a `<db>.set-aside-<timestamp>/` directory and a dropped log is renamed,
never deleted, so they use disk space until an operator removes them
([set-aside files](operations.md#set-aside-files-what-recovery-keeps-and-what-you-may-delete)).
`restart_required` in the `knowledge_recover` result is always `false`. Note the WAL replays **forward-only**, so take periodic
`knowledge_dump_wal` snapshots, or a lighter-weight `knowledge_wal_mark_create` named position, if
you want restore points before large or destructive operations — a mark does not survive
`knowledge_dump_wal`, since dump_wal renumbers sequence numbers and a copied mark's `seq` would be
meaningless against the new numbering.

**`knowledge_rebuild_from_wal` refuses to run against a non-empty group, unless you ask it not
to.** Since issue #378, one instance holds an independent WAL directory and applied position per
`group_id`; `knowledge_rebuild_from_wal {group_id, ...}` targets exactly one of them and never
disturbs another group's data or position. A `from_seq: 0` (default) full rebuild against a group
that already contains data fails fast with an explicit error rather than silently emitting a
duplicate-primary-key failure for every existing `Entity`/`Episodic`/`RelatesToNode_` row in that
group — the native write path uses `CREATE`, not `MERGE`, for those labels. Pass `force_clear:
true` to have the call clear *that group's* data automatically before replaying (the same
group-scoped purge `knowledge_delete_by_group` uses — this does **not** delete or reopen the
database file, unlike the pre-378 whole-database `force_clear` behavior), or clear it yourself
first with `knowledge_delete_by_group {group_ids: [group_id]}`. `dry_run: true` always fails fast
on a non-empty group regardless of `force_clear`, since a dry run must never mutate the database —
this lets a preview surface the problem before you commit to a real rebuild. None of this applies
to an incremental `from_seq > 0` resume, which intentionally targets a group that already has
state.

**Rebuild order across groups does not matter, and every rebuild reports `cross_group_rebind`
(issue #741).** A cross-group edge lives in the WAL of the group that *owns* it (say `layer`) but
points at an entity in another group (say `up`). Rebuilding `layer` before `up` used to leave that
edge permanently missing: its hop writes found no endpoint and did nothing, yet the pointer kept the
`bound` state cached in its WAL attributes. Now, after **every** successful rebuild — full or
incremental, reset-triggered or not, foreground or background job — the service (1) demotes any
`bound` pointer on an edge owned by the rebuilt group whose hop was not actually created to
`unbound` (local derived state, not written to any WAL), so `knowledge_status.cross_group_pointers`
reports the gap instead of claiming `bound`, and (2) runs the staleness-gated `rebind_pointers`
for pointers pointing *into* the rebuilt group, flushing each resulting mutation to the group that
owns the edge. Rebuilding `layer` then `up` therefore ends in the same graph as `up` then `layer`,
with no manual `knowledge_rebind_pointers` call. The result's `cross_group_rebind` carries the same
counts `knowledge_rebind_pointers` reports (zeros when nothing needed attention); it is `null` only
on a `dry_run`, or if the repair itself errored (logged, and the rebuild still succeeds).

**`to_seq` bounds replay from the other end: `from_seq <= seq <= to_seq`.** Pass an inclusive
upper bound to exclude a mutation (and everything after it) from a rebuild — e.g. a WAL-recorded
mutation that corrupted the graph. Omit `to_seq` for today's unbounded behavior (replay to the
end of the WAL); it must not be less than `from_seq`, or the call is rejected before any WAL line
is read or the database is touched. A bounded rebuild is **not durable**: WAL entries past
`to_seq` stay on disk, unapplied, not truncated or archived — a later unbounded rebuild, or a
`from_seq` resume that covers the excluded range, reapplies them, including a previously-excluded
bad mutation. `to_seq` bounds an endpoint; it does not add reverse/undo semantics to the
forward-only replay noted above.

### Search evidence and the similarity floor (`find_entities`, `find_relationships`)

Hybrid search fuses its candidate lists with Reciprocal Rank Fusion, which is rank-only: the top
hit of a gibberish query scores almost the same as the top hit of a perfect one, and every query
fills its top-k. To let a caller tell a real match from filler, each result of
`knowledge_find_entities` and `knowledge_find_relationships` carries an additive `search` object
(issue #629):

| Field | On | Meaning |
|-------|----|---------|
| `rrf_score` | both | fused, rank-based score — ordering only, **not** a relevance measure |
| `text_match` | both | `true` iff the full-text (BM25) path retrieved the item |
| `bm25_score` | both | raw BM25 score, or `null` |
| `name_similarity`, `summary_similarity` | entities | cosine similarity (`1 - distance`) on that vector path, or `null` |
| `fact_similarity` | relationships | cosine similarity (`1 - distance`) on the fact-vector path, or `null` |

A field is `null` when that retrieval path did not return the item (`text_match` is then `false`).
Values are raw and unnormalised; cosine similarity can be negative.

Both tools also accept an optional **`min_similarity`** (number). Vector candidates whose cosine
similarity is below it are dropped *before* fusion, independently per vector path, so they never
affect the ranking and are not reported for an item they did not qualify for. Full-text matches
always stay eligible, so an exact-name query still returns its match while a gibberish query
returns nothing. With the `kind` filter the floor applies on top of the kind path's bounded
nearest-neighbour probe.

How it differs from `knowledge_search_passages`' `min_score`: the value is clamped to 0–1 the same
way (a non-number is an invalid-params error), but `min_similarity` has **no default** — omitted
or `null` means no floor and results are identical to before, apart from the added `search`
object — and it acts before fusion and per path rather than as a post-filter on a single list.

### Entity provenance: which episodes mention an entity (issue #857, feature `entity_provenance`)

`EntityRow` carries `episode_uuids` and `source_descriptions`, but not every read fills them. Until
#857 the same field meant different things on different methods, so they are spelled out here:

| Method | `episode_uuids` / `source_descriptions` | `source_files` | Superseded episodes |
|---|---|---|---|
| `knowledge_find_entities` (default) | **Always `[]`** — not computed | absent | n/a |
| `knowledge_find_entities` with `include_episodes: true` | Filled | Filled | **Excluded** (live only; pending document revisions excluded too) |
| `knowledge_get_entity_neighbors` (nodes) | Filled, **capped** (below) | absent | **Included** |
| `knowledge_get_entities_by_source` | Filled, **capped** | absent | Included |
| `knowledge_list_entities` | Filled, **capped** | absent | Included |
| `knowledge_get_nodes_by_group`, `knowledge_resolve_entity` | **Always `[]`**, no `mention_count` | absent | n/a |

`knowledge_find_entities` takes an opt-in boolean **`include_episodes`** (default `false`; any
non-boolean is a validation error). Without it the response is byte-for-byte what it was before:
`episode_uuids` and `source_descriptions` are `[]` and no new keys appear. With it, each node's
fields come from the entity's **live** mentioning episodes — the belief/search predicate
(`EpisodeSupersession::live_at`) that `knowledge_walk` `include_provenance` also uses: not
superseded, not deleted, and not part of a document revision that is written but not yet
committed ([ADR-0785](adr/0785-document-mode-revisions-and-commit-boundary.md)), evaluated at the
read instant — computed from the single batched mention query that
already produces `support`, so there is no extra query per hit:

- `episode_uuids` — newest first (`created_at` descending, `uuid` descending as tiebreaker, the
  order `knowledge_get_episodes` uses), so a repeated call returns the same subset.
- `source_descriptions` — index-aligned with `episode_uuids`; not de-duplicated.
- `source_files` — the de-duplicated stored `source_file` values (#853) in order of first
  appearance. Episodes with no recorded source file (older data) are omitted, so this list is
  **not** index-aligned with `episode_uuids`. Present only with the flag.
- `episodes_truncated` — `true` only when the per-entity cap (fixed at **50**, not a request
  parameter) removed at least one live episode; absent otherwise. The cap is applied after the
  liveness filter, so excluded episodes never consume a slot.

An episode of a pending document revision is therefore absent until the revision commits, and
present afterwards — exactly as search and belief treat it. While a revision replaces an earlier
one, the earlier revision's episodes stay listed until the commit boundary.

**Caps differ on purpose.** `knowledge_walk` `include_provenance` returns at most **20** episodes
*per edge*, in the edge's recorded order, and always emits `episodes_truncated` (`false` when
nothing was cut). `find_entities` returns at most **50** *per entity*, newest first, and emits
`episodes_truncated` only when `true`. The units (edge vs. entity) and orderings differ, and an
entity is typically mentioned by far more episodes than an edge has producers, so a single value
would change shipped behaviour for one of them. Neither cap is request-tunable.

`support` and `corroboration` are unchanged by the flag and always count **every** live document
(live in the same sense as above, so a pending revision does not count), not just the capped
list; because `support` counts distinct documents and the list counts episodes, the two need not
agree. `get_entity_neighbors` and `get_entities_by_source` do not filter superseded episodes
(unchanged), so a `find_entities` hit's `episode_uuids` equals the **live subset** of what
`get_entity_neighbors` reports for the same entity.

To turn the UUIDs into episodes, call `knowledge_get_episodes` with `uuids` (see the paging
table below) — two calls from a free-text query to every mentioning episode.
See [ADR-0857](adr/0857-find-entities-episode-provenance.md).

### Lean reads: capped entity mentions, opt-in endpoint mentions, `fields` (issue #1033, feature `lean_reads`)

On a hub entity the mention lists run to thousands of entries, and every edge used to repeat both
endpoints' lists, so one `knowledge_get_entity_neighbors` reply could reach tens of megabytes
([ADR-1033](adr/1033-lean-edge-and-entity-reads.md)). Three changes keep replies proportional to
the number of edges and nodes.

**Entity mention lists are capped, with a count.** Every read that fills an entity's mentions
(`knowledge_get_entity_neighbors` nodes, `knowledge_list_entities`,
`knowledge_get_entities_by_source`, and `knowledge_find_entities` with `include_episodes`) returns
at most **`mentions_limit`** mentions, **newest first** (`created_at` descending, `uuid`
descending), with `episode_uuids` and `source_descriptions` index-aligned:

| Param | Meaning |
|---|---|
| `mentions_limit` | Non-negative integer, default **20** (**50** on `find_entities`, below), maximum **500**. A larger value is **clamped** to 500, not rejected; a negative or non-integer value is an invalid-params error. `0` lists no mentions but still returns the count. |

| Key | Meaning |
|---|---|
| `mention_count` | The total number of mentioning episodes (distinct; superseded ones included, except on `find_entities`, where it is the live total). |
| `mentions_truncated` | `true` only when the list was cut; **absent** otherwise. `find_entities` also keeps `episodes_truncated` with the same meaning. |

`find_entities`: its `mentions_limit` **defaults to 50** (the existing `include_episodes` cap, not the 20 of the other reads) and replaces that cap when `include_episodes` is set;
without `include_episodes` the lists are `[]` and there is no `mention_count`. To read **every**
mention of an entity, page `knowledge_get_episodes` with **`entity_uuid`** (below).

**Endpoint mentions are opt-in on edge reads.** `knowledge_get_entity_neighbors`,
`knowledge_find_relationships`, `knowledge_list_relationships`, `knowledge_get_edges_by_uuids` and
`knowledge_get_edges_by_group` omit each edge's `episode_uuids` and `source_descriptions` unless
the request carries **`include: ["endpoint_mentions"]`** (the only defined value; anything else is
an invalid-params error). With it they are returned exactly as before, **uncapped**: a hub still
produces a large reply, and bounding it is the follow-up #1023. On `find_relationships`,
`get_edges_by_group` and `get_edges_by_uuids` they were always `[]` (ADR-0012, #410), so the
include returns `[]` there; use `list_relationships` or `get_entity_neighbors` for populated
lists. The edge's own provenance (`episodes`, `episode_source_descriptions`, `belief`, `warrant`,
`valid_at_source`) is always returned. `knowledge_walk` edges never carried endpoint mentions: it
accepts `include` and ignores it.

**`fields` projects edge and entity reads.** Only the named keys are returned, per item
([ADR-0667](adr/0667-read-path-paging-cursor-and-status-label.md)); unknown keys are an
invalid-params error. It is accepted on the five edge reads, `knowledge_walk` (each hop's edges;
`facts_text` is unaffected), `knowledge_list_entities`, `knowledge_get_entities_by_source`,
`knowledge_get_nodes_by_group`, `knowledge_resolve_entity` (the `node`) and
`knowledge_find_entities`. `knowledge_get_entity_neighbors` takes `fields` for **edges** and
**`node_fields`** for nodes. On reads that take no `cursor` param (the edge reads, `knowledge_walk`, `knowledge_get_entities_by_source`, `knowledge_get_nodes_by_group`, `knowledge_resolve_entity`, `knowledge_find_entities`, `knowledge_get_entity_neighbors`), `fields` never adds `next_cursor`; `knowledge_list_entities` and `knowledge_get_episodes` keep their ADR-0667 behaviour, where `fields` alone enables paging and `next_cursor`.
**`fields` composes with `include` by erroring:** naming `episode_uuids` or `source_descriptions`
on an edge without the include is an invalid-params error that names the include; it is never
silently dropped and never silently enables the include. `mentions_truncated` is absent when
false, so projecting it on an untruncated entity yields nothing. With `fields`, a reply no longer
has the keys the result schema lists as always present.

**Upgrading.** For the old shapes pass `include: ["endpoint_mentions"]` (edges) and
`mentions_limit: 500` (entities, up to the maximum). Detect the feature with `lean_reads` in
`knowledge_capabilities`. Entity mention lists are now newest first on every read that fills them.

### One entity in one call: `knowledge_entity_context` (issue #1041, feature `entity_context`)

A client doing its own synthesis used to chain `knowledge_find_entities`, a scan of recent episodes,
a substring match of the entity's name against their text, and one `knowledge_get_entity_neighbors`
per seed. The substring match is wrong whenever a name is ambiguous. `knowledge_entity_context`
(read scope) returns the exact answer in one call, from the stored `MENTIONS` edges and edge
provenance; it makes no LLM or embedding call ([ADR-0820](adr/0820-caller-plans-walk-no-lcg-llm.md),
[ADR-1041](adr/1041-entity-context-read.md)).

| Param | Meaning |
|---|---|
| `entity_uuid` or `name` (+ `kind`) | Which entity. `name` resolves exactly as `knowledge_resolve_entity` (case-insensitive; ambiguous across kinds without `kind` is an error). `entity_uuid` wins when both are given; neither is invalid params. An unresolved name, an unknown uuid or an entity outside `group_ids` is `{found: false}` with empty lists, not an error. |
| `group_ids` | Omitted: every group (a `name` is then resolved in the default group, as `knowledge_resolve_entity` does with no `group_id`). `[]`: nothing, so `found: false`. A given list scopes the excerpts, facts and neighbours too, and a `name` is tried in each group in order. |
| `max_excerpts` / `max_facts` / `max_neighbors` | Defaults **10** / **20** / **20**, maximums **50** / **100** / **100**; larger values are clamped, `0` is allowed (an empty list that still reports its total); negative or non-integer is invalid params. |
| `excerpt_chars` | Characters per excerpt `text`: default **400**, maximum **4000**, minimum 1. |
| `mentions_limit` | The entity and neighbour mention cap ([lean reads](#lean-reads-capped-entity-mentions-opt-in-endpoint-mentions-fields-issue-1033-feature-lean_reads)): default 20, maximum 500. |
| `as_of`, `believed_only` | Belief is **always on** here, since every fact carries `belief`: `believed_only` defaults to `true` and `as_of` to now. `believed_only: false` keeps unbelieved facts, annotated and ranked last. `as_of` also decides which episodes are live. |

The reply is `{found, entity, excerpts, facts, neighbors, counts, truncated, next, limits, as_of}`:

- **`entity`**: the entity with its capped mentions, `mention_count` and `mentions_truncated`. As on
  every other entity read, `mention_count` counts *every* mentioning episode, superseded ones
  included, so it can exceed `counts.excerpts.total`, which counts only the live ones.
- **`excerpts`**: the newest *live* episodes that `MENTIONS` the entity, newest first (`created_at`,
  then `uuid`): `{episode_uuid, source_file, source_description, created_at, valid_at, text, anchor}`.
  Which episodes appear comes only from the stored mention; text is never matched for attribution,
  so a same-named or substring-named entity cannot add or remove an excerpt. `text` is at most
  `excerpt_chars` characters. MENTIONS stores no offset, so when `anchor` is `mention` the window is
  placed on the first case-insensitive occurrence of the entity's name or an alias in the episode
  (starting `excerpt_chars / 4` characters before it); when none is found `anchor` is `start` and
  `text` is the episode's leading text. An episode shorter than `excerpt_chars` is returned whole.
  Live means not superseded at `as_of`, not part of an uncommitted document revision, and ingested
  by `as_of`.
- **`facts`**: the entity's edges in either direction, ranked **believed first, then `corroboration`
  descending, then `created_at` descending, then `uuid` descending**. Each carries `belief`,
  `support`, `corroboration` and its own `episodes` / `episode_source_descriptions`, and **no**
  endpoint mentions (`episode_uuids`, `source_descriptions`). Ranking runs over the entity's newest
  **500** incident edges; beyond that the reply sets `facts_window_exceeded: true` and
  `counts.facts.total` is a lower bound. The window is applied to the raw incident edges *before*
  the belief filter, so with `believed_only: true` the total counts only believed edges inside the
  window, and newer unbelieved edges can push older believed ones out of it.
- **`neighbors`**: the distinct, resolvable entities at the other end of the returned facts, in
  the order the facts first reach them, each with capped mentions and **`relation_types`** (every
  relation type that links it to the entity among the returned facts). A self-loop is a fact but not
  a neighbour. Neighbours come only from the returned facts, so cutting the facts shortens them.
- **`counts`**: `{total, returned, truncated}` for each list; `truncated` is true exactly when the
  list holds fewer items than exist. `truncated` at the top is true when any list is cut.
- **`next`**: for each cut list, the paged read that continues it. `excerpts`:
  `knowledge_get_episodes` with `entity_uuid` and a `cursor` that resumes after the last excerpt;
  that read does **not** filter superseded episodes and ignores `as_of`, so read `superseded_at` on
  what it returns. `facts`: `knowledge_list_relationships` with `endpoint_uuid`, which walks
  `created_at` ascending, not the ranking, so de-duplicate by `uuid`. `neighbors`:
  `knowledge_get_entity_neighbors`. The `facts` and `neighbors` hints carry the call's effective
  `as_of` and `believed_only` (and `group_ids`), so following one reads the same belief view; the
  `excerpts` hint cannot (see above).

**Reply size.** The reply fits the ceiling (`LCG_RESPONSE_MAX_BYTES`, reported as `limits.response_max_bytes` by `knowledge_capabilities`; this reply's own `limits` echoes only the effective `max_*`, `excerpt_chars` and `mentions_limit`). Lists are cut at item
boundaries, never failed: excerpts first, then neighbours, then facts, then (last resort) the entity's own
mention lists and the `limits` echo. Counts always report the true totals.

**Cost.** A bounded number of read queries (about 15, plus one per neighbour that has more mentions than
`mentions_limit`), independent of the entity's mention count.

### Hybrid passage search (`knowledge_search_passages`, issue #789)

`knowledge_search_passages` ranks episode passages in one of two modes, chosen per request with
`mode`:

| `mode` | Ranking | `score` | `similarity` |
|---|---|---|---|
| `vector` | Vector cosine, then belief-aware re-ranking by default (see `belief_aware`); with `belief_aware: false` it is cosine only, exactly the behaviour before #789. | Cosine similarity (`1 - distance`); with `include_superseded`, a demoted passage's score is set to just below the passage it ranks under (a margin of about 1e-9: it is not materially lowered, use `belief`). | Not present. |
| `hybrid` | BM25 over episode text (the existing `episode_content` full-text index) and the vector ranking, fused with **weighted** Reciprocal Rank Fusion (`weight/(rank+60)` per list; the lexical list has weight 0.4, the vector list 1.0), then belief-aware re-ranking (see `belief_aware`). | The **fused rank score** (at most about 0.0233). It orders results; it is a rank-only fusion value, not a relevance, not a cosine and not comparable across queries. | Cosine similarity where the vector retriever matched the passage; absent for a passage only the lexical retriever found. **This is the relevance signal.** |

- **`mode`** is optional. Omitted, the service default applies: the operator's
  `LCG_PASSAGE_SEARCH_MODE` (see [Configuration](configuration.md#environment-variables)), else `vector`. An unknown or non-string `mode` is an invalid-params error. Callers
  that need plain cosine scores or a strict similarity floor should send `mode: "vector"` **and**
  `belief_aware: false` explicitly: `mode: "vector"` alone is belief-aware by default (since #806),
  which re-orders a derived page or (with `include_superseded`) a superseded passage and sets its
  `score` to just below the passage it ranks under. Sending both also makes them unaffected if the
  service default or `LCG_PASSAGE_BELIEF_AWARE` changes.
- **`belief_aware`** (boolean; default `true` in both modes since #806; omitted or `null` means
  "use the default"): after fusion and
  before truncating to `num_results`, two rules re-rank the candidate set (up to `3 × num_results`).
  A `derived` or `answer` passage that cites a `primary`/`external` note by `[[wikilink]]` (matched
  on that note's `doc_id`, within the same group) ranks below that note's best-ranked passage, so a
  page restating a fact does not outrank its source ([ADR-0752](adr/0752-episode-origin-and-corroboration.md)).
  A passage whose episode is no longer believed (a revision, or a superseded document;
  [ADR-0705](adr/0705-belief-time-separate-from-validity.md),
  [ADR-0707](adr/0707-document-supersession.md)) ranks below its successor. A rule applies only when
  the passage it ranks under is itself in the candidate set. A removed chunk has no successor and a
  document supersession with a future effective instant is still believed, so neither is demoted.
  A demoted passage's `score` is set to just below the passage it ranks under, by a margin of about
  `1e-9` of the score: **the order changes, the `score` is not materially lowered** (ADR-0806 said it
  "is lowered as well"; [ADR-1054](adr/1054-passage-search-excludes-superseded-by-default.md) corrects
  that). Read `belief` to tell a superseded passage from a current one, not `score`. Since #1054 a
  superseded passage is left out of the result unless `include_superseded` is set (below), so the
  stale rule only matters for that opt-in. In `vector` mode the same rules run on the vector ranking
  (`score` stays a cosine otherwise). `belief_aware: false` turns the two rules off and returns the
  first-stage order and scores (cosine order in `vector`; weighted RRF without the rules in
  `hybrid`); it does **not** turn off the superseded exclusion or the `belief` field. The workspace
  switch `LCG_PASSAGE_BELIEF_AWARE` (values in [Configuration](configuration.md#environment-variables)) sets the default for
  requests that omit `belief_aware`; an explicit request value always wins. With the switch off,
  `hybrid` gives weighted RRF without the rules, which is not the pre-#806 hybrid default (rules on).
  A non-boolean value is an invalid-params error. The removed `top_rank_bonus` parameter is no
  longer read: sending it adds an unknown-param `warnings` entry (see
  [Unknown params](#unknown-params-warnings-and-_strict)).
- **`legs`** and **`lexical_score`** (issue #871, additive, hybrid mode only): each hybrid passage
  carries `legs`, which retrievers found it: `dense` (vector only), `lexical` (BM25 only) or
  `both` (at any rank in each list). `dense` and `both` hold exactly when `similarity` is present,
  so `legs: "lexical"` is the documented form of the older "`similarity` is absent" convention.
  In single-query hybrid `lexical_score` is the raw BM25 value when the lexical leg matched, and is
  omitted otherwise. With `queries` (variants), `legs` is the **union** over every query that
  retrieved the passage (`dense` through one query plus `lexical` through another is `both`); the
  vector side counts only candidates at or above `min_score`. `lexical_score` is not set with
  `queries`, because BM25 values from different queries are not comparable. If the full-text
  index is unavailable, hybrid falls back to vector-only and every hit is `dense`. Both fields are
  omitted in `vector` mode, so a vector-mode response is unchanged. A passage that reached the
  result only through an `expand` HyDE variant (a vector-only search) carries no `legs`; a passage
  keeps the `legs` of the first stage list that returned it. `legs` does not change ranking,
  scores or membership.
- **`min_score`** (default: the operator's `LCG_SEARCH_MIN_SCORE`, else 0.5; clamped 0–1) floors
  the *vector retriever's* cosine similarity before fusion, as `min_similarity` does for entity search. A
  passage found only by the lexical retriever is **not** excluded by it, so hybrid mode can still
  return hits for an off-topic query (E15: 25 of 34 off-topic queries, against 13 in `vector`
  mode); use `similarity` and `legs` to tell them apart. This is a deliberate change
  in meaning from `vector` mode, where `min_score` filters the single list. When a request omits
  `min_score` (or sends `null` or a non-number), the operator-configured default applies; an
  explicit number, including `0.0`, always wins. The effective default is reported by
  `knowledge_status` as `search_min_score_default` (additive, top-level, present in every status
  response shape). How `LCG_SEARCH_MIN_SCORE` is validated is in [Configuration](configuration.md#environment-variables).
- **Fallbacks.** A query with no lexical tokens (punctuation or stop words only), or no lexical
  match, returns the vector ranking. If the episode full-text index is missing or inconsistent
  (for example right after an lbug upgrade, before the index is rebuilt) hybrid search silently
  falls back to vector-only, and the service logs one line on stderr per process. Query text is
  reduced to alphanumeric tokens before it reaches the index, so no query can cause a parse error.
- **Filters.** `group_ids` and `origins` ([ADR-0752](adr/0752-episode-origin-and-corroboration.md))
  are applied inside both the lexical and the vector query, so a passage excluded by either cannot
  enter through the other path.
- **`include_superseded`** (boolean; default `false`; omitted or `null` means the default; a
  non-boolean is an invalid-params error; issue #1054,
  [ADR-1054](adr/1054-passage-search-excludes-superseded-by-default.md)). By default a passage whose
  episode is **no longer believed at the query instant** is left out, in `vector`, `hybrid`, the
  staged (`rerank` / `expand`) and `queries` paths alike, and **whatever `belief_aware` says**
  (exclusion is about currency, not ranking; `LCG_PASSAGE_BELIEF_AWARE=off` does not restore it).
  The exclusion runs inside the retrieval query, before `num_results` (and the candidate pool) is
  applied, so a caller still gets up to `num_results` current passages when that many match. A
  passage is not believed when its episode's `superseded_at` is at or before the query instant
  (a revised chunk's old text, `chunk_removed`, `document_superseded`, `document_removed`), or when it
  belongs to a document revision that was written but never committed (ADR-0785). A supersession
  with a **future** `superseded_at` (a scheduled document supersession or retirement, ADR-0707) is
  still believed and is returned, as `current`. With `include_superseded: true` the superseded
  passages come back, each marked `belief: "superseded"` and carrying `superseded_at` (zone-less UTC
  `YYYY-MM-DD HH:MM:SS`), `superseded_by` (the superseding episode's uuid or document's `doc_id`) and
  `supersession_reason`, each only when the episode records it; with `belief_aware` on, a superseded
  passage ranks just below its successor when the successor is in the candidate set. Without
  `belief_aware` the first-stage order stands, so a superseded passage can outrank its successor.
  The probe that takes the nearest neighbours is oversampled tenfold to leave room for the
  exclusion, which mitigates but does not guarantee `num_results` current passages when more than
  about ten times as many superseded rows sit nearer to the query than the current ones.
- **`belief`** (`current` or `superseded`, issue #1054): present on **every** returned passage whose
  episode's supersession state is known, whether or not it was reranked; omitted, never guessed,
  when it is not. A revised chunk keeps its `name`, so the current and the replaced record share
  one: tell them apart by `uuid` and `belief`, not by `name`.
- **Superseded episodes** are no longer returned by default (before #1054 they were, ranked just
  below their successor); pass `include_superseded: true` for the history.

The full-text index also covers an episode's `source` and `source_description`, so a query term in
a file name or description can match. Which mode is better is measured per category on the
retrieval eval (`lcg-passages` is the shipped default; `lcg-passages-raw`,
`lcg-passages-belief`, `lcg-passages-hybrid` and `lcg-passages-hybrid-belief` are opt-in; see
[retrieval-quality-evaluation.md](retrieval-quality-evaluation.md) and
[ADR-0789](adr/0789-hybrid-passage-search-rrf-top-rank-bonus.md)).

### Optional rerank and expansion stages on `knowledge_search_passages` (issue #796)

`knowledge_search_passages` accepts three **optional** parameters. Omit them all and the call behaves
exactly as before (same results, order, response shape and latency).

| Param | Type | Meaning |
|-------|------|---------|
| `rerank` | boolean | Rescore the top candidates with a local cross-encoder, blended with belief and recency. Overrides the workspace default (`LCG_RERANK`, off unless the operator sets it; see [Configuration](configuration.md#environment-variables)). Latency (default model, Core ML, one maintainer machine): about 1.1 s p50 at 25 candidates and 1.9 s at 50 (the default), well over the 150 ms target; p95 not measured. The earlier ~587 ms figure was a Python/MPS run. See ADR-0796. |
| `rerank_candidates` | integer 1–50 | Candidates rescored (default 50, which is also the maximum; the operator can lower the default with `LCG_RERANK_CANDIDATES`). Validated only when a stage runs (`rerank` / `expand` effective for the call), where a non-integer, negative or `null` value is an error; a call that runs no stage ignores it, so the default path is unchanged. An out-of-range integer is clamped to 1–50 and a warning is logged. Results beyond it follow in first-stage order, with no duplicates. |
| `expand` | boolean | Rewrite the query with a local LLM into lexical, semantic and hypothetical-answer variants and RRF-fuse their results (before rerank). Never a default; expected to cost on the order of a second (not yet measured). |

A non-boolean, non-null `rerank`/`expand` is an invalid-params error on every call, including one that would otherwise run no stage; omit the key or send `null` for "not specified". When a stage is requested the response
gains a block for it — `rerank: {applied, candidates, reason?, elapsed_ms?}` and/or
`expansion: {applied, variants, reason?, elapsed_ms?}` (`elapsed_ms` is the stage's wall-clock time, present
when the stage did work) — and the search **never fails** because a stage could not
run: it returns the un-staged results with `applied: false` and a `reason` (`not_configured`,
`unavailable`, `no_candidates`, `no_variants`). Each reranked passage gains `rerank_score` (cross-encoder
logit); `belief` is on every passage (see above), reranked or not. `score` stays the first-stage
score (cosine in `vector` mode, the fused rank score in `hybrid` mode); only the order changes. The
first stage follows the call's `mode` and `belief_aware` (belief-aware is the default since #806; see above), except that a hypothetical-answer
expansion variant is always searched by vector. With `expand: true`, a passage the original query found
keeps the `score` computed against that query; a passage found only by an expansion variant carries that
variant's `score`, and `min_score` is applied to each variant's own query, so such a passage can have a
lower similarity to the user's query than `min_score`. `queries` (#802) compose with the stages: with `rerank` and/or `expand`, the user's own query runs the `queries` weighted-RRF pipeline as its first stage (LLM-expansion variants are single queries, searched as before), and the cross-encoder then reorders the fused result. The `belief_aware` ordering (a superseded passage
below its successor) is applied to each first-stage list, not to the fused result, so with `expand: true`
and **without** `rerank` it is not guaranteed; `expand: true` together with `rerank: true` ranks a
replacement above the note it supersedes when both are among the reranked candidates (`rerank_candidates`). See [Passage rerank and query expansion](configuration.md#passage-rerank-and-query-expansion).

### group_ids semantics: omitted vs. empty

Every read tool that accepts `group_ids`, except `knowledge_walk`, treats an **omitted or `null`
`group_ids` uniformly as "all groups"** (issue #413) — this holds across 11 read tools:
`knowledge_find_entities`, `knowledge_find_relationships`, `knowledge_search_passages`,
`knowledge_list_entities`, `knowledge_list_relationships`, `knowledge_get_entity_neighbors`,
`knowledge_get_entities_by_source`, `knowledge_get_nodes_by_group`, `knowledge_get_edges_by_group`,
`knowledge_get_episodes`, `knowledge_lint`. `knowledge_walk` is the exception: an omitted, `null` or
empty `group_ids` walks the default group only (`["liminis"]`; see the
[omitted-group table](#omitted-group-behaviour-per-method-issue-856)).

**An explicit `group_ids: []` does not mean the same thing on every tool**, and this split is
deliberate, not an inconsistency to be fixed here:

- On `knowledge_find_entities`, `knowledge_find_relationships`, `knowledge_get_nodes_by_group`,
  and `knowledge_get_edges_by_group`, an explicit `group_ids: []` is preserved as "exactly these
  groups" — i.e. **zero rows**, a filter matching nothing.
- On the other seven read tools (`knowledge_search_passages`, `knowledge_list_entities`,
  `knowledge_list_relationships`, `knowledge_get_entity_neighbors`,
  `knowledge_get_entities_by_source`, `knowledge_get_episodes`, `knowledge_lint`), an explicit
  `group_ids: []` collapses to the same behavior as omitting it — **all groups**.

If you need "zero rows" as a filter result, use one of the four tools in the first list, or check
the tool's own `ToolSpec` description in
[`crates/service/src/mcp/tools.rs`](https://github.com/liminisapp/liminis-context-graph/blob/main/crates/service/src/mcp/tools.rs)
before relying on `[]` to mean "nothing" — on the other seven it doesn't.

This section is the single, central statement of that contract; individual tool entries on this
page don't restate it.

### Omitted-group behaviour per method (issue #856)

Many methods treat `group_id` as optional, and "omitted" does not mean the same thing everywhere:
writes fall back to the default group `liminis` (the Liminis app's own graph), most reads span
every group, and some methods refuse. **No default changed** with #856 — this table records what
each method already did. The classes:

- **default group + warning** — an omitted (or `null`/non-string) `group_id` resolves to `liminis`
  and the response carries an [implicit default-group warning](#implicit-default-group-writes).
- **default group** — an omitted group resolves to `liminis`, but the method is a read or an admin
  operation and gets no warning.
- **every group** — an omitted group means all groups.
- **refused** — the group is required; omitting it is an error.
- **not applicable** — the method takes no group (or is addressed by uuid / job id).

| Method | Omitted group means | Notes |
|--------|---------------------|-------|
| `health_check` | not applicable | takes no group |
| `knowledge_status` | not applicable | takes no group |
| `knowledge_capabilities` | not applicable | takes no group; returns the protocol version and feature registry |
| `knowledge_find_entities` | every group | `group_ids` omitted/`null` means all groups; see [group_ids semantics](#group_ids-semantics-omitted-vs-empty) for an explicit `[]` |
| `knowledge_resolve_entity` | default group | `group_id`; resolves by `(group_id, name)` in `liminis` only (read, no warning) |
| `knowledge_find_relationships` | every group | `group_ids` omitted/`null` means all groups; see [group_ids semantics](#group_ids-semantics-omitted-vs-empty) for an explicit `[]` |
| `knowledge_get_episodes` | every group | `group_ids` plus the legacy `group_id` alias are unioned; neither means all groups |
| `knowledge_lint` | every group | `group_ids` / legacy `group_id` scope; neither means all groups |
| `knowledge_get_nodes_by_group` | every group | `group_ids` omitted/`null` means all groups; see [group_ids semantics](#group_ids-semantics-omitted-vs-empty) for an explicit `[]` |
| `knowledge_get_edges_by_group` | every group | `group_ids` omitted/`null` means all groups; see [group_ids semantics](#group_ids-semantics-omitted-vs-empty) for an explicit `[]` |
| `knowledge_get_edges_by_uuids` | not applicable | addressed by edge `uuids`, not by group |
| `knowledge_get_correction_changes` | not applicable | addressed by episode uuid, not by group |
| `knowledge_get_affected_work` | not applicable | addressed by edge uuid, not by group |
| `knowledge_rebuild_status` | not applicable | addressed by `job_id` |
| `knowledge_job_status` | not applicable | addressed by `job_id` (a detached ingest job, #1039) |
| `knowledge_job_cancel` | not applicable | addressed by `job_id`; exempt from the group check (the job's items were checked at submission) |
| `knowledge_search_passages` | every group | `group_ids` omitted/`null` means all groups; see [group_ids semantics](#group_ids-semantics-omitted-vs-empty) for an explicit `[]` |
| `knowledge_list_entities` | every group | `group_ids` omitted/`null` means all groups; see [group_ids semantics](#group_ids-semantics-omitted-vs-empty) for an explicit `[]` |
| `knowledge_list_relationships` | every group | `group_ids` omitted/`null` means all groups; see [group_ids semantics](#group_ids-semantics-omitted-vs-empty) for an explicit `[]` |
| `knowledge_get_entity_neighbors` | every group | `group_ids` omitted/`null` means all groups; see [group_ids semantics](#group_ids-semantics-omitted-vs-empty) for an explicit `[]` |
| `knowledge_entity_context` | every group | `group_ids` omitted/`null` means all groups (a `name` is resolved in the default group instead); an explicit `[]` matches nothing (`found: false`). `name` is resolved in each of `group_ids` in order, or, with none, in the default group, as `knowledge_resolve_entity` does; see [one entity in one call](#one-entity-in-one-call-knowledge_entity_context-issue-1041-feature-entity_context) |
| `knowledge_get_ontology` | default group | `group_id` (blank also means default); read, no warning |
| `knowledge_walk` | default group | `group_ids` omitted means `["liminis"]`; read-style traversal, no warning |
| `knowledge_get_entities_by_source` | every group | `group_ids` omitted/`null` means all groups; see [group_ids semantics](#group_ids-semantics-omitted-vs-empty) for an explicit `[]` |
| `knowledge_validate_corrections` | not applicable | takes no group |
| `knowledge_preview_chunks` | not applicable | takes no group |
| `knowledge_add_episode` | default group + warning | `group_id`; write goes to `liminis` |
| `knowledge_process_chunk` | default group + warning | `group_id`; write goes to `liminis` |
| `knowledge_process_document` | default group + warning | `group_id`; write goes to `liminis` |
| `knowledge_process_batch` | default group | each item's `params.group_id`; an item without one writes to `liminis` (no warning); every item's group is checked against `--writable-groups` before anything is written |
| `knowledge_assert_entity` | default group + warning | `group_id`; write goes to `liminis` |
| `knowledge_assert_relationship` | default group + warning | `group_id`; write goes to `liminis` |
| `knowledge_merge_entities` | default group + warning | `group_id`; write goes to `liminis` |
| `knowledge_add_cross_group_edge` | default group + warning | `group_id` is the edge's own group; `source_group_id` on an endpoint is a pointer, not a default |
| `knowledge_reprocess_entity_types` | default group + warning | `group_id`; write goes to `liminis` |
| `knowledge_reprocess_relation_types` | default group + warning | `group_id`; write goes to `liminis` |
| `knowledge_supersede_document` | refused | `group_id` is required; an omitted one is an error |
| `knowledge_retire_document` | refused | `group_id` is required; an omitted one is an error |
| `knowledge_stamp_origin` | refused | `group_id` is required; an omitted one is an error |
| `knowledge_move_document` | refused | `group_id` is required; an omitted one is an error |
| `knowledge_canonicalize_relations` | refused | `group_id` is required; an omitted one is an error |
| `knowledge_backfill_relation_types` | refused | `group_id` is required; an omitted one is an error |
| `knowledge_backfill_summary_embeddings` | refused | `group_id` is required; an omitted one is an error |
| `knowledge_reembed_missing` | refused | `group_id` is required; an omitted one is an error |
| `knowledge_reload_ontology` | refused | `group_id` is required; an omitted one is an error |
| `knowledge_delete_by_source` | refused | `group_ids` is a required non-empty array; an omitted one is an error (no all-groups delete) |
| `knowledge_delete_chunk_episode` | refused | `group_ids` is a required non-empty array; an omitted one is an error (no all-groups delete) |
| `knowledge_mark_chunk_removed` | refused | `group_ids` is a required non-empty array; an omitted one is an error (no all-groups delete) |
| `knowledge_rebuild_from_wal` | default group | `group_id` (`""` also maps to `liminis`); replays that group's WAL directory; admin, no warning |
| `knowledge_delete_episode` | not applicable | takes `episode_uuid`; the group is looked up from the episode |
| `knowledge_rebind_pointers` | refused | `source_group_id` is required |
| `knowledge_delete_by_group` | refused | `group_ids` is a required non-empty array; an omitted one is an error (no all-groups delete) |
| `knowledge_clear_all` | every group | carries no group; acts on every group present |
| `knowledge_apply_corrections` | every group | carries no group; acts on every group present |
| `knowledge_query_cypher` | not applicable | takes no group |
| `knowledge_recover` | not applicable | takes no group |
| `knowledge_recover_full` | not applicable | takes no group |
| `knowledge_close` | not applicable | takes no group |
| `knowledge_strip_wal_embeddings` | every group | `group_id` omitted means every group's WAL directory; file-level |
| `knowledge_build_indices` | not applicable | takes no group |
| `knowledge_prepare_checkpoint` | not applicable | takes no group |
| `knowledge_dump_wal` | every group | `group_id` omitted means every group's WAL directory; file-level |
| `knowledge_wal_mark_create` | default group | `group_id` (`""` also maps to `liminis`); that group's checkpoints; admin, no warning |
| `knowledge_wal_mark_list` | default group | `group_id` (`""` also maps to `liminis`); that group's checkpoints; admin, no warning |
| `knowledge_wal_mark_delete` | default group | `group_id` (`""` also maps to `liminis`); that group's checkpoints; admin, no warning |

The nine **default group + warning** rows are exactly the defaulting write methods in the
[write allow-list](#per-group-write-allow-list) table ("default group if omitted"). A test keeps
this table, the dispatch classification and the warning behaviour in agreement.

### Implicit default-group writes

When a request to one of the nine defaulting write methods omits `group_id` — or sends `null` or a
non-string — the write still goes to the default group `liminis`, exactly as before, and the
successful response gains an additive `warnings` array:

```json
{"result": {"success": true, "…": "…",
            "warnings": ["group_id omitted; wrote to default group \"liminis\". Third-party writers should pass their own group_id."]}}
```

Where the warning does **not** appear:

- an explicit `group_id` string, including exactly `"liminis"` (a deliberate choice), and
  `group_id: ""` (a distinct group, not the default);
- error responses, `-32004` write refusals, and `Ok({"success": false, …})` soft failures such as
  an unknown `scope` — nothing was written, so there is nothing to warn about;
- reads, `knowledge_walk` and the admin defaulters in the table above;
- daemon-internal writes (WAL replay, auto-heal, degraded-mode recovery), which are not client
  requests.

`dry_run` calls that would have written to the default group do warn, since the fallback occurred.
The `warnings` array is separate from — and does not replace — the existing `warning` object on
`knowledge_process_chunk` (oversized chunk) and `embedding_warning` on `knowledge_assert_entity`.
The same field arrives in the MCP tool result's structured content, over standalone and attached
`--mcp-stdio` alike.

**Guidance for third-party writers.** The default group is the Liminis app's own graph: content
written there is entity-resolved together with the user's notes. A client that is not the Liminis
app should **always pass its own `group_id`**. To enforce that, start the daemon with
`--writable-groups=<your-group>` (or `LCG_WRITABLE_GROUPS`; see [Configuration](configuration.md)
and the [per-group write allow-list](#per-group-write-allow-list)): an omitted `group_id` resolves
to `liminis`, so a write without one is refused unless `liminis` is itself listed — the default
group must be listed to stay writable. See [ADR-0742](adr/0742-per-group-write-allow-list.md).

### Time: event time vs ingest time (`reference_time`, `ingested_at`)

The graph keeps two separately stored clocks, so a record can be both *old in the world* and
*new to the graph* — a months-old conversation ingested today, or a document chunk dated by its
content rather than its file mtime.

| Clock | Key | Set by | Meaning |
|---|---|---|---|
| **Event time** | `reference_time` (request) → `valid_at` / `created_at` (stored) | the caller; defaults to *now* | When the content happened. `knowledge_process_chunk` validates it as RFC-3339 and writes it to the episode's `created_at` and `valid_at` and to the `created_at` of the entities and edges it extracts; time-ordered reads (episode ordering, paging cursors) key on it. |
| **Ingest time** | `ingested_at` (response only) | the service clock — **never caller-supplied** | When this service first wrote the record. |

`ingested_at` is on episodes, entities and edges, in the same timestamp format and timezone
convention as `created_at` (`YYYY-MM-DD HH:MM:SS` on reads). It is an additive key: it appears on
every read that returns these records (`knowledge_get_episodes`; `find_entities`,
`resolve_entity`, `list_entities`, `get_nodes_by_group`, `get_entities_by_source`,
`get_entity_neighbors`; `find_relationships`, `list_relationships`, `get_edges_by_group`,
`get_edges_by_uuids`) and is accepted in the `fields` projection of `get_episodes` and
`list_entities`. Any `ingested_at` passed in a request is ignored.

- **First write wins.** The value is set once. A later episode that matches or updates an existing
  entity or edge, `knowledge_merge_entities` (the surviving entity keeps its own value), and
  re-asserting an existing entity or edge do not change it. A record re-created under a new uuid by
  a correction (`same_as`, endpoint rewrite) carries the original edge's `ingested_at`: the graph
  learned that fact when it was first written.
- **Direct assertions** (`assert_entity`, `assert_relationship`) get the service clock at the call,
  independent of any `valid_at` supplied.
- **Replay never restamps.** `knowledge_rebuild_from_wal`, WAL-tail and startup recovery,
  checkpoint restore and `knowledge_dump_wal` compaction all carry the recorded value through.
- `created_at` / `valid_at` mean exactly what they did before. (Edge reads still leave `created_at`
  empty, as before; only `ingested_at` was added.)

**Upgrading an existing graph.** Records written before this feature have no stored ingest time, so
on the first start of an upgraded service each one is backfilled once, from the best available
signal, in this order:

1. the `ts` of the WAL entry that created the record (the first native `CREATE` line for its uuid
   under the group WAL directories) — a true ingest time;
2. otherwise the record's own `created_at`.

Signal 2 is **approximate**: for a record written before this feature, `created_at` was the
event time, so a backfilled value can predate the real ingest. It is used where the WAL no longer
holds a creating line — typically after `knowledge_dump_wal` compaction (a dumped line's `ts` is
the compaction time, which says nothing about when the record was learned, so it is never used) or
after WAL files were pruned. The backfill is idempotent and never rewrites a record that already
has an ingest time. See [ADR-0673](adr/0673-ingest-time-separate-from-event-time.md).

### Edge fields: provenance vs endpoint mentions (issue #960, feature `edge_provenance_descriptions`)

| Fields | Meaning |
|---|---|
| `episodes` / `episode_source_descriptions` | **Provenance**: the episode or episodes that produced the edge. |
| `episode_uuids` / `source_descriptions` | **Endpoint mentions, not provenance**: episodes that mention either endpoint entity ([ADR-0012](adr/0012-edge-episode-via-entity-traversal.md)). |

To show where a fact came from, read `episodes` and `episode_source_descriptions`. Never use
`episode_uuids` / `source_descriptions` for that: they list every episode that mentions the source or
the target, whether or not it said anything about this relationship.

`knowledge_list_relationships` and `knowledge_get_entity_neighbors` return both provenance fields on
every edge that has a producing episode:

- `episode_source_descriptions[i]` is the `source_description` of `episodes[i]`. The arrays have the
  same length, one entry per `episodes` entry (a repeated episode repeats its entry).
- An episode that no longer exists, or has no `source_description`, gives `""`, so the arrays stay
  aligned. A superseded episode that is still stored keeps its description.
- Only the episodes in `episodes` are looked up, never the endpoints' episodes.
- An edge with no producing episode (a direct assertion, or a legacy row) carries neither key.
  `episode_source_descriptions` is never an empty array.
- `episode_uuids` and `source_descriptions` are **opt-in since #1033**: omitted unless
  `include: ["endpoint_mentions"]` (see [Lean reads](#lean-reads-capped-entity-mentions-opt-in-endpoint-mentions-fields-issue-1033-feature-lean_reads)),
  and then unchanged. The feature string `edge_provenance_descriptions` lets a client detect the
  provenance fields.

### Belief time: corrections supersede, they do not delete (issue #705)

Alongside event time and ingest time (above) the graph records **when it stopped believing**
something. Belief is *transaction time*; it is deliberately separate from validity
(`valid_at` / `invalid_at`, the world's clock). When a document is corrected, the removed fact was
never true, so no supersession path ever writes `valid_at` or `invalid_at`: **correction ends belief
and leaves validity alone.** See [ADR-0705](adr/0705-belief-time-separate-from-validity.md).

**Corrections.** Resubmitting a `chunk_id` with changed content to `knowledge_process_chunk` supersedes that chunk's
earlier live episodes **in the same `group_id`**, at the new episode's ingest time, and only once the
new ingest has fully succeeded. (A resubmission identical to the chunk's live episode is a no-op
instead; see **Unchanged resubmission** below.) A failed re-ingest leaves the old episode live. The result gains
`superseded_episode_uuids`. Nothing is deleted. The same `chunk_id` in another group is never touched.
`knowledge_add_episode` never supersedes (its `name` is free-form).

A revision supersedes only episodes `knowledge_process_chunk` can attribute to itself (issue #292,
[ADR-0292](adr/0292-chunk-ingest-never-supersedes-unattributed-episodes.md)). Every episode records
which write path produced it (`Episodic.write_path`: `chunk` for `knowledge_process_chunk`, `episode`
for `knowledge_add_episode` and every other path; not returned by episode reads). A live same-named
episode written by another path — for example a `knowledge_add_episode` whose `name` equals a
`chunk_id` and whose `source_description` mirrors `"{source_file}:{chunk_id}"` — is **left alone**:
it stays live, the call still succeeds as a normal ingest, a `WARN` naming its UUID and
`source_description` is logged, and the result gains `left_alone_episode_uuids` (present only when
non-empty). **Legacy exposure:** episodes written before the marker existed (NULL `write_path`) are
still treated as the chunk's own, so a pre-upgrade `knowledge_add_episode` row whose `name` equals a
`chunk_id` can still be superseded; so can rows written by raw Cypher or other writers that leave the
column NULL. The explicit by-name operations (`knowledge_mark_chunk_removed`,
`knowledge_delete_chunk_episode`) are unchanged and still act on every same-named episode.

**Unchanged resubmission (issue #858, `unchanged_noop`).** Before any embedding or LLM call,
`knowledge_process_chunk` looks up the live episode for `(group_id, chunk_id)`. If it is identical to
the request, the call writes nothing (no episode, entity, edge, supersession or WAL record), makes
no embedder or extractor call, and returns
`{"success": true, "status": "unchanged", "chunk_id", "source_file", "episode_uuid": <existing>}`.
The ingest counters (`nodes_extracted`, `superseded_episode_uuids`, …) and any oversize `warning` are
absent. Clients therefore no longer need their own content-hash ledgers for chunk re-syncs; a
resubmission of everything on each sync costs nothing for the chunks that did not change.
"Identical" means all of: `chunk_text` byte-for-byte (no trimming or line-ending folding, as in
document mode); `attributes` equal as JSON (key order is irrelevant; missing means `{}`); `origin`
(a legacy NULL is `primary`); `source_file`; `doc_id` (omitted means none); and `reference_time`,
compared as an instant only when you pass one, so an omitted `reference_time` is never a difference.
`knowledge_process_chunk` has no `title` parameter; `source_file` is its analogue. Any difference
takes the supersede path above, unchanged. The shortcut does **not** apply when: `supersede` is
`false` or `same_revision_episode_uuids` is given (a multi-unit revision); more than one live
episode exists for the `chunk_id`; a live same-named episode was written by another path
(`knowledge_add_episode`, document mode); the live episode has a pending (future-effective) document supersession; another
`knowledge_process_chunk` or `knowledge_mark_chunk_removed` call for the same `(group_id,
chunk_id)` is in flight (the ordinary path then orders the two, so a revert is never lost to an
earlier edit still extracting; an *identical* in-flight `knowledge_process_chunk` is joined instead,
see below); or no live episode exists (never ingested, superseded, or removed
with `knowledge_mark_chunk_removed`). With a `doc_id`, the "one document has one origin" refusal
applies to a no-op as to an ingest. A malformed request is rejected as always, never
reported as `unchanged`. A change of extractor, model or ontology does not by itself re-extract an
identical chunk: change the chunk or use the reprocess operations. Discover support with the
`unchanged_noop` entry in `knowledge_capabilities` `features`. See
[ADR-0858](adr/0858-unchanged-chunk-resubmission-noop.md).

#### Deadline (`deadline_ms`, issue #914)

`knowledge_process_chunk` and `knowledge_process_document` accept an optional **`deadline_ms`**: a
positive integer number of milliseconds (feature `process_deadline`). Zero, negatives, floats and
non-numbers are rejected with the usual `-32000` validation error before any work. Omitted, nothing
changes. The clock starts when the service has validated the request (not when it was queued behind
another on the same connection), so client and service clocks do not matter.

- **Within the deadline:** the request runs normally and its result carries no deadline field.
- **Deadline passes before commit starts:** the request is abandoned at its next cancellation point
  (the same points as [cancel-on-disconnect](#connections-concurrency-and-timeouts-issue-861),
  including waiting for the group write lock) and returns error code **`-32006`**:

  ```json
  {"error": {"code": -32006,
             "message": "deadline exceeded before commit (phase: extract); nothing was written",
             "data": {"reason": "deadline_exceeded", "phase": "extract", "committed": false}}}
  ```

  For `knowledge_process_chunk` **nothing was written** (no episode, entity, edge or WAL record), so
  retrying is safe. `phase` is the last phase reached: `embed`, `extract` (through resolution and
  dedup), `awaiting_write_lock` (queued behind another writer), or `awaiting_inflight` (a joined
  request still waiting, below). Progress frames sent earlier stay valid; the terminal line is this
  error. For `knowledge_process_document`, `data` also has `"partial": true` and `phase` is
  `chunked` or `extracting` (the `committing` progress frame is only sent once the revision commit
  has begun, after the last cancellation check, so it never appears here): the call did not
  complete and nothing is superseded or retired. The units it already extracted stay in the graph as
  **pending** rows (never believed), and **resubmitting the same document resumes** (feature
  `document_resume_partial`, [ADR-0998](adr/0998-resume-partial-document-ingest.md)): `data` also
  carries `units_done` (units now in the graph on behalf of this call, adopted plus extracted, all of
  which a retry can adopt) and `units_remaining` (units still to extract). Keep retrying while
  `units_done` grows between attempts; a retry whose `units_done` did not grow made no progress, and
  more retries will not help. A retry **adopts** a pending unit, with no extractor call, only when the
  unit text and chunk hash, its rendered context (title, source path, origin, heading path, document
  map), the ontology in force, the extraction model, the embedding identity, the `attributes`, a
  client-supplied `reference_time` and the service release are all unchanged; anything else is
  extracted again. The commit then **reclaims** the pending rows of earlier attempts it did not adopt
  (deleted with the edges and entities only they supported), so `knowledge_status` counts match a
  single clean ingest. The success result reports `units_adopted` and `units_reclaimed`, and the
  `chunked` progress frame's `units_to_extract` counts only units that will actually be extracted,
  with `units_adopted` beside it.
- **Deadline passes once the commit has started:** the commit finishes (it is never interrupted)
  and the success result carries `"deadline_exceeded": true`: the write is complete, but later than
  you asked. The key is absent when the deadline was met, and on an `unchanged` no-op, which returns
  before any cancellation point.
- A request that is disconnected as well is reported as the cancellation it is; shutdown still
  cancels as before.
- **Late notice.** A deadline is noticed at cancellation points, so a request can overrun it by up to
  the time between two points. Three waits have no point at all: the per-document lock of
  `knowledge_process_document`, the unchanged-check read lock, and an LLM call already in flight
  between points. A provider may still bill for a request it had already received.

See [ADR-0914](adr/0914-process-deadline-and-inflight-join.md). Both tools list `deadline_ms` in
their MCP input schemas; over attached MCP the parameter and the `error.data` pass through unchanged.

#### Joining a duplicate in-flight request (issue #914)

A `knowledge_process_chunk` that arrives for a `(group_id, chunk_id)` which already has a request in
flight with **identical content** (feature `chunk_join_inflight`) does not extract again. It waits for
the first request and returns the same result with **`"joined": true`**; the extractor is called
once. "Identical" is the comparison of an unchanged resubmission (above) applied between the two
requests: `chunk_text`, `attributes`, `origin`, `source_file`, `doc_id` and `reference_time` (both
omitted, or the same explicit instant). The joined result has its own `duration_seconds` (including
the wait) and its own `deadline_exceeded` / `warning`; the first request's result has no `joined` key.

- **Not joined:** different content, a different group, `supersede: false`,
  `same_revision_episode_uuids`, `knowledge_mark_chunk_removed`, `knowledge_process_document`, and a
  request that arrives while a *differing* request for the same chunk is also in flight. These behave
  as before, so commit-instant ordering still decides them.
- **If the first request is cancelled** (its client disconnects, its `deadline_ms` passes, or it
  panics) the joined request is **not** cancelled with it. It is re-elected: one waiting request
  becomes the new first request and extracts, and the others join that one. Each still ends in
  success and exactly one live episode results. The cancelled request's partial extraction is
  discarded.
- **If the first request fails** for another reason, joined requests receive the same error (same
  code and `data`); they do not retry.
- **A joined request's own `deadline_ms` and disconnect** apply only to it (`deadline_exceeded` with
  phase `awaiting_inflight`, or dropped); the first request carries on.
- A joined request with a `_progress_token` receives heartbeats (so an idle read timeout does not drop
  it) but not the `embed` / `extract` / `commit` frames, which belong to the first request's
  connection. Shutdown cancels joined requests too.

This supersedes the earlier statement that two identical resubmissions arriving together both extract.
See [ADR-0914](adr/0914-process-deadline-and-inflight-join.md).

To submit one chunk as several calls under one `chunk_id`, send `supersede: false` on every unit but
the last, and pass the earlier units' `episode_uuid`s as `same_revision_episode_uuids` on the last:
they stay live, the older episodes are superseded. **Record a chunk as ingested only after the call
succeeds** — a client that records it first will never resend a failed correction.

**Removal.** `knowledge_mark_chunk_removed {chunk_id, group_ids}` records that a chunk no longer
exists in its document: its live episodes are superseded with reason `chunk_removed`, and nothing is
deleted. `group_ids` is required and non-empty, as for the delete. It returns
`{superseded_count, superseded_uuids, superseded_at}` and is idempotent (a repeat reports 0).
`knowledge_delete_chunk_episode` is unchanged and still destroys the episodes — use it only for
explicit deletion. After a heading rename, ingest the renamed chunks first, then report the old ids
removed; no fact present in both revisions is unbelieved at any instant.

**Episode fields.** Episodes gain `superseded_at` (null while live), `superseded_by` (the superseding
episode, absent for `chunk_removed`), `superseded_by_kind` (`episode`) and `supersession_reason`
(`revision`, `chunk_removed`). They appear on `knowledge_get_episodes` only when set and are accepted
in its `fields` projection. `get_episodes` still returns superseded episodes by default;
`search_passages` no longer does (#1054: it leaves them out unless `include_superseded: true`, and
then marks each with `belief` and these fields).

**Edge provenance.** Each extracted edge records the episode that produced it. That is
`producing_episode_uuids` in the `belief` object below, also returned as `episodes` (with
`episode_source_descriptions`; see [Edge fields](#edge-fields-provenance-vs-endpoint-mentions-issue-960-feature-edge_provenance_descriptions)) —
**not** the `episode_uuids` field on edge reads (opt-in since #1033), which remains the either-endpoint inference (episodes mentioning the source or target) and is
not evidence for that specific relationship. Edges with no producing episode carry a `warrant`
(`assertion` for `knowledge_assert_relationship`, `cross_group` for `knowledge_add_cross_group_edge`)
and are believed until retracted. An extracted edge's `valid_at_source` is `text` when the extractor
read the date from the text and `reference_time` when it defaulted. A direct assertion never
overwrites an extracted edge's fact; it creates a separate edge.

**Reading belief.** `knowledge_find_relationships`, `knowledge_list_relationships`,
`knowledge_get_entity_neighbors`, `knowledge_get_edges_by_group` and `knowledge_get_edges_by_uuids`
accept two optional parameters:

| Parameter | Meaning |
|---|---|
| `believed_only` (boolean) | Drop edges the graph did not believe at `as_of` (default now). |
| `as_of` (RFC 3339) | Evaluate belief at this time. Implies `believed_only` unless that is explicitly `false`, which annotates without filtering. |

Either one adds a `belief` object to each edge: `state` (`believed`, `superseded`, `legacy`,
`support_deleted`, `not_yet_ingested`), `believed`, `producing_episode_uuids`, and `warrant` /
`valid_at_source` when set. An edge is believed at `t` iff it was ingested at or before `t` and either
carries a warrant or has at least one producing episode not superseded at or before `t`; a fact is
therefore believed on `[T1, T2)` when ingested at `T1` and superseded at `T2`, and stays believed
while any one live source still states it. Capped reads (`find_relationships`,
`list_relationships`, `get_entity_neighbors`) over-fetch and filter afterwards, so a filtered read can
return fewer than `num_results`. **Without these parameters every read is unchanged** and includes
superseded edges — making belief the default is a later, documented change.

**Legacy edges.** An edge with neither a producing episode nor a warrant predates this feature. It is
treated as believed and reported as `legacy`; `knowledge_status` returns `legacy_edge_count`. They
cannot be soundly backfilled (endpoint co-occurrence is not provenance, #404), so re-ingest legacy
graphs. Separately, an edge whose producing episodes were all hard-deleted
(`knowledge_delete_episode`, `delete_by_source`, `delete_chunk_episode`) is `support_deleted` and
unbelieved at every time.

### Reviewing a correction: what changed, and what was written under the old belief (issue #706)

Ending belief is half the job. After a correction you also want to see what it changed, and review
work that may have leaned on the fact you dropped. Both reads below are **read-only** (no `valid_at` /
`invalid_at`, no WAL entry, no schema change) and give the same answers after a rebuild. See
[ADR-0706](adr/0706-correction-diff-and-affected-work-reads.md).

The workflow: find the superseded episode (`knowledge_get_episodes` shows `superseded_at`,
`superseded_by` and `supersession_reason`), run the changed-facts read, then run the affected-work
read on each dropped fact.

**`knowledge_get_correction_changes {episode_uuid}`** (MCP `read`). Compares a superseded episode with
its direct superseder (E1 → E2 even if E2 was later superseded by E3):

| Field | Meaning |
|---|---|
| `status` | `superseded`, or `not_superseded` (nothing to compare; both lists empty) |
| `episode` | `uuid`, `name`, `group_id`, `ingested_at`, `superseded_at`, `reason` |
| `replacement` | `{superseded_by, unit_episode_uuids}`, or `null` for `chunk_removed` (no replacement exists) |
| `removed` / `added` (+ `*_count`) | Facts the old episode supports that the replacement does not / the replacement supports that the old episode does not, each with `uuid`, `source_node_uuid`, `target_node_uuid`, `name`, `fact`, `episodes`. Each `removed` fact also carries `still_believed`: `true` when another live episode outside the replacement still supports the edge, so it left the replacement but is not dropped from belief (`knowledge_get_affected_work` on it returns `open`). An `added` fact means only that the old episode did not support it: it may already have been believed through another live episode before the correction |

A fact present on both sides appears on neither. Two edges are the same fact when they share source
entity, target entity, relation name and fact text, so a **reworded fact is one removal plus one
addition**. For a chunk ingested as several units, the replacement side is the whole revision, not only
its final unit; the units are recovered from episodes of the same group and `name`, so a free-form
`knowledge_add_episode` episode that reuses a chunk id as its name in that window is swept in. A heading
rename supersedes one chunk and creates another, so a per-episode diff shows only removals for the old
chunk — a whole-document diff needs document identity (#707).

**`knowledge_get_affected_work {edge_uuid}`** (MCP `read`). For an edge no longer believed, lists the
episodes ingested inside its belief interval `[start, end)` that mention either endpoint entity,
ordered by ingest time:

| Field | Meaning |
|---|---|
| `interval.state` | `closed` (candidates returned), `open` (still believed; affected work is not defined), `no_record` (`cause`: `legacy` or `support_deleted`) or `not_defined` (`cause`: `warranted`) |
| `interval.start` / `end` | Microsecond RFC 3339; `end` is when the last producing episode was superseded. `derived_from_surviving_support` is true when some producers were hard-deleted and ignored |
| `basis` | Always `entity_overlap` |
| `candidates` (+ `count`) | `uuid`, `name`, `ingested_at`, `source_description`, `matched_entity_uuids` |

**Candidates are not dependents.** The list is built from entity overlap, not recorded dependence, so
review it rather than treating it as proof the work used the fact. The window is half-open (an episode
ingested at exactly the superseding instant is outside it), the fact's own producing episodes and the
units of the revision that superseded them are excluded, and the list is neither ranked nor truncated — a hub entity over a long window returns many
episodes. Any state other than `closed` returns no candidates *and says why*, so an empty list never
means "nothing affected" by accident. Both reads take a uuid, derive the group from the record, and
return an error for a missing or unknown uuid.

### Document supersession: a new document replaces an old one (issue #707)

A document is sometimes *replaced* rather than edited — last year's decision record superseded by a
new one. That is a relation between two documents, and it differs from a correction in one way: the
old decision **was true** until it was replaced. So the old facts stop being *believed* when the
supersession is recorded, but are reported as *in force* until the date the new document took
effect. The two axes stay separate. See [ADR-0707](adr/0707-document-supersession.md).

**Document identity.** `knowledge_process_chunk` and `knowledge_add_episode` accept an optional
`doc_id`: the stable identity of the logical document an episode came from, unique within its
`group_id` (path-valued today). It is stored on the episode and returned by `knowledge_get_episodes`
when set. It is never defaulted from `source_file`; an episode without one cannot take part in
supersession, and omitting it changes nothing for existing callers. Graphs written before this
release have none — re-ingest them.

**Recording a supersession.** `knowledge_supersede_document {group_id, superseding_doc_id,
superseded_doc_id, effective_at}` (write scope) records "A supersedes B, effective `effective_at`"
within one group. `effective_at` is an RFC 3339 timestamp **with a timezone offset**; it may be in the
past (the retroactive case) or the future. Supersession is always explicit — the graph never infers it
from topic similarity. The call:

- writes one durable record per superseded document (a document has at most one superseding
  document; express successive replacement as a chain), and
- supersedes B's live episodes in that group with `superseded_by_kind` `document`, reason
  `document_superseded`, `superseded_by` A's `doc_id`, at the service-clock recording instant — or at
  `effective_at` when that is later, so a decision with a future effective date stays believed and in
  force until then. A correction to B's chunk before that date still ends belief at the correction.

It returns `{success, already_recorded, group_id, superseding_doc_id, superseded_doc_id,
effective_at, recorded_at, superseded_count, superseded_uuids}`. Episodes of B ingested *after* the
recording are not marked. Facts A also asserts stay believed through A's own episode. A recorded
supersession is not undone by later corrections to A.

It is rejected with no side effects (nothing written, WAL untouched) when A and B are the same
document, when either is unknown in the group (no episode carries that `doc_id`), when the relation
would form a cycle, when `effective_at` has no timezone, or when B is already superseded by a
*different* document or effective date. Recording the identical relation again is a no-op
(`already_recorded: true`). `valid_at` / `invalid_at` are never written. The record is in the WAL, is
carried by dump compaction and checkpoint restore, and is removed by `knowledge_delete_by_group`.

**Retiring a whole document (issue #859).** `knowledge_retire_document {group_id, doc_id, effective_at?,
origin?}` (write scope) says "this document no longer exists and nothing replaces it". It supersedes
every live episode of `doc_id` in `group_id` with reason `document_removed` (no superseding document,
no durable record beyond the episodes). Nothing is deleted: the episodes and the edges they produced
stay readable as history, `knowledge_get_episodes` lists them as superseded with reason
`document_removed`, `valid_at` / `invalid_at` are never written, and belief-filtered reads stop
returning facts supported only by them. A fact another live document also asserts stays believed
through that document's episode. `effective_at` is an RFC 3339 timestamp **with a timezone offset**
and, as for `knowledge_supersede_document`, a future value keeps the facts believed and in force until
then. Belief ends at `max(recorded, effective_at)`, so a *past* `effective_at` behaves as "removed
now" — without a record there is no retroactive "in force until" date. `origin` follows
`knowledge_mark_chunk_removed`: a `derived` or `answer` retirement of a `primary` / `external`
document is refused (`origin_conflict:`).

It returns `{success, group_id, doc_id, superseded_count, superseded_uuids, superseded_at,
effective_at, existing_retirement_at}` (`superseded_at` is `null` when nothing was retired;
`effective_at` echoes the request, or `null`). It is **idempotent**: a document with no live episode
(already retired, or already superseded by another document) reports `superseded_count: 0`, changes
nothing and writes nothing to the WAL; an earlier reason (`chunk_removed`, `document_superseded`) is
never overwritten. On such a no-op `existing_retirement_at` carries the instant the document's
retirement is, or was scheduled to be, in effect (`null` otherwise), so a caller can see why nothing
changed. A **pending** (future-dated) retirement can be moved *earlier* by retiring again with an
earlier or omitted `effective_at` (belief then ends at the earlier instant); a later or equal one is
a no-op, and nothing is ever moved later. A pending retirement does not shield the document from
correction: re-ingesting a chunk or the document with new content supersedes the old episodes at the
correction, exactly as for a pending document supersession, so the old and the corrected fact are
never both believed. While a retire waits for the write lock it registers each of the document's
chunks as in flight ([ADR-0858](adr/0858-unchanged-chunk-resubmission-noop.md)), so a concurrent identical
`knowledge_process_chunk` cannot return `unchanged` and then have its episode retired underneath it. An unknown
`doc_id`, an omitted `group_id` or an `effective_at` with no timezone is rejected with no side
effects. Episodes ingested under the same `doc_id` *after* retirement are live as usual; there is no
un-retire. The statement is uuid-keyed and fixed-valued, so WAL replay, dump compaction and checkpoint
restore reproduce the retired state. See [ADR-0859](adr/0859-retire-document-and-orphan-reporting.md).

**Reading it.** On opted-in relationship reads (`believed_only` / `as_of`, above) the `belief` object
gains:

| Field | Meaning |
|---|---|
| `in_force` | Whether the fact was in force at the evaluated time, **independently of `believed`**. `false` once the superseding document's effective date has been reached; `true` otherwise; `null` for a fact that was corrected (it was never true, so it makes no validity claim). An edge is in force while any producing episode is. |
| `supersession` | Present once the fact's producing episodes are all superseded; not time-dependent, so it classifies the fact from any read. `cause` is `corrected` (revision or chunk removal), `document_superseded` or `document_removed`. `document_superseded` also carries `superseded_by_document`, `in_force_until` (the effective date) and `recorded_at`; `document_removed` carries `in_force_until` (equal to `superseded_at`). `superseded_at` is when belief ended. |

So between the effective date and the recording date an as-of read shows the old fact `believed` with
`in_force: false` — the graph had not yet learned otherwise. Believed-only filtering is unchanged: it
filters on belief, not on being in force, and there is no in-force-only filter yet.

### Document mode: send the whole document, the server does the diff (issue #785)

`knowledge_process_chunk` makes you chunk a document yourself and tell the server what changed. A
section you stop sending stays believed for ever, a heading rename orphans the chunk ids under it,
every chunk you resend is re-extracted, and the extractor never sees the document's title or the
chunk's heading path. `knowledge_process_document` removes all four costs: you send the **whole
document** every time, and each call is a **completeness claim** — "this is document `doc_id`, in
full". See [ADR-0785](adr/0785-document-mode-revisions-and-commit-boundary.md).

| Param | |
|---|---|
| `doc_id` | **Required.** The document's identity within the group; every call diffs against this document's last committed revision. |
| `content` | **Required.** The whole document (markdown; other text is chunked best-effort). |
| `group_id` | Default `liminis`. |
| `title`, `source_path` | Given to the extractor as context and recorded on the revision; `source_path` (or `doc_id`) prefixes each episode's `source_description`. |
| `origin` | As for `knowledge_process_chunk` (issue #752); applies to every episode, and a different origin for a known `doc_id` is refused with `origin_conflict:`. |
| `effective_at` | Recorded on the revision only — never `valid_at`, never belief time. |
| `reference_time` | Extraction reference time, as in chunk mode; defaults to now. |
| `attributes` | JSON object recorded on the revision record and on every episode the call extracts. An unchanged section's episodes are not rewritten, so they keep the `attributes` they were extracted with; the latest revision record holds the document's current value. |

**What the server does.** It chunks the document by section (a heading plus its body up to the
next heading of any level; text before the first heading is the preamble), splitting a section over
`LCG_DOCUMENT_CHUNK_MAX_CHARS` into units. It then matches each section against the previous
revision by the hash of its exact text: **unchanged sections are skipped without extraction**, so
re-sending an identical document with the same metadata makes zero extraction calls and writes
nothing (`status: "unchanged"`). Moving a section is free. Editing a section re-extracts only that section. Renaming a
heading re-extracts only the section whose heading line changed, never its subsections, because the
new heading can change how the body reads. Each extraction receives a `<DOCUMENT_CONTEXT>` block
(title, source path, origin, the section's heading path and a document map) marked as context, not
source text. Facts are cited only to their own section's episode.

**Commit.** New and changed sections are written *pending*. Only when every one of them has
succeeded does one commit step supersede the changed sections' old episodes (reason `revision`) and
retire the sections that are gone (reason `chunk_removed`); you never send removals. **A failed or
cancelled call retires nothing**: the previous revision stays fully believed, and its pending
episodes are never believed (they read `not_yet_ingested` on belief reads). Retry with the same
content and the diff runs against the last *committed* revision, **and the retry resumes**: it
adopts the pending units the abandoned attempt already extracted instead of extracting them again,
and the commit reclaims the pending rows it did not adopt (feature `document_resume_partial`, see
[Deadline](#deadline-deadline_ms-issue-914), [ADR-0998](adr/0998-resume-partial-document-ingest.md)). The first document-mode ingest of a
`doc_id` also supersedes that document's live chunk-mode episodes. Concurrent calls for one
document are serialized.

**Response.**

| Field | |
|---|---|
| `status` | `committed`, or `unchanged` for a byte-identical resubmission with the same `title`, `source_path`, `effective_at` and `attributes`. Identical content with different metadata commits a new revision with zero extraction calls, which records the new metadata and changes no belief. So does identical content whose stored spans are behind the latest revision (a crash cut the previous commit's re-stamps): the resend re-stamps them. |
| `revision_id`, `previous_revision_id`, `committed_at`, `chunker_version` | The server-minted revision and its predecessor. |
| `extraction_calls` | Units extracted by this call (0 when nothing changed; adopted units are not extracted). |
| `units_adopted` | Units taken over from an earlier abandoned attempt's pending episodes, with no extractor call (#998). `0` on a first-time ingest and on `unchanged`. |
| `units_reclaimed` | Pending episodes of earlier abandoned attempts that this commit reclaimed: deleted with the edges and entities only they supported (#998). `0` when there were none and on `unchanged`. |
| `chunks[]` | Per section: `index`, `name` (stable across revisions), `heading_path`, `byte_start`, `byte_end`, `content_hash`, `classification` (`added` / `changed` / `unchanged`), `units`, `episode_uuids`, `previous_episode_uuids`. |
| `removed[]` | Sections gone from the document: `name`, `heading_path`, `episode_uuids`. |
| `superseded_episode_uuids`, `retired_episode_uuids` | Superseded with `revision`, retired with `chunk_removed`. |
| `mode_transition_superseded_episode_uuids`, `stale_superseded_episode_uuids` | Chunk-mode episodes of the document replaced on transition (matched by `doc_id`, or, with no `doc_id`, by a `source_file` equal to this `doc_id`; see the [integrator guide](integrator-guide.md#ingest-update-retire-delete), #1055); overlap left by an interrupted earlier commit, repaired now. |
| `nodes_extracted`, `edges_extracted`, `duration_seconds` | Totals. |
| `edges_dropped_unresolvable`, `edges_dropped_self_loop`, `edges_reclassified_unclassified`, `edges_swapped`, `edges_signature_mismatch`, `edges_literal_object`, `edges_literal_repointed`, `edges_literal_misattached`, `edges_group_collapsed`, `edges_group_flagged`, `edges_suspected_misattachment`, `entities_reclassified_unclassified`, `entities_dropped_malformed`, `entities_dropped_source_id`, `edges_dropped_malformed`, `edges_endpoint_duplicate_tie` | The per-extraction counters `knowledge_process_chunk` reports, with the same names and meanings, each **summed over the units this call extracted** (#976). Always present: `0` when nothing was extracted, including a `status: unchanged` resubmission. Unchanged chunks are not extracted and contribute nothing. |
| `dedup_paths` | Object with the same keys as `knowledge_process_chunk`'s `dedup_paths` (`exact_name`, `embedding_merge`, `short_name`, `short_name_document`, `alias`, …), each summed over the extracted units. Every key is always present. |

The non-counter fields of the chunk result (`dropped_edges`, `warning`, `joined`,
`left_alone_episode_uuids`) are not surfaced on the document result, and `chunks[]` carries no
per-chunk counters. A counter added to the chunk result's `dedup_paths` later is summed here
automatically.

Disconnecting cancels the call before its commit step
(see [Connections, concurrency and timeouts](#connections-concurrency-and-timeouts-issue-861)).
With `_progress_token`, progress lines stream before the result: `{"type":"progress","phase":
"chunked"|"extracting"|"committing", "chunk_index", "chunk_count", "classification", "unit",
"units", "extracted", "total"}`. The `chunked` frame also carries `units_to_extract` (the units that
will actually be extracted) and `units_adopted` (those taken from an earlier attempt). While a call that sent a token is otherwise silent (an extraction
slower than about 10 s), the service also writes `{"type":"progress","phase":"heartbeat"}` about
every 10 s, a frame without the document fields above; ignore unknown `phase` values. Without the
token no frame is sent.

**Episode fields.** A document-mode episode read by `knowledge_get_episodes` also carries
`revision_id`, `revision_committed_at` (absent while pending), `byte_start` / `byte_end` (its span
in the content of revision `revision_id`: `content[byte_start..byte_end]` is the episode's text),
`heading_path` and `chunk_hash`. A live episode always names the latest committed revision: an
unchanged section is not re-extracted, but each commit re-stamps its episodes with the new
`revision_id`, span and `heading_path`, so the span is valid against the document you last sent. A
superseded episode keeps the span of the last revision it was live in. Episodes from every other path carry none of these, so chunk-mode reads are unchanged.
Its `write_path` is `document`, so a chunk-mode revise of the same name never touches it.

**Limits.** A document over the size cap is refused with `document_too_large` before any work,
and is never truncated: the cap is the operator setting `LCG_DOCUMENT_MAX_BYTES`, in UTF-8 bytes
(default 2 MiB; grammar and startup validation in
[Configuration](configuration.md#environment-variables); see also
[ADR-0862](adr/0862-document-max-bytes-strict-2mib-default.md)). The message names the cap and the
variable. A document exactly at the cap is accepted. An empty, whitespace-only or headings-only document is refused
with `empty_document`. To retire a whole document use `knowledge_retire_document` (or
`knowledge_supersede_document` when a successor exists); for one chunk use
`knowledge_mark_chunk_removed`; to destroy the record use `knowledge_delete_by_source`.

**`knowledge_preview_chunks`** (read scope) takes `content` and returns exactly the chunking
`knowledge_process_document` would use — `chunks[]` with `heading_path`, `byte_start`, `byte_end`,
`content_hash`, `char_count` and each unit's span, plus `document_map` — touching neither the graph
nor the WAL. A client never needs its own chunker.

**Cut-over.** A client moving from its own chunker to document mode sees each section re-extracted
once (different boundaries are a new revision). The change is additive under ADR-0705 and visible
through `knowledge_get_correction_changes`; section names are stable from then on.

### Parallel extraction and ordered batches (issue #1006, feature `ordered_ingest`)

Extraction (the LLM call) reads no graph state; resolution and commit do. So LCG extracts several
units at once but resolves and commits them **one at a time, in order**, and the graph is exactly
the one a serial run builds ([ADR-1006](adr/1006-ordered-extraction-pipeline.md)).

- **`knowledge_process_document`** takes an optional `extraction_concurrency` (N): how many of the
  document's units extract at once. Default: the operator's `LCG_EXTRACTION_CONCURRENCY` (see
  [Configuration](configuration.md#environment-variables)), else 4; clamped to 1–32. Units commit in document order, `units_done` and the `extracting` progress frames count a
  unit only once it is committed, and at a deadline any extraction that finished but was not yet
  committed is discarded (a retry extracts it again; committed units are adopted, ADR-0998).
- **`knowledge_process_batch`** (write scope, streams) takes `items: [{kind, params}]`, where
  `kind` is `"document"` or `"chunk"` and `params` is exactly what `knowledge_process_document` or
  `knowledge_process_chunk` takes, plus batch-level `extraction_concurrency` (one budget shared by
  every item's units) and `deadline_ms`; an item that sets either gets a per-item error. At most
  1,000 items. Extractions run up to N at once across items; items commit in list order.
  - The result has one entry per item, in order: `{index, kind, status, result?, error?,
    blocked_by_item?}` with `status` `ok`, `error`, `blocked` or `not_run`, plus `counts`,
    `success` (every item `ok`), `extraction_concurrency` and `duration_seconds`.
  - A failing item does not stop the others, except that a later item it conflicts with is
    `blocked` (nothing of it is written, transitively). Items conflict on the same `chunk_id`, and
    a document item conflicts with every item of its `doc_id`; two chunk items that only share a
    `doc_id` do not.
  - A deadline is reported in the result (`deadline_exceeded: true`), not as an error: committed
    items are `ok`, the item in progress is `error` (its committed document units stay pending
    for adoption), unstarted items are `not_run`.
  - Progress: with a `_progress_token`, one `{"phase":"item","index","kind","status","done",
    "total"}` frame per item as it completes, in list order.
  - Chunk items do not join an in-flight duplicate resubmission (`chunk_join_inflight`, ADR-0914).

**Host contract.** The ordered method gives the N = 1 graph for the same list, absent other
concurrent writers. N separate connections do not: with #1005 they create no exact-name
duplicates, but resolution then follows completion order (ADR-0029). Keep everything that targets
the same document or `chunk_id` serial — ingest, `knowledge_supersede_document`, unlink
(`knowledge_delete_by_source`, `knowledge_delete_chunk_episode`) and
`knowledge_mark_chunk_removed` — or put same-key ingests in one batch. Recommended N is 4 (the
sidecar pools are 4, ADR-0039/0042); for an HTTP extraction endpoint use its own limit. A call at
N does roughly N times the extraction work per second up to that limit, so the same `deadline_ms`
covers about N times as many units; above the backend's capacity extra N only queues.

### Detached batches (issue #1039, feature `detached_batch`)

A connected `knowledge_process_batch` lives on its connection: a disconnect cancels it before commit
([ADR-0861](adr/0861-process-chunk-progress-and-cancel-on-disconnect.md)), so the client holds one
socket open for the whole run. With **`detach: true`** the call instead validates the whole request
exactly as before (items, groups against `--writable-groups`, the 1,000-item and `deadline_ms`
limits), returns `{"job_id": "ij-…", "total": N}` at once and runs the batch in the background. A
disconnect does not cancel it. Without `detach` nothing changes. A refused request (bad items, a
group outside `--writable-groups`, too many items) comes back as today's error and issues no
`job_id`. A detached call does not stream: `_progress_token` is ignored.

The job runs the same body as a connected batch (ingest, ordering and commit are unchanged), so the
same list builds the same graph, and its final result equals the connected result.

**`knowledge_job_status`** (read scope; params `job_id`, optional `cursor` and `num_results`):

| Field | Meaning |
|---|---|
| `state` | `running`, `completed` (the run ended; items may still have failed, see `counts`, or hit the deadline), `cancelled` (stopped by `knowledge_job_cancel` or shutdown before every item finished) or `failed` (the job task itself died; `error` says so). |
| `total`, `counts`, `extraction_concurrency` | As in the batch result. `counts` tallies every entry released so far, not just this page. |
| `items` | Entries completed so far, in list order and in the batch result's shape. An entry appears once items `0..=index` all have an outcome, and never changes after that. |
| `next_cursor` | Present while more entries are released than this page holds **or** the job still runs. Pass it as `cursor` to continue; entries are returned exactly once, in order. Absent once a finished job's last entry has been returned. |
| `success`, `duration_seconds`, `deadline_exceeded` | Present once finished, with the connected result's meaning. |
| `started_at`, `elapsed_seconds`, `cancel_requested` | Timing, and whether a cancel was asked for. |

A page is cut at an entry boundary when it would pass `LCG_RESPONSE_MAX_BYTES`; use `next_cursor`.
Poll cheaply by passing the last `next_cursor`: only new entries come back.

**`knowledge_job_cancel`** (write scope, but it only stops work already authorised at submission;
param `job_id`) cancels as a disconnect does for a connected batch: a commit in flight finishes,
started but uncommitted items end as errors, unstarted items are `not_run`, nothing half-committed
is left and committed items stay. It returns `{job_id, state, cancel_requested}` and is idempotent:
on a finished job it returns the final `state` with `cancel_requested: false`. Cancelling is not
instant: the reply on a running job is `state: "running"`, `cancel_requested: true`, and the job
keeps the one-job slot until a commit in flight has finished. A `detach: true` call sent in that
window is refused with `ingest_job_running` naming the cancelled job, so poll `knowledge_job_status`
until `state` is not `running` before resubmitting.

**Errors.**

| Condition | Error |
|---|---|
| A detached job is already running | `-32000`, `data: {"reason": "ingest_job_running", "job_id": "<running id>"}` |
| `job_id` malformed, never issued, or expired from the retention window | `-32602` (`invalid_params`) |
| `job_id` issued by an earlier service process (the job was lost to a restart) | `-32000`, `data: {"reason": "job_not_found", "job_id", "service_started_at"}`: resubmit the batch |
| `cursor` malformed, or minted for another job | `-32602`, `data.reason: "invalid_cursor"` |

**Limits and lifetime.**

- At most **one running detached job per service**, not per group: commits serialise on one write
  lock and one embedded database whatever the group, one batch can span groups, and the extractor
  pool is shared. A connected batch may still run alongside it (its commits just queue on the write
  lock, and the N = 1 graph guarantee already assumes no other writer commits meanwhile).
- Finished job records are kept in memory for **1 hour** and at most the **last 16**. After that
  the id is invalid-params, not `job_not_found`. A record holds up to 1,000 entries (full item
  results), so budget for about 16 × 1,000 results.
- A job is **not persisted** and not written to the WAL. A service restart loses it (the host sees
  `job_not_found`), but everything it committed is durable. Resubmit the same batch: committed
  document units are adopted ([ADR-0998](adr/0998-resume-partial-document-ingest.md)) and unchanged
  documents are no-ops (#858), so only the work that was not done is redone.
- Detach needs a daemon that outlives the client. Over `--connect` the attached MCP server forwards
  `detach` to the daemon unchanged. A **standalone** `--mcp-stdio` process is the session and exits
  with it, so it refuses `detach: true` with `-32602` (`detach_needs_socket_service`). The
  `knowledge_job_status` / `knowledge_job_cancel` tools exist there but have nothing to report.
- Shutdown cancels the job (its token descends from the service's shutdown token) and waits for an
  in-flight commit before the database closes.
- `knowledge_job_status` and `knowledge_job_cancel` answer while the service is degraded; they do
  not touch the database.

See [ADR-1039](adr/1039-detached-ingest-jobs.md), and the integrator recipe in
[Syncing a large corpus](integrator-guide.md#syncing-a-large-corpus-detached-batch-poll-resubmit).

### Episode origin: derived pages never corroborate themselves (issue #752)

Systems that keep an "LLM wiki" write agent-authored summary, topic and synthesis pages back into the
same notebook that holds the human's notes. Indexed like any other note, such a page returns a fact
the agent *derived* from note A as a second, apparently independent episode supporting it: support
counts inflate, retrieval re-reads the agent's own pages as evidence, and an error in a page
propagates. **Origin** is the field that lets a client say which is which. See
[ADR-0752](adr/0752-episode-origin-and-corroboration.md).

**Vocabulary.** `knowledge_process_chunk` and `knowledge_add_episode` accept an optional `origin`:

| Origin | Meaning | Counts as corroboration |
|---|---|---|
| `primary` | a human-written note (**the default**) | yes |
| `external` | clipped or imported third-party material | yes |
| `derived` | an agent-written page or a consolidation | no |
| `answer` | a filed Q&A response | no |

The set is closed: any other value is rejected before anything is written (no episode, no WAL entry),
with an error naming the allowed values. An episode with no `origin` is `primary`, so a client that
never sends the field sees no change. The value is stored on the episode, written to the WAL, carried
by dump compaction, and restored by `knowledge_rebuild_from_wal`. A WAL written before this feature
replays with every episode `primary`. `knowledge_get_episodes` reports the origin of an episode that
has one, and `knowledge_search_passages` reports it on every passage (`primary` when none was
recorded).

> **Origin is a claim, not an authenticated attribute.** LCG records and enforces what the caller
> declares; it does not detect a misdeclared origin.

**Support, not a head count.** Relationship and entity reads (`knowledge_find_relationships`,
`knowledge_find_entities`) carry two additive fields:

```json
"support": {"primary": 2, "external": 1, "derived": 3, "answer": 0},
"corroboration": 3
```

`support` counts **distinct source documents** per origin: a `doc_id` is one document, however many
chunks it was split into, and an episode with no `doc_id` counts as its own document. `corroboration`
is `primary + external`; a `derived` or `answer` episode is a *citation* (it stays linked for
provenance) and never adds to it. Counts are over episodes that are live now (the belief/search
predicate: not superseded and not part of an uncommitted document revision), so a corrected
episode stops contributing and a pending document revision does not count until it commits. On
`knowledge_find_relationships`, when a belief query (`as_of`) is given, liveness (for both
`support` and the `origins` filter) is evaluated at that `as_of` instant instead, so it agrees
with the `belief` block. For a relationship, `support` is derived from the edge's producing `episodes` and
those of its **same-fact siblings** — edges with the same endpoints and relation name. (Ingest does
not deduplicate edges, [ADR-0705](adr/0705-belief-time-separate-from-validity.md), so a page that
restates a fact produces a second edge; the grouping happens at read time.) It never comes from the
either-endpoint `episode_uuids` inference. Supply a `doc_id` for notes split into chunks: without one,
each chunk counts as a separate document.

**Filtering.** `knowledge_find_relationships`, `knowledge_find_entities` and
`knowledge_search_passages` accept `origins`, a non-empty array drawn from the vocabulary; an empty
list or unknown value is rejected. A relationship matches if one of *its own* live producing episodes
has a listed origin, an entity if one of its live mentioning episodes does, a passage if its episode
does. Asserted facts, entities with no episode at all, and pre-#705 edges count as `primary`. Omitted,
nothing changes. `origins: ["primary", "external"]` is what an agent should send while refreshing its
own page. The filter runs after retrieval (relationships and entities over-fetch ×3; passages
oversample the nearest-neighbour probe; in hybrid mode the filter also runs inside the full-text query), so a selective filter can return fewer than `num_results`.

**Derived content never overrides primary content.** A `derived` or `answer` submission:

- never rewrites the summary of, or merges by embedding or LLM verdict into, an entity that has a live
  `primary` or `external` mention. An exact or identical-normalized name match still *links* the
  episode to the entity (provenance) but leaves its summary alone; an embedding or judged match keeps
  the extracted entity separate. An entity with no mentioning episode (`knowledge_assert_entity`) is not
  protected. The guard is best-effort against a concurrent primary ingest (the ADR-0029 trade-off).
  A commit-time rebind ([ADR-1005](adr/1005-commit-time-exact-name-re-resolution.md)) applies the
  same guard to the entity it binds to.
- never invalidates a fact: ingest does not do that for any origin, so a derived page saying
  "X uses MySQL" is stored as its own derived-only fact beside the primary "X uses Postgres", which
  stays valid and believed. The conflict is visible: the new fact has `corroboration: 0` and is
  excluded by `origins: ["primary", "external"]`.
- is **refused** — error message prefixed `origin_conflict:`, code `-32000`, nothing written, no WAL
  entry — when it would end belief in a `primary` or `external` episode: a `knowledge_process_chunk`
  whose `chunk_id` has a live primary or external episode (whatever `supersede` says); a
  `knowledge_mark_chunk_removed` with `origin: "derived"` or `"answer"` on such a chunk (the removal
  path takes an optional `origin`; omitted means `primary`); or a `knowledge_supersede_document` whose
  superseding document is derived and whose superseded document is primary or external. Primary
  content may supersede derived content freely by `chunk_id` revision (no `doc_id` involved) or by
  `knowledge_supersede_document`.
- is refused when its `doc_id` already carries a different origin: one document has one origin. This
  applies in both directions, so a `primary` submission cannot take over a `derived` `doc_id` by reusing
  it. To replace an agent-written document with a human-written one, use a new `doc_id` and
  `knowledge_supersede_document`, or re-stamp the old document with `knowledge_stamp_origin`.

A rebuild cannot re-open a protected fact: these decisions are baked into the statements the WAL
records.

**`knowledge_stamp_origin`** (admin scope) stamps origin onto *existing* episodes, for a graph that
predates the field and so reads entirely `primary`. It re-extracts nothing and calls no LLM or
embedder.

```json
{"group_id": "liminis", "dry_run": true, "rules": [
  {"origin": "derived", "source_path_prefix": "wiki/"},
  {"origin": "derived", "attributes_kind": "knowledge"}
]}
```

Rules are evaluated in order and the first match wins; each needs at least one selector, and selectors
within a rule are ANDed. `source_path_prefix` matches the start of the episode's `source_description`
(`<source_file>:<chunk_id>`); `attributes_kind` matches `attributes.kind` exactly. An episode with a
`doc_id` pulls in the rest of its document, and rules that would give one document two origins are
refused. The reply is `{success, dry_run, group_id, matched, changed, unchanged, changes:
[{uuid, doc_id, from, to}], truncated}` (`changes` is capped at 200; the counts are exact).
`dry_run: true` writes nothing. A repeat run changes nothing and writes no WAL entry. The stamp is
fixed-valued per episode, so it survives rebuild and overlapping tail replay. It is not retroactive:
supersessions and invalidations already made are not revisited. Episodes with
`attributes.kind = "knowledge"` are **not** treated as derived until you stamp them.

**Operating an LLM wiki.** Send `origin: "derived"` (and a `doc_id`) for every page the agent writes
and `"external"` for clipped material; leave notes unmarked. Search with
`origins: ["primary", "external"]` while the agent refreshes a page. To adopt this on an existing
notebook, run `knowledge_stamp_origin` as a dry run, check `changes`, then run it for real.

### Moving a document: `knowledge_move_document` (issue #903)

A rename or a folder move changes a document's path, not its words. Removing the document and
ingesting it again under the new path would extract every fact a second time at full LLM cost.
`knowledge_move_document` (`write` scope; feature string `move_document`;
[ADR-0903](adr/0903-move-document-rekey.md)) instead **re-keys the document's existing episodes**:
no extractor, LLM or embedder call, and entities, relationships, embeddings and belief history stay
exactly as they are.

```json
{"group_id": "liminis", "moves": [
  {"from": {"doc_id": "meetings/standup.md", "source_path": "meetings/standup.md"},
   "to":   {"doc_id": "archive/standup.md",  "source_path": "archive/standup.md"},
   "chunk_id_prefix": {"from": "meetings/standup.md::", "to": "archive/standup.md::"}}
]}
```

| Parameter | Meaning |
|---|---|
| `group_id` | Required. A missing one is an error (see the omitted-group table). |
| `moves` | Required, non-empty array. One item is a single move; many are one batch. |
| `moves[].from` / `to` | `{doc_id?, source_path?}`. Name a `doc_id`, a source path, or both, and the **same kinds on both sides**. A document with no `doc_id` is moved by source path alone. With both kinds, an episode must match both. Only the named identities are rewritten, so a consumer whose `doc_id` and path differ passes both. |
| `moves[].chunk_id_prefix` | Optional `{from, to}`. Chunk ids (episode `name` / `chunk_id`) that start with `from` are rewritten; without it chunk ids are left as they are. Document-mode chunk ids (`<doc_id>::<hex>`) are opaque keys, so leaving them is safe; pass the prefix when your chunk ids embed the path (`<file>::<heading-path>::<n>`) and you want search to cite the new one. |
| `dry_run` | `true` validates and reports; writes nothing to the graph or the WAL. |

**What changes.** On every episode of the document: `doc_id`, the stored source file (`source_file`),
`source_description` (recomposed as `<source_file>:<chunk_id>`), and with a prefix the chunk id.
The document's `DocRevision` rows (so the next `knowledge_process_document` at the new `doc_id`
finds its baseline and does not re-extract) and its document-supersession records, on both sides, are
re-keyed too. A document is *identified* by its live episodes, but its superseded revisions are
history that belongs to it and move with it, so `knowledge_delete_by_source` on the old path finds
nothing and `knowledge_lint` citations of earlier revisions name the new identity. Search, the find
methods, `knowledge_status`, `knowledge_lint` (`stale_derived_page`) and citations read the stored
fields, so they report the new path at once, with no rebuild.

**What does not change.** Origin: a move never re-evaluates it. If the new location implies a
different origin, call `knowledge_stamp_origin` afterwards. Other documents' `attributes.links`
entries that point at the moved `doc_id` are *not* rewritten; re-send the pages that link to it.

**Refusals.** Everything is validated against the state before the batch, under the per-document
locks and the write lock, before the first write. If any move is refused, **nothing is applied and
nothing is written to the WAL**; the error (message prefixed `move_refused:`, code `-32000`) names each
offending move by index with one of these codes, and carries them as structured data:
`error.data` is `{"reason": "move_refused", "refusals": [{"index": 1, "code": "unknown_source",
"message": "…"}, …]}` (over MCP it is the same `data` on the tool error).

| Code | Meaning |
|---|---|
| `unknown_source` | The old identity matches no live episode in the group. Re-sending a move that was already applied is refused this way. |
| `occupied_destination` | The destination is not empty and something under it is live: a live episode at the new `doc_id`, at the new source path, or under the rewritten chunk-id prefix. **That is a merge, not a move, and is always refused.** |
| `cross_group` | The old identity has live episodes only in a different group. Moves never cross groups. |
| `destination_has_history` | The destination is not empty, but nothing under it is live: retired or superseded episodes at the new `doc_id`, path or chunk-id prefix, a `DocRevision` row (a hard delete keeps them), or a `DocSupersession` record for the new `doc_id` on either side (as the superseded or the superseding document), or an episode whose `superseded_by` names it. Moving into it would merge two histories. |
| `chunk_id_collision` | Two moves of one batch would rewrite into the same chunk id. (A chunk id that already exists is an `occupied_destination` or `destination_has_history`, since it is under the destination.) |
| `identical` | `from` and `to` are the same identity. |
| `duplicate_source`, `duplicate_destination` | Two moves in the batch name the same source or destination. |
| `destination_is_source` | A move's destination is another move's source: chains and swaps are not supported; issue separate calls. |

An empty `moves` array and mismatched `from` / `to` kinds are request errors.

**The destination must be empty.** A move's destination has to have **no episodes and no document state of any kind** in the group: no episode of any liveness (live, superseded or retired) at the new `doc_id`, at the new source path, or under the rewritten chunk-id prefix; no `DocRevision` row and no `DocSupersession` record for the new `doc_id`, on either side; and no episode whose `superseded_by` names it. The moving document's own rows do not count. A `doc_id`-only move of a document whose source file is its `doc_id` (document mode with no `source_path`) also stores the new `doc_id` as its source file, so that string counts as a destination path too. Anything live in the way is `occupied_destination`; anything else is `destination_has_history`. "Live" is the same test `knowledge_delete_by_source` uses, so a document between `knowledge_retire_document(effective_at: <future>)` and that date is still live. The check is the same whether the move names a `doc_id`, a path or both, and a failure to read the database is an error, never a refusal. **Clearing a destination:** `knowledge_delete_by_source` removes the *episodes* at a source path, which clears an `occupied_destination` / path-level `destination_has_history`; it does **not** remove a `doc_id`'s `DocRevision` rows or `DocSupersession` records (a hard delete keeps them). A `doc_id` that has any of that cannot be used as a move destination: pick a different `doc_id`.

**Reply.** `{success, dry_run, group_id, moved, episodes_rekeyed, moves: [{from, to, episodes,
chunk_ids_rewritten}]}`. `episodes` counts episodes; `chunk_ids_rewritten` counts distinct chunk ids
(the units of one split chunk are several episodes that share one chunk id). There is no per-episode
list, because a folder rename covers hundreds of documents.

**Durability and atomicity.** Each episode is one fixed-valued, uuid-keyed `SET`, flushed as one WAL
chunk, so a rebuild from the WAL, a dump and an overlapping tail replay give the same graph (the same
approach as `knowledge_stamp_origin`). A batch is applied after full validation **in one database
transaction**: if anything fails part-way, the transaction is rolled back and nothing is logged, so
neither the graph nor the WAL has a trace of the move, and re-sending the same batch simply works. (A
graph whose full-text index is stale fails the whole move with an index error rather than
half-applying it; rebuild the indexes and retry.)

**Concurrent ingest.** A move takes the per-document locks that `knowledge_process_document` holds, so
it waits for an ingest of the same `doc_id` (source or destination) and the two never interleave.
`knowledge_process_chunk` takes no document lock, so the move instead waits, for up to 30 seconds, for
any in-flight chunk call of the moving chunks to finish; if one is still running it fails with
nothing changed and the caller retries. The moving chunks are registered as in flight for the whole
call, so an identical resubmission that arrives meanwhile is not answered `unchanged` and then moved
away. A chunk ingest *into the destination* that is still extracting when the move runs cannot be
detected in chunk mode (its chunk id is not known yet): send moves while the affected notes are not
being ingested. The same gap exists for a move that names only a destination *path* (no `doc_id`): the
`doc_id` a document ingest will use at that path is not known, so no document lock covers it, and a
`knowledge_process_document` that is still extracting into that path when the move commits is not
detected. Both documents then share the source path, and `knowledge_delete_by_source` on it deletes
both. A move that names the destination `doc_id` is covered by the lock.

### Query variants: `knowledge_search_passages` `queries` (issue #802)

`knowledge_search_passages` takes one required `query`. A question that *describes* a thing instead of
naming it shares few words with the note that answers it, so a direct search can come back thin. The
caller, usually an LLM agent, can write rewrites of its own question and pass them as the optional
**`queries`** array. LCG adds no model call of its own: the variants are the caller's.

```json
{"query": "Whose sign-off lets someone get around the rule covering new-hire induction?",
 "queries": ["onboarding policy exception approver",
             "onboarding policy",
             "The policy exception approver for onboarding is a named person."]}
```

Good variants are keywords the note itself would use, a likely name for the thing described, and a
one-sentence hypothetical answer. Use them when a direct search came back thin or the question
describes something rather than naming it.

**Guidance for callers.**

- **Keep the named entities.** Every variant must keep the question's named entities (people, projects,
  policies, suppliers) and rephrase only the rest. A variant that drops the entity ("supplier uptime
  guarantee percentage" for a question about Lumen Core's supplier) matches every company's note for that
  attribute equally and pulls the right note down.
- **No placeholders.** Do not send template answers such as `[supplier name]`, `[Name]` or `X%`; they add
  a noise token that matches no note.
- **Use variants where they help.** They help most for described-not-named lookups and for exact passage
  lookups. Do not send them for multi-part questions whose entities are already explicit: on the v2
  eval these lose to the plain search (see below).

**Known regression.** On the v2 retrieval eval, with the committed fixture, variants lower multi-hop
nDCG@10 by 0.062 [-0.107, -0.026] (vector) and 0.059 [-0.097, -0.027] (hybrid) against the same config
without variants, while raising passage-lookup nDCG@10 by about 0.11 and, in hybrid mode, paraphrase by
0.082 [+0.017, +0.153]. Overall the difference is within noise. `queries` is opt-in, so callers that do not
send it are unaffected. The cause and the planned mitigation are in
[ADR-0802](adr/0802-caller-supplied-query-variants-weighted-rrf.md).

**Validation** (an error naming the broken rule; nothing is silently truncated):

| Rule | Value |
|---|---|
| Shape | an array of strings; absent, `null` and `[]` all mean "no variants" |
| Count | at most **5** |
| Each entry | non-empty after trimming whitespace |
| Total length | at most **2000** Unicode scalar values (`chars()`) across the trimmed entries |

Variants are trimmed; `query` is not. A trimmed variant equal (case-sensitive) to `query` as sent
or to an earlier variant is dropped before searching, so repeating a phrase never boosts a result. `query` is
compared verbatim: if it carries surrounding whitespace, a variant equal to its trimmed text is not dropped and
is searched as a near-identical second query, so send `query` without stray whitespace.

**Execution.** `[query, ...queries]` are embedded in one batched query-role call. Each query then runs the
request's **whole retrieval pipeline**, concurrently and each on its own connection: the same `mode`
(`vector`, or `hybrid` with BM25 + vector fused per query, so a variant's keywords reach BM25), `group_ids`,
`origins`, probe size and `min_score`. `group_ids` and `origins` therefore bind every query: a variant can never
surface a passage from a group or origin that would be excluded for `query`. The `min_score` cosine floor binds
each query's **vector** list only; in `hybrid` mode a variant's BM25 hits are not subject to it (as in
single-query hybrid), so a variant keyword can add a lexical-only passage whose cosine is below `min_score`. The per-query rankings are then fused with weighted Reciprocal Rank Fusion
(`weight / (rank + 60)`, UUID tie-break): `query` weighs **2** (`PRIMARY_QUERY_WEIGHT`, the qmd choice) and the
variants **share a total weight of 1** (`VARIANT_BUDGET_WEIGHT`, split equally: 1 each for one variant, 0.2
each for five). However many variants there are, `query` keeps at least **2/3** of the weight, so variants
widen the candidate set but together can never outvote the primary query. Belief-aware ranking (`belief_aware`;
on by default in both modes since #806; `belief_aware: false` opts out) runs **once, on the fused candidates**, never per variant. The superseded exclusion (`include_superseded`, #1054) runs inside every query's retrieval, before fusion, so a dropped passage is in no leg's `matched_queries` or `legs`. The first
`num_results` of the result are returned.

**Response.** With `queries`, every passage also carries **`matched_queries`**: ascending indices into the
*caller's* `[query, ...queries]` of the queries that retrieved it (0 is `query`; a dropped duplicate's index is
simply absent). `score` is the **fused rank score** (rank-ordered, so it stays monotone through belief
demotion), and `similarity` is the best cosine across the vector legs that matched the passage (absent for a
lexical-only hit), exactly as in hybrid mode. `min_score` floors each query's vector list before fusion.
In hybrid mode each passage also carries `legs`, the union of the legs over every query that retrieved it
(see [Hybrid passage search](#hybrid-passage-search-knowledge_search_passages-issue-789)); `lexical_score` is not
set with `queries`.
Without `queries` (or with `[]` / `null`) the response is byte-for-byte what it was before: no
`matched_queries` key.

Why a fixed variant budget: with one weight per variant, five variants outweighed `query` 5 : 2, and on the v2
retrieval eval that cost 0.046 overall nDCG@10
([ADR-0802](adr/0802-caller-supplied-query-variants-weighted-rrf.md)). `queries` compose with
`rerank`: the cross-encoder reorders the fused candidates (see
[Optional rerank and expansion stages](#optional-rerank-and-expansion-stages-on-knowledge_search_passages-issue-796)).

### Notebook health: `knowledge_lint` (issue #755)

Wiki-style notebooks need a health pass — contradictions, stale agent-written pages, thinly
supported facts, orphans, missing links. Doing it by having an LLM re-read the notes is slow,
nondeterministic and grows with the notebook. LCG already holds the structure (belief time,
document supersession, episode origin), so `knowledge_lint` answers the same questions as graph
queries: **no LLM call, no embedding-model call, read-only, deterministic**. It reports; it never
merges, edits, deletes or suggests a fix — that stays with the caller. `read` scope, `ReadOnly` for
`--writable-groups`.

**Request** (all optional):

| Parameter | Meaning |
|---|---|
| `group_ids` / `group_id` | Groups to lint, as `knowledge_get_episodes`. Omitted ⇒ every group; every finding states its `group_id`. A group that does not exist is an empty report, not an error. |
| `categories` | Subset of the six below (default all). An unselected category costs no work and is absent from `summary`. |
| `limit` | Findings per page, `1..=500` (default 50). |
| `cursor` | Opaque keyset cursor; pass back `next_cursor` until it is `null`. Bound to the groups, categories, thresholds and single-valued set it was issued for; replaying it against another query fails with `invalid cursor: …`. |
| `single_valued_relations` | Relation names (matched against a fact's `name` or `relation_type`, trimmed and case-insensitive) that hold at most one target per source, e.g. `["lives_in"]`. Needed for `contradiction`. |
| `near_duplicate_threshold` | Similarity in `(0, 1]` at or above which two entities are a candidate merge. Default `0.9`. |
| `min_mentions` | Distinct documents that must mention an entity before it is reported as lacking a page. Default `3`. |

Invalid input (unknown category, `limit` outside `1..=500`, threshold outside `(0, 1]`,
`min_mentions < 1`, malformed cursor) is rejected with the usual `-32000` before any work is done.

**Response**: `{findings, count, next_cursor, summary, effective}`. `next_cursor` is always present
(`null` on the last page). `effective` echoes the categories, `limit`, `near_duplicate_threshold`,
`min_mentions` and normalised `single_valued_relations` that were used. `summary` is computed over
the **whole scope on every call**, so it is identical on every page of one report and its counts
equal the findings you page through:

```json
{"summary": {"categories": {
   "weak_support": {"status": "ok", "count": 12},
   "contradiction": {"status": "unavailable", "count": 0, "reason": "no_single_valued_relations"},
   "near_duplicate_entity": {"status": "ok", "count": 3, "skipped_blocks": 0}},
  "total": 15}}
```

`unavailable` (with a `reason`) means the category could not be evaluated; it is not the same as
`ok` with count `0`, and it is not counted as healthy. Findings are ordered by category (the fixed
order below), then by `id`. The response carries no timestamp: an unchanged graph returns
byte-identical output.

**A finding**: `{id, category, group_id, reason, details, citations}`. `details` holds the numbers
behind the decision. `citations` carries sorted lists — `episodes` (uuids), `documents` (`doc_id`s;
an episode without one is cited by episode only), `entities` (`{uuid, name}`) and `facts`
(`{uuid, source, target, relation}` with endpoint names) — each capped at 25 with a `*_total`
beside it, enough to open the cited notes and check the claim.

**Stable ids.** `id` is the SHA-256 of the category, the group and the identities of the subject
items (stored uuids, `doc_id`s and the designation) — never of the time of the run, the page
position or the row order. It is unchanged by unrelated ingests, a WAL rebuild or a checkpoint
restore, and a finding that disappears and later reappears carries the same id, so an app can track
and dismiss findings over time. LCG stores nothing about findings. A finding whose subject changes
(a contradiction side replaced; a document re-ingested under new fact uuids) is a new finding.

| Category | `reason` | What it reports |
|---|---|---|
| `contradiction` | `single_valued_conflict` | Two currently-believed facts with the same source and a relation you designated single-valued, but different targets. One finding per pair of targets; sibling edges to one target form one side. `details.sides` carries each side's `support`. `unavailable` (`no_single_valued_relations`) without a designation. |
| `stale_derived_page` | `lost_corroboration` | A document made only of `derived` episodes that restates a fact whose primary/external support has since been corrected (`corrected`), removed (`removed`), had its document superseded (`document_superseded`) or otherwise superseded, so nothing live backs it any more. One finding per document; `details` has `affected_facts` / `total_facts` and the formerly supporting episodes with their cause. |
| `weak_support` | `derived_only`, `single_source` | A believed fact with zero, or exactly one, corroborating (primary + external) source documents. `details.support` is the per-origin breakdown. Facts with no producing episode (asserted, cross-group, legacy) are `primary` and are not reported. |
| `orphan_entity` | `support_lost`, `never_supported` | An entity with no live mention and no believed relationship. `support_lost` cites the superseded episodes that once mentioned it. |
| `near_duplicate_entity` | `similar_name` | Two entities of the same group and kind whose normalised names (lowercase, punctuation stripped, tokens sorted) have a Levenshtein ratio at or above the threshold. Each pair appears once, ordered by uuid. `details.score` is the name score; `details.embedding_cosine` is the cosine of the stored `name_embedding`s when both exist (informative only — never a gate, and no embedding is computed). |
| `unlinked_mention` | `unlinked_mention`, `missing_page` | A document that mentions an entity with a page but does not link to it; or an entity mentioned by at least `min_mentions` documents that has no page. See the convention below. |

**Stale pages and corrections.** Detection reads supersession state at the time of the call, so a
correction (ADR-0705) or document supersession (ADR-0707) is reflected as soon as it is recorded,
with no re-ingest of the derived page. LCG does not record which note a derived page was written
from; the relation is inferred through shared facts using the same-fact key of
[ADR-0752](adr/0752-episode-origin-and-corroboration.md). A fact that never had primary support is
`weak_support`, not stale. A corroborating episode that was hard-deleted has no readable origin and
is ignored.

**Contradictions are deliberately narrow.** LCG stores no contradiction signal (ingest never
invalidates one fact because of another), and without an LLM the only non-noisy deterministic rule
is the single-valued-relation one. "X is in Berlin" against "X moved to Paris" under different
relations is out of reach.

**The page/link convention (`unlinked_mention`).** LCG does not model notebook pages or links, so
the category reads a convention in episode `attributes` (ADR-0528), parsed only when the category is
selected and never by text matching:

- `{"page_for": "<entity uuid or name>"}` on any live episode makes that episode's document the
  entity's page (a uuid is exact; a name must match one entity in the group, case-insensitively).
  The episode must carry a `doc_id`: `links` entries are `doc_id`s, so a doc-less page could never be
  linked to and its declaration is ignored.
- `{"links": ["<doc_id>", …]}` on any live episode opts its document into link tracking (an empty
  array counts); the union over its live episodes is its outgoing link set.

The category is `unavailable` — reason `no_page_data` or `no_link_data` — until the scope carries
both keys somewhere. Whether the notes app writes this convention is for the app to agree.

**Cost model.** Because counts are exact on every call, each call is a full pass over the selected
categories: chunked, uuid-keyed scans (no content, no embeddings) into memory, then pure analysis;
the cursor only selects which slice of the ordered result is returned, and only that page is
hydrated with entity names. Time grows near-linearly with group size (`benches/lint.rs` measures
1k/10k/50k episodes; run it with `cargo bench --bench lint`). The read lock is held only while the
snapshot loads, so writers do not queue behind the analysis; the page may reflect a slightly newer
graph than the summary. Near-duplicate candidates come from a deterministic blocking scheme (shared
long token or shared 3-character prefix of the sorted-token name) so work stays bounded; a block of
more than 200 entities is skipped and counted in `summary…skipped_blocks`, and a near-duplicate
sharing no block with its twin is not found. Likewise a `(source, relation)` with more than 50
distinct believed targets is skipped for `contradiction` (it would yield one finding per pair) and
counted in `summary…skipped_subjects`. Findings depend on the evaluated instant (a
future-dated document supersession takes effect when its time arrives), so determinism holds for an
unchanged graph at the same instant.

**Origin is a claim.** Lint reads origin exactly as ADR-0752 does: the caller's label, never
authenticated. Derived and answer content never counts as corroboration in any category. A group in
degraded mode fails like every other read. Start with the
[Episode origin](#episode-origin-derived-pages-never-corroborate-themselves-issue-752) and
[Belief time](#belief-time-corrections-supersede-they-do-not-delete-issue-705) sections; design in
[ADR-0755](adr/0755-knowledge-lint-deterministic-health.md).

### Bulk reads: group scope, paging, projection, prefix (issue #667)

`knowledge_get_episodes` and `knowledge_list_entities` are the two bulk reads, and a large graph
can overflow an MCP client's tool-result limit if read in one call. Both accept the same optional,
additive parameters; with none of them the response is exactly `{<collection>, count}` as before.

| Parameter | Tools | Meaning |
|---|---|---|
| `group_ids` (array) | both | Groups to read. `knowledge_get_episodes` also accepts the single-group alias `group_id`; both given ⇒ their deduplicated union. **Neither given ⇒ every group** (episodes used to default to `liminis`). An explicit `[]` also means all groups. |
| `last_n` / `num_results` | episodes / entities | Page size (defaults 50 / 500, unchanged). |
| `cursor` | both | Opaque keyset cursor. Send `""` for the first page, then send back each response's `next_cursor` until it is `null`. |
| `fields` (array) | both | Return only these keys per item. Episodes: `uuid, name, group_id, created_at, ingested_at, source, source_description, content, valid_at, entity_edges, attributes, superseded_at, superseded_by, superseded_by_kind, supersession_reason, doc_id, origin, revision_id, revision_committed_at, byte_start, byte_end, heading_path, chunk_hash, source_file, chunk_id` (the document-mode keys from `revision_id` to `chunk_hash` are present only on document-mode episodes). Entities: `uuid, name, group_id, labels, kind, created_at, ingested_at, summary, attributes, episode_uuids, source_descriptions, aliases, mention_count, mentions_truncated` (the last two are described under [Lean reads](#lean-reads-capped-entity-mentions-opt-in-endpoint-mentions-fields-issue-1033-feature-lean_reads); `mentions_truncated` is absent when the list is complete). Unknown or empty `fields` is an error; embeddings are never returned. |
| `name_prefix` | both | Names starting with this prefix, matched literally. Case-insensitive for entities (via Cypher `lower()`, so non-ASCII folds only as far as lbug does); case-sensitive for episodes. |
| `uuids` (array of strings) | episodes | Return exactly these episodes (issue #857), still within the `group_ids` scope: a uuid in another group, or an unknown one, is simply absent — never an error. An empty array returns no episodes (not all). Duplicates return each episode once. Superseded episodes are returned like any other. Combines with `name_prefix`; `last_n` defaults to the number of uuids (so 50+ uuids are not truncated) and an explicit `last_n` still caps the result. `uuids` alone does not enable paging; a `cursor` is bound to the `uuids` set it was minted under. A non-array or non-string item is a validation error. |
| `entity_uuid` (string) | episodes | Return only the episodes that **mention this entity** (issue #1033), newest first, superseded ones included: exactly the set behind the `mention_count` of `knowledge_list_entities`, `knowledge_get_entity_neighbors` and `knowledge_get_entities_by_source`. On `knowledge_find_entities` (with `include_episodes`) `mention_count` is the live-only total (superseded and pending episodes excluded), so it can be lower than the number of episodes this filter returns. Composes with `cursor`, `fields`, `group_ids`, `name_prefix` and `uuids` (AND). An unknown entity returns an empty page, not an error. The cursor is bound to the entity. To page every mention of a hub, send `cursor: ""`, a `fields` such as `["uuid", "source_description"]` and follow `next_cursor`. |

On these two reads, `next_cursor` appears only when the request contained `cursor`, `fields` or `name_prefix`; it is
`null` on the last page. Order is deterministic (episodes newest first with a `uuid` tiebreaker;
entities by `uuid` descending) and the cursor is a keyset position, so inserts and deletes between
pages never repeat or skip an item that existed throughout. A cursor is bound to the tool and to
its `group_ids`, `kind` and `name_prefix`; a malformed cursor or one replayed against a different
query fails with `invalid cursor: …` (JSON-RPC `-32000`, like every other validation error here; the seven reads added by #1034 use `-32602` instead, see [Read paging](#read-paging-and-the-reply-size-guard-issue-1034-feature-read_paging)). Since #1034 a page that would pass `LCG_RESPONSE_MAX_BYTES` is cut at an item boundary with `truncated: true` and a `next_cursor` (even without a request `cursor`).
`count` is always the number of items in the page. Filtering episodes by `attributes` is not
supported yet. See [ADR-0667](adr/0667-read-path-paging-cursor-and-status-label.md).

`knowledge_status`: the flat `wal` block always describes the **default group's** WAL stream. When
a WAL root is configured it now also carries `"scope": "default_group"`, `"default_group":
"liminis"` and `"see": "wal_groups"`, so `exists: false` there means the default group has no
stream — read `wal_groups` for every group's position. With no WAL root the block is unchanged.

Each `wal_groups.<gid>` entry also carries `zero_vector_rows`
(`{"total": N, "by_kind": {"name": …, "fact": …, "summary": …, "content": …}}`, issue #808): how
many rows of that group are stored with a fallback zero vector because the embedder failed during
replay, and so are missing from vector search. Always present (all zeros when clean), exact, and
durable across restarts; additive, so a client that ignores unknown fields is unaffected. See
[Operations](operations.md#embedding-failures-during-replay-retry-and-the-zero-vector-record).

### Read paging and the reply-size guard (issue #1034, feature `read_paging`)

Until #1034 only `knowledge_get_episodes` and `knowledge_list_entities` could be paged; every other
read that returns edges or entities emitted its whole result as one line however large (a full
`knowledge_list_relationships` walk measured about 20 MB for 15.3k edges). Now seven more reads page
with the same cursor protocol, and **every** read is held under a reply ceiling
([ADR-1034](adr/1034-read-paging-and-response-size-guard.md), extending
[ADR-0667](adr/0667-read-path-paging-cursor-and-status-label.md)). Detect it with the `read_paging`
capability feature; `knowledge_capabilities` reports the limits in force under `limits`.

**The cursor protocol.** Send `cursor: ""` for the first page, then send back each reply's
`next_cursor` until it is `null`. `num_results` is the page size (a value `<= 0` is invalid-params;
in paged mode a value above `limits.max_page_size`, 10,000, is clamped). A cursor is bound to the
method and to every param that changes membership or order (group scope, filters, query, hops,
`origins`, and `as_of` / `believed_only` when given); it is **not** bound to `fields`, `include`,
`mentions_limit` or `num_results`, so those may change between pages. A malformed cursor, one
minted by another read, or one replayed with different membership params fails with JSON-RPC
`-32602` and `error.data.reason: "invalid_cursor"` (`"invalid_params"` for any other bad argument
on these reads). A keyset cursor replayed after the last row returns an empty page with
`next_cursor: null`.

`next_cursor` appears when the request carried `cursor` (an empty string counts) or when the guard
cut the page; `fields` alone does not put these seven reads in paged mode (their `fields` replies
were already unpaged, so they stay byte-identical; only `knowledge_get_episodes` and
`knowledge_list_entities` also page on `fields`); a plain call under the ceiling returns exactly the result it always
did (no `next_cursor`, no `truncated`). `truncated: true` appears **only** when the ceiling cut the
page. `count` is always the number of items in the page.

| Read | Order (paged) | Default `num_results` | Storage |
|---|---|---|---|
| `knowledge_list_relationships` | `created_at`, then `uuid`, ascending; NULL `created_at` last | 1000 | keyset and `LIMIT` pushed into the query |
| `knowledge_get_edges_by_group` | `created_at`, then `uuid` | 1000 | keyset pushed into the query when paged; the unpaged call returns the whole group (it ignores `num_results`), now in this order |
| `knowledge_get_nodes_by_group` | `created_at`, then `uuid` | 1000 | as above |
| `knowledge_get_entity_neighbors` | merged `created_at`, then `uuid` across both directions | 50 | each direction keyset-limited to one page, merged |
| `knowledge_walk` | the walk's own order: hop, then walk order within the hop | 100 (edges) | the walk runs in memory; the cursor carries the edge order |
| `knowledge_find_relationships` | ranked, ties by `uuid` | 10 | ranked pool materialised once; the cursor carries the ranking |
| `knowledge_find_entities` | ranked, ties by `uuid` | 10 | as above |

**Unpaged order is unchanged.** Without a `cursor`, `knowledge_list_relationships` keeps its `uuid`
descending order and `knowledge_get_entity_neighbors` its out-then-in order, so existing callers see
byte-identical replies. If the size guard cuts such a call, the `next_cursor` it carries continues
in that same legacy order and is **bounded by the original `num_results`**: it records the last
row that call selected, so following `next_cursor` to `null` yields exactly the remaining
`num_results - k` rows of the original selection (the uncut result), and then `null`, whatever
`num_results` the follow-up requests carry. The one exception is `knowledge_get_edges_by_group` /
`knowledge_get_nodes_by_group`, whose unpaged order used to be undefined and is now
`created_at`, `uuid`.

**`knowledge_list_relationships` filters** compose with each other, with `cursor` and with `fields`:

| Param | Meaning |
|---|---|
| `relation_types` (array of strings) | Exact match on the edge's relation type (any of). |
| `source_uuid`, `target_uuid` | The edge's source / target entity. Given together they are a conjunction. |
| `endpoint_uuid` | Either endpoint is this entity (a conjunction with the two above when also given). |
| `source_kind`, `target_kind` | The source / target entity has this kind (`kind` rules as elsewhere: a not-yet-backfilled entity is `Entity`). |
| `valid_at` | Point in time T: the edge is valid at T (`valid_at <= T` or unset, and `invalid_at > T` or unset). |
| `invalid_at` | Edges invalidated at or before this time. |

Timestamps are RFC 3339 or `YYYY-MM-DD HH:MM:SS`; an unparseable one is invalid-params. A filter
that matches nothing returns an empty page. A full unfiltered walk with `fields` yields exactly
`relationship_count` edges **on a well-formed graph**: an edge whose endpoint entity has been
deleted is counted by `knowledge_status` but never listed (the read matches both endpoints).

**Neighbors page their edges.** A page of `knowledge_get_entity_neighbors` carries that page's
`edges` and the `nodes` those edges reach (`edge_count`, `node_count`). Each edge appears on exactly
one page; a node reached by edges on several pages is repeated, so dedupe nodes by `uuid`. A hub is
read as a first page and then "more" at a fixed `num_results`.

**Ranked reads and the walk are snapshots.** The first page of `knowledge_find_entities`,
`knowledge_find_relationships` and `knowledge_walk` (in paged mode, or when the guard cuts) ranks
once and puts the ranked uuids and their ranking evidence in the cursor (hex-encoded: about 90 bytes per walk edge and over 200 per ranked hit). Later pages fetch those rows by
uuid; they do not re-rank or re-embed, so a walk to the end yields each hit of the first page's
ranking at most once even when the graph changes between pages (a row deleted meanwhile just drops
out). The `origins` and belief filters are applied to each page's window against the graph as it is
then, so a page may hold fewer than `num_results` items while the cursor still advances. Paged search uses a
fixed pool of 500 hits instead of the legacy `3 × num_results` pool, so a paged ranking can
differ from the unpaged one for the same query; the ranking evidence (`search`) rides along on every
page. A snapshot is capped at 5000 entries: a paged walk over more edges is refused with a `-32000`
error telling the caller to narrow `hops` or `group_ids`. A continuation cursor may take at most
half of the reply ceiling: a paged ranked read carries as many of the top hits as fit in a quarter of
it (so a small `LCG_RESPONSE_MAX_BYTES` shortens the ranked set the walk covers, at 4 KiB to a few
hits; the snapshot is sized from the first hit a page did not render, so a page with a tail
always carries a `next_cursor`), and a paged walk, a cut unpaged walk or a cut unpaged neighbors read whose cursor would pass
half of it fails with `response_too_large`, naming the cursor size. For
`knowledge_walk` every page carries the envelope (`start_entities`, `fallbacks`,
`completion_hop_ran`, `dead_end_at`); only `hops` and `facts_text` are per page: `hops` hold only
that page's edges with their hop numbers, and `facts_text` is rebuilt from the page's edges.

**The reply ceiling.** `LCG_RESPONSE_MAX_BYTES` (default 16 MiB, [Configuration](configuration.md#environment-variables))
caps the serialized JSON-RPC line of every read-only method, envelope and `warnings` included, on
the socket, the named pipe and `--mcp-stdio`. Write methods are never cut: failing one after it
committed would misreport it.

- A **pageable** read that would pass it (the seven above plus `knowledge_get_episodes` and
  `knowledge_list_entities`) is cut at an item boundary and returned with `"truncated": true` and a
  `next_cursor` that continues exactly where it stopped, with or without a request `cursor`. This
  is the **one behavioural change** for existing callers: a reply that used to be enormous is now
  its first page.
- Any **other** read (`knowledge_lint`, `knowledge_search_passages`, `knowledge_get_edges_by_uuids`,
  `knowledge_get_entities_by_source`, `knowledge_resolve_entity`, `knowledge_get_ontology`, …) fails
  instead, and so does a pageable read whose **first item alone** does not fit (an empty page could
  never advance):

```json
{"jsonrpc": "2.0", "id": 7,
 "error": {"code": -32007,
           "message": "response too large: the reply to knowledge_get_edges_by_uuids would be 9101 bytes, over the 8192-byte limit set by LCG_RESPONSE_MAX_BYTES; …",
           "data": {"reason": "response_too_large", "limit_bytes": 8192, "actual_bytes": 9101,
                    "setting": "LCG_RESPONSE_MAX_BYTES", "method": "knowledge_get_edges_by_uuids"}}}
```

The error keeps the request's `id` (unlike `request_too_large`, whose line was never parsed), so
match it by `error.code` / `error.data.reason`. Over MCP it is a tool-level error whose structured
content has the same `code` and `data`. The MCP tool result repeats the payload as text, so the
standalone MCP backend pages at one third of the ceiling; an attached (`--connect`) client sees the
service's own ceiling and may get `response_too_large` for a reply between a third and the whole of
it. Page, project with `fields`, or lower `num_results` to stay under it.

### Deletion (`delete_chunk_episode`, `delete_by_source`)

> To stop believing a whole document without destroying it, use `knowledge_retire_document`. For a
> chunk that merely disappeared from its document, prefer
> `knowledge_mark_chunk_removed` (see "Belief time" above), which ends belief without destroying the evidence. `knowledge_delete_chunk_episode` keeps its
> explicit-deletion contract unchanged.

**Breaking change in 0.13.2 (issue #406): `group_ids` is required and non-empty on both
`knowledge_delete_chunk_episode` and `knowledge_delete_by_source`.** A call that previously
omitted `group_ids` deleted matching episodes across every group in the workspace; that was
cross-group-unsafe, so as of 0.13.2 an omitted, `null`, or empty `group_ids` is rejected outright
with an error, before any delete runs. **There is no default to fall back to** — a caller
upgrading from a pre-0.13.2 client that relied on omission must start passing its own group(s)
explicitly:

```json
{"chunk_id": "notes-0001", "group_ids": ["liminis"]}
```

```json
{"source_file": "notes.md", "group_ids": ["liminis"]}
```

This is a different contract from the read-tool one above — omitting `group_ids` here never means
"all groups"; it means "reject the call." A `group_ids` naming a group with no matching rows still
succeeds, returning `deleted_count: 0`.

**`knowledge_delete_by_source` matches the source exactly (issue #853).** It deletes the episodes
whose stored `source_file` equals the request byte for byte, superseded episodes included. It no
longer prefix-matches the composed `source_description`, so deleting `https://a.com` leaves every
episode of `https://a.com:8443/x` alone, and deleting `notes/a` leaves `notes/ab` alone. Episodes
written before #853 are matched by the safe legacy rule described under
[Source identity](#source-identity-source_file-and-chunk_id-issue-853). An episode that rule cannot
attribute is never deleted by source; remove it with `knowledge_delete_chunk_episode` by its chunk
ID.

> **Behaviour change.** A client that wrote `source_description = "file:section"` through
> `knowledge_add_episode` and relied on `delete_by_source("file")` prefix-matching it will now get
> `deleted_count: 0` for those rows. A raw episode matches only its exact `source_description`.

**Orphaned entities are reported, and pruned only on request (issue #859).** Both delete methods
delete episodes only. They now also return the entities the delete *stranded* — entities that lost a
mention in this call and are mentioned by no remaining episode (superseded episodes count as
mentions, so readable history is never reported):

| Field | Meaning |
|---|---|
| `orphaned_entity_uuids`, `orphaned_entity_count` | The stranded entities. Always present; empty / `0` when nothing was stranded. Only entities that lost a mention here are considered — pre-existing orphans elsewhere, and asserted entities that were never mentioned, are not. |
| `pruned_entity_count`, `pruned_edge_count` | What `prune_orphans` deleted; always `0` without it. |

An entity that an *asserted* (`knowledge_assert_relationship`, no episodes) edge or an extracted edge
that a *surviving* episode cites still touches is **not** an orphan, even with no mention left: it is
neither reported nor pruned, and the edge stays.

Without `prune_orphans` nothing beyond the episodes is deleted, so an orphan still comes back from
`knowledge_find_entities`. Pass `"prune_orphans": true` (optional boolean, default `false`) to delete
the orphans in the same call, together with the group's edges left with no surviving episode (a
warranted edge, with no episodes, is never one) and any edge hopping to a pruned entity. It stays
inside the groups named by `group_ids`, is written to each group's own WAL stream so a rebuild does not
resurrect the rows, and re-checks only the cross-group pointers that resolved to a pruned entity (they
record `unbound`; pointers to entities that were kept are untouched). Because that re-check rewrites
pointer rows owned by *other* groups, a deployment using `--writable-groups` must list those owning
groups too when `prune_orphans` is `true` — otherwise the call is refused with `group_not_writable`
and nothing is written (without the flag only `group_ids` need be writable). This is a narrow, per-delete sibling of the group purge, not a retention policy; see
[ADR-0859](adr/0859-retire-document-and-orphan-reporting.md).

### Source identity: `source_file` and `chunk_id` (issue #853)

Every episode written by `knowledge_process_chunk` or `knowledge_process_document` stores its
source file and chunk ID as two separate values, alongside the unchanged display value
`source_description = "<source_file>:<chunk_id>"`. A URL contains colons, so the display value
cannot be split back reliably. Read the two fields instead of parsing it.

- **Where they appear.** `source_file` and `chunk_id` are additive fields on
  `knowledge_get_episodes` items (projectable with `fields`), `knowledge_search_passages` passages
  and `knowledge_get_affected_work` candidates. For a chunk ingest they are the request's
  `source_file` and `chunk_id`. For a document ingest they are the `source_path` (or the `doc_id`
  when no path was given) and the minted chunk name (`{doc_id}::{hex}`).
- **Legacy episodes** carry neither field, and the keys are omitted from the response. Those are
  episodes written before #853, replayed from a pre-#853 WAL, or created by `knowledge_add_episode`
  (which takes no structured source). There is no backfill.

Two operations match a source on this identity, byte for byte, with no URL normalisation (case,
trailing slash and default port all count):

- **`knowledge_delete_by_source`**: see [Deletion](#deletion-delete_chunk_episode-delete_by_source).
- **`knowledge_get_entities_by_source`** returns the entities mentioned by the **live** episodes
  of the source. A live episode is one that is not superseded, or whose document supersession is
  not yet effective, and that does not belong to an uncommitted document revision. An entity is
  returned when at least one live episode of the source mentions it. `https://a.com/p` no longer
  returns entities that only `https://a.com/page`, `https://a.com/p?x=1` or `https://a.com/p/sub`
  support. The optional `group_ids` filter applies to the entity's group, as before.

**The legacy rule.** For an episode without a stored `source_file`, the source is derived from its
own `name`, never by splitting on a colon. Each episode maps to at most one source, so it can never
match two different requests.

| Episode | Source it belongs to |
|---|---|
| chunk- or document-path (`write_path` `chunk`/`document`) | `source_description` minus `":" + name`; none if it does not end that way |
| written before 0.19.0 (no `write_path`) | `source_description` minus `":" + name` when it ends that way, otherwise the whole `source_description` |
| raw `knowledge_add_episode` (`write_path` `episode`) | the whole `source_description` (exact equality only) |

The rule may fail to attribute a legacy episode. It never attributes one to a different source.
See [ADR-0853](adr/0853-episode-source-identity-and-exact-source-matching.md).

### Direct assertion (`assert_entity`, `assert_relationship`)

`knowledge_assert_entity` and `knowledge_assert_relationship` (issue #379) are a direct write
path: the caller already knows a fact and records it as a single entity or edge, without a prose
round-trip through `knowledge_process_chunk`'s LLM-driven extraction. Use `process_chunk` when
you have unstructured text and want the graph populated by extraction; use the assert tools when
you already know exactly which entity or edge you want to write.

**`knowledge_assert_entity`** accepts `name` (required), `entity_uuid` (optional), `kind`
(optional, see [Entity kinds](#entity-kinds-kind-identity)), `labels`, `summary`, `attributes`,
`aliases` (optional, see below), and `group_id` (default `liminis`).

- **`aliases` (optional, issue #959).** An array of strings: alternative names the entity answers
  to, such as a person page's `aliases:` frontmatter. A later extraction of an alias, in the same
  group and of the same kind, resolves to this entity instead of creating a new one
  ([Entity aliases](#entity-aliases-issue-959)). Omitted, `null` and `[]` change nothing. On an
  update, aliases are **added** to the entity's existing set — unlike `summary`, `attributes` and
  `labels` they are never replaced, and there is no call to remove one. Entries are trimmed and
  whitespace-collapsed, compared case-insensitively, and de-duplicated (the first-seen spelling is
  kept); blank entries and the entity's own name are ignored. A value that is not an array of
  strings is a `-32000` validation error. An alias already held by another entity is accepted: the
  collision shows up at resolution time as `dedup_paths.alias_ambiguous` and nothing merges.

- **Upsert identity is `(group_id, kind, name)`** (kind defaults to `Entity`), unless `entity_uuid` is supplied. `entity_uuid`, when
  given, is a **strict, group-scoped lookup** — the call fails if no entity with that UUID exists
  in `group_id`; there is no create-under-this-UUID fallback (ADR-0379 Decision 3). A caller
  cannot mint an entity at a UUID of its own choosing.
- **On an update, omitting `summary` or `attributes` clears the previously stored value** rather
  than leaving it untouched — both fields are always overwritten with whatever the call supplies:
  `summary` defaults to `""` if omitted, `attributes` defaults to `"{}"` (an empty JSON object,
  not an empty string) if omitted or non-object, matching how `labels`/`name` are handled.
- **`name` and `summary` are embedded on create** (`name_embedding`, and `summary_embedding` since
  issue #470; an empty `summary` gets a zero vector and is never sent to the embedder). `summary` is
  also full-text searchable (it's part of `Entity`'s `[name, summary]` FTS index), and
  `knowledge_find_entities` fuses the summary-vector match into its retrieval. A re-assert does not
  refresh `summary_embedding`; see
  [Semantic search maintenance](#semantic-search-maintenance-backfill_summary_embeddings).
  `attributes` is not indexed at all — full-text or semantic — and is retrievable only via direct
  UUID lookup or `knowledge_query_cypher`.
- **An update never re-embeds `name_embedding` — only a create does** (ADR-0379 Decision 6, forced
  by a lbug constraint: the embedded column sits under an HNSW index once indexes are built, and
  lbug rejects a plain `SET` on an indexed column). Re-asserting an existing entity with a changed
  `name` updates the stored `name`, but `name_embedding` keeps reflecting the *old* name until the
  entity is deleted and recreated. There is currently no supported way to refresh it in place.

**`knowledge_assert_relationship`** accepts `source_name`, `target_name`, `predicate` (all
required), `source_kind` / `target_kind` (optional, see
[Entity kinds](#entity-kinds-kind-identity)), `fact` (optional — auto-derived as `"{source_name} {predicate} {target_name}"` if
omitted), `attributes`, `relation_type`, `valid_at`, and `group_id` (default `liminis`).

- **Upsert identity is `(source_node_uuid, predicate, target_node_uuid, group_id)`**, resolved via
  `find_active_relates_to_uuid` (an invalidated edge is skipped, so re-asserting after an
  invalidation creates a fresh edge rather than resurrecting the old one).
- **Endpoint resolution is strictly scoped to the call's own `group_id` — it never falls back to a
  cross-group search.** If `source_name` or `target_name` doesn't resolve to an entity already in
  that group, the call fails with an error naming
  [`knowledge_add_cross_group_edge`](#cross-group-pointers-add_cross_group_edge-rebind_pointers)
  as the tool to use for connecting entities across groups.
- **`fact` is the field embedded for semantic search** (`fact_embedding`) — not `name`/`predicate`,
  the opposite of `knowledge_assert_entity`. `fact` is also part of `RelatesToNode_`'s `[name,
  fact]` FTS index, so it's both full-text and semantically searchable; `attributes` is indexed
  neither way, same as on the entity side.
- **Same never-re-embed-on-update caveat as `knowledge_assert_entity`** (ADR-0379 Decision 6): a
  re-assert that changes `fact` updates the stored `fact` text but leaves `fact_embedding`
  reflecting the prior text until the edge is deleted and recreated.

- **Both tools stamp `ingested_at` with the service clock** at the moment a record is created,
  regardless of any `valid_at` supplied; see
  [Time: event time vs ingest time](#time-event-time-vs-ingest-time-reference_time-ingested_at).

See [ADR-0379](adr/0379-direct-assertion-conventions.md) for the full rationale behind these
upsert and embedding decisions.

### Entity aliases (issue #959)

An entity carries `aliases`: alternative names it answers to. Every entity read that returns an
entity (`knowledge_get_nodes_by_group`, `knowledge_resolve_entity`, `knowledge_find_entities`,
`knowledge_list_entities` and the rest) includes `aliases`, an array of strings that is `[]` when
there are none — including for every entity written before the feature existed. `knowledge_list_entities`
accepts `aliases` in `fields`. Detect support with the `entity_aliases` feature of
[`knowledge_capabilities`](#capabilities).

Two deliberate sources record an alias:

| Source | What is recorded |
|---|---|
| `knowledge_merge_entities` and a `same_as` correction | The name of each merged-away entity, and every alias it held, become aliases of the survivor. A survivor later merged into another carries them on. A dry run records nothing. |
| `knowledge_assert_entity` with `aliases` | The host's names, added to the existing set. |

A [short-name merge](ontology.md#short-name-resolution-short_name_resolution) (#958) records **no**
alias (#972). Aliases match group-wide and persist after the episode that justified them, and a
first name is a weak identifier: one merge of `Dana` into `Dana Whitfield` would otherwise make every later
bare `Dana`, in any document, resolve to `Dana Whitfield`. A later episode naming only `Dana` is a new
entity; pass `aliases` to `knowledge_assert_entity` to resolve it deliberately.

**Resolution.** The exact-match step of entity resolution (in `knowledge_process_chunk`,
`knowledge_process_document` and `knowledge_add_episode`) also matches aliases:

- A primary-name match always wins, so a name that resolves today resolves identically.
- Otherwise the name is compared with aliases, case-insensitively after trimming and collapsing
  whitespace, **within the same group and the same entity kind** as the exact-name step. Exactly one
  holder: the name resolves to it (`dedup_paths.alias`). Two or more: nothing merges, the entity is
  inserted, and `dedup_paths.alias_ambiguous` counts it. The embedding, identifier-veto and LLM
  steps do not run for an alias match: the host or an earlier merge already asserted the identity.
- A name that was merged away resolves to the live survivor, also counted as `alias`. This follows
  the tombstone's `merged_into` pointer, so it works for graphs merged before aliases existed and
  for chains (B into A, then A into C). `Merged` tombstones are never alias targets themselves.
- For a derived or answer episode, an alias match that lands on an entity with a live primary
  mention only links the episode to it, as an exact-name match does; no alias is recorded then.
- Aliases apply to every entity type. `short_name_resolution` controls only whether the short-name
  merge happens.

Not covered: fuzzy, nickname, initial or surname-only matching; removing or editing an alias
individually; repairing existing duplicates (merge them with `knowledge_merge_entities`, which now
also records the aliases). See [ADR-0959](adr/0959-entity-aliases.md).

**Upgrading and downgrading.** This is a storage migration: the first start adds a nullable
`Entity.aliases` column, with no backfill (NULL reads as `[]`), so a 0.21.x database opens as is and
a WAL written by 0.21.x replays with empty aliases. A graph with no aliases logs the same WAL
statements as before. Once any entity has aliases, the WAL and `knowledge_dump_wal` output mention
the column, and **an older binary cannot rebuild from them** (its schema has no `aliases` column, the
statement fails to prepare and batched replay drops every row sharing it). Do not roll a workspace
back past this release after aliases were written without first rebuilding it from a WAL that
predates them.

### Entity kinds (`kind` identity)

Entity identity is `(group_id, kind, name)` (issue #615,
[ADR-0615](adr/0615-kind-scoped-entity-identity.md)). `kind` is a single string classifying an
entity (`Topic`, `KnowledgeChannel`, `Team`, …). It is stored in `Entity.kind`, is always one of the
entity's `labels` (appended after `Entity`), and is immutable. The default kind is exactly
`Entity`; every entity written before kinds existed, and every extraction-created entity, is that
kind. A `kind` is trimmed, case-sensitive, non-empty, must not contain U+001F, and must not be the
reserved structural label `Merged`, else the call fails with a validation error. Every entity node in a response carries a `kind` field. So
`Topic "adr"` and `KnowledgeChannel "adr"` are two distinct entities that coexist in one group.

**Omitted `kind`: reads are broad, writes are scoped** (the rule `group_ids` already follows):

| Operation | `kind` given | `kind` omitted |
|-----------|--------------|----------------|
| `knowledge_assert_entity` (write) | resolves/creates exactly that kind | acts on the default kind `Entity` **only** — never touches another kind's same-named node |
| `knowledge_assert_relationship` endpoints (existing entities) | that endpoint resolves exactly within the kind | spans all kinds; more than one matching kind is an ambiguity error |
| `knowledge_resolve_entity` (`name`, `group_id`, `kind?`) | exact lookup, never ambiguous | spans all kinds; one match resolves, several is an ambiguity error, none returns `{found: false}` |
| `knowledge_find_entities`, `knowledge_list_entities` | only that kind | all kinds, each node carrying its `kind` (multi-row reads never pick one, so never ambiguous) |
| `knowledge_add_cross_group_edge` `source_kind`/`target_kind` (foreign endpoints only) | pointer pinned to that kind (`endpoint_kind`) | pointer resolves across all kinds; `ambiguous` once a second kind shares the name |
| `knowledge_merge_entities` `kind` | restricts `canonical_name`/`alias_names` | those names span all kinds; a multi-kind `canonical_name` is an ambiguity error |

**Ambiguity error.** A name-only resolution that matches more than one kind fails with JSON-RPC
error code **`-32002`**; `error.data` is `{"reason": "ambiguous_entity", "name", "group_id",
"candidates": [{"uuid", "kind"}, …]}`. It never picks a candidate. Retry with an explicit `kind`.

**Merges never cross kinds.** `knowledge_merge_entities` refuses the *whole call* (`dry_run`
included, nothing modified) if the canonical and any alias differ in kind, with an error naming the
kinds; `merge_all_by_name` is limited to the canonical's own kind.

**Extraction and kinds.** `knowledge_add_episode`/`knowledge_process_chunk` create kind-`Entity`
entities, except that an entity whose primary type the ontology marks `identity: true` is created
with that type as its `kind` and resolves only within it (see
[Identity-bearing types](ontology.md#identity-bearing-types)). Extraction never merges into an
asserted kind it did not create. For a group whose identity-bearing set changed in a way that would
reinterpret existing entities, `knowledge_add_episode` fails with JSON-RPC error code **`-32003`**;
`error.data` is `{"reason": "identity_set_change_refused", "group_id", "label", "entity_count"}`, and
`knowledge_status` lists the group under `group_identity_refusals`. Nothing is modified; restore
the recorded set (and restart, or call `knowledge_reload_ontology` for the group) or re-ingest the
group from source.
`knowledge_reprocess_entity_types` never changes an entity's kind and adds an additive
`kind_disagreements` array (`entity_id`, `entity_name`, `kind`, `classified_type`) — report-only —
to both its dry-run plan and its result.
**Failed classification batches (issue #936).** Both reprocess methods classify in batches of 50.
A batch whose LLM call is cut off by the output-token limit is first retried once with a larger
limit (still within `LCG_EXTRACTION_MAX_TOKENS_CEILING`; on Claude 5-family models the first attempt already starts at `max(2048, …)` with `output_config.effort` set by `LCG_SHORT_CALL_EFFORT`, #991); if that also fails — or the call fails for
any other reason — only that batch fails. Its entities/relations are left exactly as they were, the
other batches' results are kept (in a dry run they appear in `plan`; in a real run they are applied
and WAL-durable), and the run continues. Every success-shaped response carries two additive
integers, both `0` when nothing failed: `failed_batches` (batches that could not be classified) and
`failed_count` (items in those batches). Failed items are counted in neither `would_reclassify_count`
/ `reclassified_count` nor `unchanged_count`. A failed item is not retried within the call; re-running
the same scope picks it up again. Only when **every** batch fails does the call return
`{success: false, error, failed_batches, failed_count}` (dry run included). Classification calls
report token usage under role `classify` (previously `extraction`).
Ontology types flagged `extract: false` are never offered as reclassification targets by `knowledge_reprocess_entity_types` / `knowledge_reprocess_relation_types` (nor by `knowledge_canonicalize_relations`); see [Assert-only types](ontology.md#assert-only-types-extract-false).

### Typed relation walks (`knowledge_get_ontology`, `knowledge_walk`, issue #820)

`knowledge_walk` answers questions that are chains ("who supplies the project X's team owns?"),
lists or joins by **following typed relations** from an entity. **The caller plans the walk and
LCG executes it — LCG makes no LLM call** (it only embeds the hop phrases and `query`). See
[ADR-0820](adr/0820-caller-plans-walk-no-lcg-llm.md). Both methods are `read` scope, read-only
(no WAL writes, no graph mutation), and return the usual degraded-mode error when the database is
unavailable.

**How to plan** (this is also the MCP tool description):

1. Call `knowledge_get_ontology` once for the menu.
2. Pick the `start` entity, the `relation_types` per hop, the `direction` *as the type name reads*
   ("X REPORTS_TO Y: from X to Y is `out`") and the `answer_type`.
3. Use `knowledge_search_passages` instead for questions about how something changed over time, or
   with no clear start entity.

#### `knowledge_get_ontology`

`{group_id?, include_asserted?}` returns the group's effective ontology (group file → workspace →
none, as for extraction):

```json
{"group_id": "liminis", "has_ontology": true, "mode": "strict", "ontology_hash": "9c1f…",
 "include_asserted": false,
 "entity_type_count": 2, "entity_types": [
   {"name": "Employee", "description": "...", "parent": "Person", "identity": false, "extract": true,
    "short_name_resolution": false}],
 "relation_type_count": 1, "relation_types": [
   {"name": "REPORTS_TO", "description": "...", "source_type": ["Employee"], "target_type": ["Person"],
    "inverse_aliases": [], "symmetric": false, "aliases": [], "keywords": [], "extract": true,
    "literal_object": true, "literal_target": false}]}
```

Types with `extract: false` (assert-only) are omitted unless `include_asserted: true`. A group with
no ontology returns `has_ontology: false`, `mode: "free-form"` and empty lists — not an error.
Entity types carry `short_name_resolution` (#958), the type's own flag (not inherited through
`parent`); an older service omits it. `source_type`/`target_type`, `inverse_aliases` and `symmetric` are always present and carry the
declared values (#816). `ontology_hash` is the semantic content hash of the ontology in effect for
the group (`"none"` when there is none), whatever `include_asserted` says; clients use it to verify
which ontology a service actually loaded (#881). An older service omits it.

#### `knowledge_walk`

Request:

| Param | Meaning |
|-------|---------|
| `start` (required) | Entity name or UUID. A UUID-shaped value is tried as a UUID first, then as a name. A name is resolved in every listed group across all kinds, following `Merged` tombstones; an ambiguous name **walks from every match** (it is not an error, unlike `knowledge_resolve_entity`). |
| `group_ids` | Groups to walk in. Omitted: the default group `liminis` (not "all groups"). |
| `hops` (required unless completion-only, see below) | `[{relation_types: [..], phrase, direction}]`. `phrase` (required) is a short description of the hop used for ranking, e.g. "supplier of the project". `direction` is `out`, `in` or `any` (default `any`). Empty `relation_types` means no relation filter. |
| `answer_type` | An entity type name, or `"value"` (no entity-type semantics). An unknown type is not an error: it matches nothing, so the type filter falls back and is reported. |
| `query` | The question text; ranks the completion hop. |
| `mode` | `single` (default, top 3 per hop), `list` (top 10) or `history` (top 10; includes invalidated edges). |
| `direction_mode` | `soft` (default) or `hard`. |
| `include_provenance` | Boolean, default `false`. When `true`, each returned edge also carries the episodes and source files behind it (see [Provenance](#provenance-include_provenance)). A non-boolean value is a `-32000` validation error. Clients detect support through the `walk_provenance` feature of `knowledge_capabilities`. |

`hops` may be empty or omitted only when `answer_type` is an entity type and `query` is given — then only the
completion hop runs, from the start entities. Anything else with empty `hops`, an unknown
`mode` / `direction_mode` / `direction`, a missing `start` or `phrase`, or malformed `hops` is a
`-32000` validation error.

Algorithm (E13's v5, generic — no relation names are hard-coded). Per hop:

1. **Candidates** are edges incident to the frontier (either direction) whose far end is not a
   start entity or an entity reached on an earlier hop (walks never cycle back). The *current*
   frontier is not excluded: an edge between two frontier entities (for example a project and its
   supplier, both reached on the previous hop) is a candidate in both orientations, each with its
   own `direction_matched`, and ranking keeps only the better one, so the edge takes one beam slot
   and its fact is reported once. Hop 1 excludes the start entities. Live edges only, except in `history` mode. On the **last** hop,
   when `answer_type` is `"value"` or absent, the frontier entities' own **self-loops** are
   candidates too. These are the literal-valued facts (a budget, a price, a date) an ontology
   extraction stores on the entity they describe
   ([ADR-0823](adr/0823-literal-object-edges-as-self-loops.md)). A self-loop is filtered and ranked
   like any other edge. It matches either direction, so `direction_matched` is `null`, but it gets
   the soft bonus and is always kept by the hard filter. The hard filter decides between
   matching and falling back by looking at moving edges only, so a self-loop never hides that
   fallback. It never becomes frontier. Self-loops are never
   candidates on an earlier hop, where they would take beam slots meant for moving on, nor in the
   completion hop.
2. **Relation filter**: keep edges whose `relation_type` is in `relation_types`; if none match,
   keep all and record a fallback.
3. **Answer-type filter** (last hop only, `answer_type` an entity type, mode not `history`): keep
   edges whose far end has that type (a supertype counts); if none do, keep all and record it.
4. **Direction**: `out` means the frontier entity is the edge's source as its type reads, `in` that
   it is the target. `soft` adds a fixed **0.05** cosine bonus to matching edges; `hard` keeps only
   matching edges, falling back to all (recorded) if none match. Sideways edges (both ends in
   the frontier) never decide that match-or-fall-back question while forward edges exist, because one
   orientation of a sideways edge always matches. `any` applies neither.
5. **Rank** by cosine(embedding of `phrase` with the query-side instruction, the edge's fact
   embedding) plus the bonus. On equal score a forward edge (one that reaches a new entity) ranks
   before a sideways edge (both ends in the frontier), then ties break by edge uuid. Edges with no
   usable fact embedding rank after every embedded edge (score 0.0). Each edge is kept in one
   orientation only. While forward edges are candidates, sideways edges are limited to the slots the
   forward edges do not need (and never below half of the beam, rounded up), so a tightly
   connected frontier cannot crowd out the walk's next entities. The top B are kept; their far ends are the next frontier, and a kept sideways edge
   carries **both** of its ends into it (both were already reached, and which orientation was
   kept is only a tie-break).

If the hops end on no entity of an entity-type `answer_type` and `query` is given (and mode is not
`history`), one **completion hop** runs: edges from the final frontier to entities of that type,
ranked by cosine(`query`, fact embedding), no direction logic. It is an *edge* hop (not a node
ranking), appears as an extra entry with `completion: true`, and sets `completion_hop_ran`. A hop
with no candidates ends the walk early (`dead_end_at`). A self-loop is not a move: a last hop whose
only candidates are self-loops is also reported as `dead_end_at`, and that hop is still returned
with their facts. In `facts_text` a self-loop renders once, as `(X [Type] -> X [Type])`.

Response:

```json
{"found": true, "start": "Bob", "group_ids": ["liminis"], "mode": "single", "direction_mode": "soft",
 "start_entity_count": 1, "start_entities": [{"uuid": "...", "name": "Bob", "type": "Person", "group_id": "liminis"}],
 "hops": [{"hop": 1, "completion": false, "candidate_count": 4, "count": 1, "edges": [
   {"uuid": "...", "relation_type": "OWNS", "fact": "...",
    "source": {"uuid": "...", "name": "Bob", "type": "Person"},
    "target": {"uuid": "...", "name": "Apollo", "type": "Project"},
    "valid_at": null, "invalid_at": null, "score": 0.93,
    "direction_matched": true, "signature_mismatch": false}]}],
 "fallbacks": {"relation_type": [], "direction": [], "answer_type": []},
 "completion_hop_ran": false, "dead_end_at": null,
 "facts_text": "- <fact> (Bob [Person] -> Apollo [Project]) [from 2024-01-01 until 2024-06-01]"}
```

- `found: false` (with `message`, empty `hops`) when `start` resolves to nothing — never a silent
  empty walk. Hop numbers in `fallbacks` and `dead_end_at` are 1-based.
- `direction_matched` is `null` for `any` hops. `type` is the entity's primary type, empty when it
  has none.
- `signature_mismatch` uses the flag persisted on the edge when present (`attributes`), otherwise
  recomputes whether the endpoint types violate the relation's declared `source_type` /
  `target_type`; `false` with no ontology, no declared signature or an untyped endpoint. With
  several `group_ids`, each edge is checked against the ontology of its own `group_id`.
- An edge whose fact embedding is unusable — a zero vector, or a different dimension from the
  query embedding (the embedder changed since the edge was written) — cannot be scored: it gets
  `score: 0.0`, no direction bonus, and ranks after every scorable candidate.
- `facts_text` is the typed reader format, **deduplicated by edge uuid**, in hop then rank order:
  `- <fact> (<source> [<Type>] -> <target> [<Type>]) [from <date> until <date>]`. An untyped
  endpoint drops its `[Type]`; the validity suffix is omitted when both dates are absent and shows
  only the side that is present otherwise. Showing the reader each endpoint's type was E13's
  largest single gain.
- An embedder failure is an explicit error, never a walk over zero vectors.

##### Provenance (`include_provenance`)

With `include_provenance: true`, every edge in every hop (completion-hop and self-loop edges
included) gains three keys, appended after `signature_mismatch` and **always present** (empty list /
`false`, never omitted):

```json
{"uuid": "...", "...": "...", "signature_mismatch": false,
 "episodes": ["<episode uuid>", "..."], "source_files": ["notes/a.md", "https://h.example:8080/b.md"],
 "episodes_truncated": false}
```

- `episodes`: the UUIDs of the edge's producing episodes (the `RelatesToNode_.episodes` column,
  [ADR-0705](adr/0705-belief-time-separate-from-validity.md)) that are **live**: they still exist,
  are not superseded and are not a pending document revision (the predicate belief and search use).
  Superseded or deleted episodes are never listed, in any mode including `history`. Recorded order,
  at most **20**. `episodes_truncated` is `true` only when *more than* 20 live producers exist.
- `source_files`: the distinct sources of **all** live producers (not only the 20 shown), in
  first-seen order: each episode's `source_file`
  ([Source identity](#source-identity-source_file-and-chunk_id-issue-853), #853), or, for a legacy episode without one, its stored
  `source_description` **unsplit** (the composed value cannot be reliably split).
- An edge whose producers are all superseded or gone is still returned, with empty `episodes` and
  `source_files` (no fallback to stale descriptions); provenance never filters, ranks or reorders
  edges.
- An edge with **no recorded producing episodes** (a legacy row, a direct assertion, a cross-group
  edge) has empty `episodes` and falls back for `source_files`: first the edge's own
  `source_descriptions`, otherwise, for an edge without a `warrant`, the sources of live episodes in
  the edge's group that mention **both** endpoints (at most **20** distinct sources, ordered by
  episode UUID; `episodes_truncated` is `true` when more were dropped). This is a heuristic for legacy
  rows only; those episodes are not reported as producers.
  The mention query itself is unbounded (every episode mentioning either endpoint is read), so a
  hub entity mentioned by thousands of episodes costs proportionally even though at most 20 sources
  are returned; only the liveness lookup is restricted to episodes mentioning both endpoints.
- Without the flag (absent or `false`) the response is byte-identical to before, `facts_text` is
  unchanged either way, and no extra lookups run. Episodes are looked up in the edge's own group.
  The walk stays read-only. Fetch passages for a citation with the existing episode tools.

**Known limit:** each hop loads every incident edge (with its fact embedding) of the frontier, so a
hub entity with thousands of edges costs proportionally; the beam keeps later frontiers small. There
is deliberately no cap, since a cap would silently drop candidates; each hop reports its
`candidate_count` (the unfiltered candidates after the start/earlier-hop exclusion and before orientation dedup, so an edge between two frontier entities counts once per orientation) so a caller can see how
wide a hop was.

### Ontology reload (`knowledge_reload_ontology`)

`knowledge_reload_ontology {group_id}` (`admin` scope) discards one group's cached ontology
resolution and re-resolves it, so an edited per-group ontology file takes effect without a service
restart. It returns `{group_id, previous_hash, new_hash, changed, drift, identity_refusal}`; an
identity-bearing-set change on a group that already holds entities of that type is reported in
`identity_refusal` (and enforced as `-32003` on `knowledge_add_episode`) rather than installed
silently. Other groups are untouched and stored data is never modified. See
[Ontology → Reloading a group's ontology](ontology.md#reloading-a-groups-ontology).

### Relation typing (`canonicalize_relations`, `backfill_relation_types`, `reprocess_relation_types`)

Three tools populate an edge's `relation_type`, with different tradeoffs:

**`knowledge_canonicalize_relations`** maps each edge's **existing raw predicate** onto your
ontology's declared `relation_types`. Its behavior has four caveats worth knowing before you
rely on it:

- **`group_id` is required** (issue #447) — candidate selection and the resulting WAL mutations
  are both restricted to that one group; no other group's edges or WAL stream are ever touched. An
  omitted, `null`, or empty `group_id` is rejected before any candidate selection or write, rather
  than falling back to a database-wide rewrite or the default group — there is no supported way to
  canonicalize every group in one call.
- **The primary pass is lexical, over the predicate — not the `fact`.** It matches the edge's
  predicate / current `relation_type` against ontology type names, aliases, and keywords. It does
  **not** read the edge's `fact` sentence, so an edge whose `relation_type` was cleared cannot be
  re-mapped from its fact by this pass.
- **`embedding_threshold` tunes only the fallback promoter** (default `0.7`). The fallback embeds
  each residual edge's `fact` against the ontology types' *descriptions* and force-assigns the single
  nearest type at or above the threshold. Lowering it types more edges, but by nearest-neighbor
  force-fit with **no abstention** — an idiosyncratic fact (e.g. "*X is affiliated with Y*") can land
  on a wrong type (e.g. `HOLDS`).
- **Re-runs are only partly idempotent, and clearing `relation_type` can't be undone by
  canonicalize.** A re-run skips an edge only when it's already at its target — a `Mapped` edge
  already equal to the canonical type, or a residual edge already `UNCLASSIFIED`; an edge whose
  classification *changes* is overwritten (including a previously-assigned type), while
  arrow-named "noise" edges keep any existing predicate. Critically, canonicalize's only input is
  the edge's existing predicate / `relation_type` — if you **null that field to "start clean,"
  canonicalize has nothing to map from and cannot rebuild it.** Snapshot with `knowledge_dump_wal`
  before such an operation.

**Edge direction repair (#816).** When the ontology declares a relation signature
(`source_type`/`target_type`) or `inverse_aliases`, `knowledge_canonicalize_relations` also applies
the ingest-time direction rules to the stored graph, with no re-extraction
([Ontology → Edge direction](ontology.md#edge-direction), [ADR-0816](adr/0816-ontology-edge-direction-check-and-repair.md)):

- An edge whose endpoint entity types fit its relation's signature only when reversed is **swapped**
  (source and target exchanged; the stored `name` is rewritten only if it has the ingest form
  `"A → B"`). An edge retyped through an *inverse alias* (or an inverse keyword hit) is retyped and
  swapped in the same pass. An edge that fits neither way is **never dropped**: it is marked
  `"signature_mismatch": true` in its `attributes` (existing keys such as `original_relation_type`
  are preserved). A stale mark is cleared once the edge fits. Symmetric relations, relations with no
  signature, and edges with an untyped endpoint are skipped.
- `dry_run: true` computes and reports everything and writes nothing.
- The response gains `swapped_count`, `signature_mismatch_count` and
  `by_type: {<RELATION>: {checked, swapped, mismatched}}` (`checked` = edges that could be
  evaluated). `by_type` is `{}` and the counts are `0` for an ontology with no signature and no
  inverse alias, which is processed exactly as before.
- It is idempotent: a second run on a repaired graph reports `swapped_count: 0`. Edges missing
  either endpoint hop (e.g. unbound cross-group pointers) are not checked.
- A swap rewrites the edge's three stored structures (shadow node, direct relationship, two hops) as
  several statements; a crash mid-swap can leave one edge half-wired. Take a snapshot
  (`knowledge_dump_wal`) and preview with `dry_run` before running it on a large graph.

**`knowledge_backfill_relation_types`** (DEPRECATED) does not classify at all — it mints
uppercased fact-prefix pseudo-types (e.g. `THE_SPECIFICATION_DOCUMENT_DEFINES`) for edges with no
`relation_type`, rather than matching against the ontology. Avoid it for building a typed
taxonomy; prefer `knowledge_reprocess_relation_types` below, which supersedes it for that purpose.
Like `knowledge_canonicalize_relations`, **`group_id` is required** (issue #447): candidate
selection and WAL attribution are both restricted to that one group, and an omitted, `null`, or
empty `group_id` is rejected rather than running database-wide or against the default group.

**`knowledge_reprocess_relation_types`** is the relation-side twin of
`knowledge_reprocess_entity_types`: for each in-scope edge, it sends the edge's `fact` and the
ontology's declared relation types (name + description) to the configured extraction LLM and asks
it to pick exactly one type, or honestly abstain. This is the tool to reach for when you want
genuine fact-based classification instead of lexical matching or pseudo-typing:

- **Always reads the `fact`, never the predicate.** Unlike `canonicalize_relations`, classification
  is grounded in the edge's natural-language fact sentence against the ontology's declared menu —
  not lexical/alias/keyword matching on the existing predicate string.
- **A declared ontology relation-type menu is always required.** Unlike
  `knowledge_reprocess_entity_types` (whose `untyped` scope works with no ontology via open-ended
  classification), every scope value (`untyped`, `off_ontology`, `all`) fails with a structured
  `{success: false, error: ...}` if the ontology declares no relation types — there is no
  open-ended fallback (see [ADR-0037](adr/0037-relation-classification-abstention-writes-unclassified.md)).
- **Abstention is an honest, real write of `UNCLASSIFIED`.** If the LLM cannot map a fact to any
  declared type, the edge's `relation_type` is set to the literal string `UNCLASSIFIED` — never a
  force-assigned nearest match. This differs from `knowledge_reprocess_entity_types`, where an
  unclassifiable entity is simply left unchanged (see ADR-0037).
- **`scope`** controls candidates: `"untyped"` (default) — `relation_type` NULL/empty, the same
  predicate `backfill_relation_types` uses; `"off_ontology"` — untyped edges plus edges whose
  `relation_type` isn't a declared type (this naturally covers prior `UNCLASSIFIED` sentinels and
  `backfill_relation_types`'s fact-prefix pseudo-types with no special-casing); `"all"` — every
  edge in the group.
- **Idempotent.** An edge whose computed verdict already matches its current `relation_type`
  (including an edge already correctly `UNCLASSIFIED`) is left unchanged — no write, no WAL entry.
- **`dry_run: true`** returns `would_reclassify_count`, a `plan` array of per-edge
  `{edge_id, fact, old_type, new_type}` entries, and a `breakdown` object counting edges per
  assigned `new_type` (including an `UNCLASSIFIED` count) — without mutating the graph.
- **`dry_run: false` (apply)** returns `reclassified_count`, `unchanged_count`, and — since
  issue #332 — the same `breakdown` object as the dry-run path, so callers can see the per-type
  classification distribution (including how many candidates abstained to `UNCLASSIFIED`)
  without a separate dry-run call. `plan` and `would_reclassify_count` remain dry-run-only, since
  they describe a proposed mutation rather than one that already happened; `breakdown` is always
  present on a successful apply response, as `{}` when there were zero in-scope candidates.
- **Failed batches (issue #936).** Both response shapes also carry `failed_batches` and
  `failed_count` (see the entity-side description above). A failed batch's edges are skipped
  entirely — they are **not** written as `UNCLASSIFIED` (that sentinel is only for a classifier that
  answered "none fits") — and re-running the scope picks them up again. If every batch fails the
  call returns `success: false`.

### Semantic search maintenance (`backfill_summary_embeddings`)

**`knowledge_backfill_summary_embeddings`** (issue #470) computes `summary_embedding` for every
entity in `group_id` that has a non-empty `summary`, so entities created before this capability
existed become semantically retrievable by summary paraphrase — not just by name-vector or
full-text match. `knowledge_find_entities` already fuses a summary-vector match into its hybrid
retrieval for entities embedded going forward (both `knowledge_assert_entity` and the extraction
path embed `summary` on creation); this tool is what makes that retrieval available for entities
that predate the capability.

- **Every candidate is unconditionally re-embedded on each call.** There is no cheap way to tell
  "already has a real embedding" apart from "still carries the schema migration's zero-vector
  placeholder" from a stored `FLOAT[]` value alone, so re-running this backfills the same rows
  again. This is safe (idempotent in effect) but not free (an embedder round-trip per candidate,
  same as `knowledge_backfill_relation_types` and subject to the same no-batching caveat, #445) —
  use `dry_run: true` first to see the candidate count.
- **Holds an exclusive lock for the whole run, blocking all other reads and writes.** Unlike most
  admin operations, the summary-vector HNSW index is dropped for the run's duration and rebuilt
  at the end — this is the only way an indexed embedding column can be refreshed for existing
  rows at all (a plain `SET` on an HNSW-indexed column is rejected once the index exists). Prefer
  running this at a low-traffic time, especially for a large group.
- **`group_id` is required** (matching `knowledge_backfill_relation_types`'s convention):
  candidate selection and WAL attribution are both restricted to that one group; an omitted,
  `null`, or empty `group_id` is rejected rather than running database-wide or against the
  default group.
- **A partially-completed backfill is not an error.** Entities not yet processed simply retrieve
  via existing name/lexical behavior, exactly as before this issue — running the tool again
  covers more of the group each time.
- **A `knowledge_assert_entity` re-assert does not refresh `summary_embedding`.** A re-assert
  that changes an entity's `summary` leaves its `summary_embedding` as it was — the vector
  reflects whichever summary was embedded last (at creation, at an extraction merge, or at the
  most recent backfill run), not necessarily the current `summary` text. Re-run this tool to bring
  a changed summary's vector back in sync. (Extraction merges *do* refresh it: when extraction
  folds a new description into an existing entity the merged summary is consolidated into one
  bounded description of at most 600 characters and re-embedded in the same write — ADR-0651.)


### Repairing zero-vector rows (`reembed_missing`)

**`knowledge_reembed_missing`** (issue #809, [ADR-0809](adr/0809-reembed-missing-zero-vectors.md))
re-embeds exactly the rows that were stored with a fallback zero vector because the embedder failed
during WAL replay. Such a row is invisible to vector search until repaired. Replay records each one
durably as `(group, kind, uuid)`; `knowledge_status` reports the per-group count as
`wal_groups.<gid>.zero_vector_rows` (#808), and this tool acts on that record. Unlike
`knowledge_backfill_summary_embeddings` it does not touch rows that are fine, and unlike a full
`knowledge_rebuild_from_wal` it takes time proportional to the number of recorded rows plus one
index rebuild per affected kind.

Parameters:

| Param | Type | Notes |
|-------|------|-------|
| `group_id` | string, required | The group whose recorded rows are repaired. Subject to `--writable-groups`: an unlisted group is refused before any embedder call, `dry_run` included. |
| `kinds` | array, optional | Any non-empty subset of `name` (entity name), `summary` (entity summary), `fact` (relationship fact), `content` (episode content). Default: all four. An invalid value is rejected, naming the valid ones. |
| `dry_run` | bool, default `false` | Report per-kind `candidates` only: no embedder call, no write, no record change, no index change. |

Result:

```json
{
  "group_id": "g1",
  "dry_run": false,
  "kinds": {
    "name":    {"candidates": 12, "reembedded": 11, "failed": 1, "skipped_no_source": 0},
    "fact":    {"candidates": 0,  "reembedded": 0,  "failed": 0, "skipped_no_source": 0},
    "summary": {"candidates": 0,  "reembedded": 0,  "failed": 0, "skipped_no_source": 0},
    "content": {"candidates": 0,  "reembedded": 0,  "failed": 0, "skipped_no_source": 0}
  }
}
```

All four kinds are always present. `candidates` is the number of recorded rows of the kind, so
`reembedded + failed + skipped_no_source = candidates` and a `dry_run` reports what a real run would
attempt. The envelope can also carry `cancelled: true`, `index_rebuild_errors` (see below) and
`write_error`.

- **What is repaired and how.** Each recorded row is re-embedded from the source text stored on the
  same row, through the embedder's document role and instruction profile, using the same bounded
  retry, backoff and failure-splitting policy as replay (`LCG_REPLAY_EMBED_RETRIES`,
  `LCG_REPLAY_EMBED_BACKOFF_MS`, `LCG_REPLAY_EMBED_BACKOFF_MAX_MS` — the names say "replay" but they
  apply here too). A text the embedder cannot process fails only its own row.
- **`failed`** — the embedder failed for the row, returned a vector of the wrong dimension, with a
  non-finite value or all zeros (never written), the write failed, or the row's text changed after
  it was read (a vector from stale text is never written). It stays recorded; run the tool again.
- **`skipped_no_source`** — the recorded row no longer exists (its stale record entry is removed), or
  it exists but has empty/whitespace text or belongs to another group (it stays recorded).
- **The record.** A repaired row is removed from the record, so `zero_vector_rows` in
  `knowledge_status` drops by that amount; after a full repair it is `0`. Rows not in the record are
  never modified.
- **Index cost: read this before running it.** All four embedding columns carry a database-wide
  vector index, and a plain write to an indexed column is rejected. The tool therefore finishes all
  embedding first, with no lock held and no index touched, and only then takes the exclusive write
  lock, drops **only the indexes of kinds that have something to write**, writes, and rebuilds them.
  Because those indexes span *all* groups, repairing one group blocks writes everywhere, and vector
  search for every group waits for the rebuild, while the index is down. With nothing to write — no
  candidates, or every embed failed — no index is dropped and no repair write lock is held (removing stale record entries takes the write lock only briefly). Run `dry_run: true`
  first and prefer a low-traffic time for a large database.
- **If an index rebuild fails** the result still carries the counters (the rows are already written)
  plus `index_rebuild_errors: [{"kind", "error"}]`, the service's "indexes built" state is left
  `false`, and the next search rebuilds all indexes automatically. That search pays for a rebuild
  proportional to database size.
- **Cancellation.** Closing the client connection (or shutting the service down) cancels between
  embedding windows, before anything is written, and the result carries `cancelled: true`. Once the
  write phase has started it always finishes and rebuilds, so a cancel never leaves an index dropped.
- **Not recorded in the WAL.** Vectors are a local cache recomputed on replay (ADR-0526), so the
  repair writes in place and adds nothing to the WAL.
- **Out of scope.** Renamed entities and changed source text are not detected, and zero-vector rows
  that are not in the record are not found. Emits MCP progress notifications (`phase`:
  `embedding`, then `writing`) when called with a progress token.

### Cross-group pointers (`add_cross_group_edge`, `rebind_pointers`)

`knowledge_add_cross_group_edge` creates an edge whose endpoint(s) may live in a `group_id`
other than the edge's own — the hub/layer-graph topology introduced by issue #369 (see
[ADR-0369](adr/0369-resolvable-cross-group-pointers.md)). Every intra-group edge write
(`knowledge_add_episode`, `knowledge_process_chunk`, and every other existing write path) is
completely unaffected: pointers only ever exist on edges created through this tool.

- **Each endpoint is either a bare UUID or a name to resolve.** `{"uuid": "..."}` names an
  entity already known to live in the edge's own `group_id` — no resolution, no pointer. `
  {"source_group_id": "...", "endpoint_name": "..."}` names a *foreign* endpoint: it is resolved
  by case-insensitive name lookup against that group (the same authority
  `get_entity_by_name_ci_with_scan_fallback` uses for extraction-time endpoint resolution, per
  [ADR-0283](adr/0283-name-index-scan-fallback-for-endpoint-authority.md)), and the edge carries
  a `cross_group_pointers.{src,dst}` object recording the assertion (`source_group_id`,
  `endpoint_name`, plus an optional `endpoint_kind`) and the resolution cache (`resolved_uuid`,
  `bound_at_seq`, `binding_state`). Top-level `source_kind` / `target_kind` (issue #615) pin a
  foreign endpoint to an entity kind: a kind-pinned pointer resolves within that kind only and stays
  `bound` when a same-named entity of another kind appears; a kind-less pointer resolves across all
  kinds and becomes `ambiguous` (no hop) once a second kind shares the name. A kind on a `{uuid}`
  endpoint is rejected. If a pinned kind no longer exists the pointer is `unbound`.
- **A foreign endpoint that doesn't currently resolve is `unbound`, not dropped.** Unlike
  ordinary extraction (which hard-drops an unresolvable endpoint at commit — see
  [ADR-0051](adr/0051-edge-endpoint-salvage-and-deferred-drop.md)), the edge is still created;
  only the hop to that side is missing until the target group is (re)built — which re-binds it
  automatically, see `knowledge_rebuild_from_wal` — or a `knowledge_rebind_pointers` call resolves
  it. A `binding_state` of `ambiguous` means more than one entity currently matches the name —
  also retained, also missing that hop, never a silently-guessed winner.
- **A bare-UUID endpoint that turns out to belong to a different group than the edge is
  rejected** before any write happens — this is what keeps a cross-group edge from silently
  losing its pointer fields the first time a caller passes a UUID instead of a name.
- **`knowledge_rebind_pointers`** (`{"source_group_id": "..."}`, required) re-resolves every
  pointer whose `source_group_id` matches, after that source group's own hydration, incremental
  replay, or refresh cycle — including an ordinary `knowledge_rebuild_from_wal` targeting that one
  group, not only a full purge-and-rehydrate (issue #378). Since issue #741 every successful
  `knowledge_rebuild_from_wal` already runs this pass for the rebuilt group and reports it as
  `cross_group_rebind`, so a manual call is only needed after hydrating a group by some other
  route (e.g. assertion-API writes). A pointer currently `bound` is skipped
  once its `bound_at_seq` is already at or past `source_group_id`'s **own** applied WAL position —
  never any other group's, even when the edge carrying the pointer lives in a third, different
  group — this staleness gate is what makes a second call with no intervening change to
  `source_group_id`'s stream a true no-op for pointers that are already correct. A pointer
  currently `unbound` or `ambiguous` is always re-resolved regardless of `bound_at_seq` (issue
  #392): a known-broken pointer is repaired unconditionally, since the position comparison alone
  cannot tell "nothing changed" apart from "the source group was purged and then restored to the
  same position the pointer was originally bound at." A resolution that would create a self-loop
  or duplicate an existing directed edge invalidates the edge instead of writing a broken or
  redundant one, reusing `knowledge_merge_entities`'s own self-loop/dedup handling rather than a
  new policy. Returns `{checked, bound, unbound, ambiguous, invalidated_self_loop,
  invalidated_duplicate, staleness_skipped}` — `staleness_skipped` counts pointers skipped by the
  gate above, distinct from `checked` (pointers actually re-resolved), so a `checked: 0` result is
  never ambiguous about whether anything was examined.
- **Unbound and ambiguous edges are excluded from normal reads.** Every existing two-hop
  traversal, search, and MCP read path requires both hops to exist — a pointer that hasn't
  resolved is invisible the same way any other incomplete edge would be, no special-casing
  needed. Aggregate counts are visible via `knowledge_status`'s `cross_group_pointers: {bound,
  unbound, ambiguous}` field, so a refresh in progress is observable without a dedicated
  inspection endpoint.

### Ingestion results (`process_chunk`)

**Progress (issue #861, feature `chunk_progress`).** With a non-null `_progress_token` param,
`knowledge_process_chunk` streams `{"type":"progress","phase":"embed"|"extract"|"commit"}` lines
before the terminal result, in that order, each only if the phase runs. `embed` and `extract` are
emitted together as start-of-phase markers (the service runs them concurrently); `commit` is sent
once the group write lock is held, after which the write cannot be cancelled: a request still
waiting for the lock behind another writer has not sent `commit` and is still cancellable. A request
that returns early sends no frame for a phase that never ran: an unchanged resubmission
(`unchanged_noop`) or a validation error sends none, only the terminal response. Without the token
nothing changes. These names are the single-chunk vocabulary; `knowledge_process_document` keeps
its own (`chunked` / `extracting` / `committing`). The frames carry no token; correlate by
connection (see [Connections, concurrency and timeouts](#connections-concurrency-and-timeouts-issue-861)).
A client that disconnects mid-request cancels it before commit (feature `cancel_on_disconnect`).
While a request that sent a token is otherwise silent (the LLM call between `extract` and
`commit`), the service writes `{"type":"progress","phase":"heartbeat"}` about every 10 s, so a
client with a per-line idle read timeout (as the attached MCP backend has, 30 s by default) keeps
its connection and the ingest alive. Ignore unknown `phase` values; token-less requests get none.
A request that [joined](#joining-a-duplicate-in-flight-request-issue-914) an identical in-flight one
receives heartbeats only. A terminal `deadline_exceeded` error (`-32006`) ends a streaming request
like any other error; frames sent before it stay valid.

`knowledge_process_chunk` reports what it could not write, not only how much. Two additive
result fields exist for that, both introduced in 0.13.2.

- **`dropped_edges` reports the edges behind `edges_dropped_unresolvable`.** An extracted edge
  whose source or target endpoint resolves to no entity — neither in the current extraction batch
  nor in the persisted graph — is dropped rather than written
  ([ADR-0051](adr/0051-edge-endpoint-salvage-and-deferred-drop.md)). `edges_dropped_unresolvable`
  counts those drops; `dropped_edges` describes them, with one entry per counted edge, in
  extraction order:

  ```json
  {
    "edges_dropped_unresolvable": 1,
    "dropped_edges": [
      {
        "source_name": "Ada Lovelace",
        "target_name": "Analytical Engine",
        "relation_type": "WROTE_NOTES_ON",
        "fact": "Ada Lovelace wrote the first published algorithm for the Analytical Engine.",
        "unresolved_endpoint": "target"
      }
    ]
  }
  ```

  `unresolved_endpoint` is `"source"`, `"target"`, or `"both"`. `relation_type` may be `null`,
  mirroring the fact that it is already optional on an extracted edge before resolution is
  attempted. The dropped edge's content is not persisted anywhere, so this result is the only
  place it appears — a consumer that wants to tell a user which fact was lost must read it here
  rather than recover it later. **`dropped_edges` is always present**, an empty list when nothing
  was dropped, so it can be iterated unconditionally. `edges_dropped_unresolvable`'s existing
  meaning is unchanged, and a caller reading only the count is unaffected (issue #411).

- **`entities_dropped_source_id` counts extracted entities dropped for being named after the
  episode's own source ID or a cited note ID (issue #824).** An entity whose normalised name (case,
  surrounding punctuation / `[[ ]]`, path prefix, one `.md`/`.markdown`/`.mdx`/`.txt` extension)
  equals the chunk's own slug-shaped note ID (no whitespace, containing a `-`, `_` or digit; a note
  named after its subject, such as `Alice.md`, has none) — the `source_file`, `doc_id`, or the
  `chunk_id` before its `#<n>` suffix — is the model extracting the note itself and is dropped,
  together with any edge touching it. So is an entity whose name is, verbatim (before
  normalisation), an all-lowercase, space-free, ID-shaped `[[wikilink]]` target in the chunk text
  (a citation such as `Sources: [[project-quill-core-1]]`) *and* the source ID of a note already
  ingested in the same group. `[[GPT-4]]`, `[[Quill Core]]` and `[[machine-learning]]` (no such
  note) are kept. The host-asserted `Document`/`Source` entity is the supported way to represent
  the note. The count is a top-level field, always present (`0` when nothing was dropped); the
  discarded edges are *not* counted in `edges_dropped_unresolvable`.

- **`edges_dropped_self_loop` counts edges dropped because both endpoints resolved to one entity.**
  Two differently named endpoints can resolve to the same entity UUID (through dedup merges or
  salvage); inserting that edge would create a self-loop, so Phase C drops it. The count is a
  separate top-level field, always present, and these edges are *not* in `dropped_edges` or
  `edges_dropped_unresolvable`. (Edges whose endpoint *names* are identical are filtered earlier
  and never counted, except under an ontology, where they are stored as literal-object self-loops;
  see `edges_literal_object` below.) Separately, an off-list edge endpoint that already exists exactly (same
  group, case-insensitive) in the stored graph resolves to that entity and is never salvaged onto
  a similar entity of the current chunk; a name stored under more than one eligible kind is dropped
  as ambiguous rather than salvaged
  ([ADR-0666](adr/0666-exact-graph-match-and-uuid-self-loop-guard.md)).

- **`edges_swapped` and `edges_signature_mismatch` report the endpoint direction check (#816).**
  Two additive top-level counters, always present. `edges_swapped` counts edges stored with their
  endpoints exchanged because they fit the relation's declared signature only when reversed;
  `edges_signature_mismatch` counts edges stored unchanged but marked `"signature_mismatch": true`
  in their `attributes` because they fit in neither direction. No edge is dropped by this check.
  Both are `0` for an ontology that declares no signature. Swaps made by an inverse alias
  (strict mode) are not counted here. See [Ontology → Edge direction](ontology.md#edge-direction).

- **`edges_literal_object` and `edges_suspected_misattachment` report literal-valued facts (#823).**
  Two additive top-level counters, always present. Under an ontology with an extractable relation
  type, `edges_literal_object` counts edges stored as a **self-loop** on one entity because the
  model emitted a literal-valued fact about it ("Marlin Core has a monthly budget of $4,200") with
  the same name on both ends; each such edge carries `"literal_object": true` in its `attributes`.
  Admission is by name equality alone (the fact is not checked for a value), so this is an upper
  bound on genuine literal-valued facts. It is always `0` with no ontology, where a self-reference
  is still dropped.
  `edges_suspected_misattachment` counts edges between two different entities, in every mode,
  stored unchanged but marked `"suspected_misattachment": true` because their fact states a literal
  value (a digit or currency symbol) without naming both endpoints. Neither drops an edge. A
  self-loop's endpoints have the same UUID in `knowledge_get_edges_by_group` and the other edge
  reads. See [Ontology → Literal-valued facts](ontology.md#literal-valued-facts) and
  [ADR-0823](adr/0823-literal-object-edges-as-self-loops.md).

- **`edges_literal_repointed` and `edges_literal_misattached` report the literal self-loop check
  (#950).** Two additive top-level counters, always present (`0` with no ontology).
  `edges_literal_repointed` counts self-loops whose fact names exactly one other entity of the
  chunk: they were stored as an ordinary edge to that entity with
  `"repointed_from_literal": true` and are *not* in `edges_literal_object`.
  `edges_literal_misattached` counts self-loops kept but marked `"suspected_misattachment": true`
  (the fact names several entities, or the relation has `literal_object: false` and no
  `literal_target` relation exists); they are also in `edges_literal_object`, and not in
  `edges_suspected_misattachment`. A value moved to the ontology's `literal_target` relation is in
  `edges_literal_object` only. Advertised by the `literal_object_repoint` feature. See
  [Ontology → Literal-valued facts](ontology.md#literal-valued-facts) and
  [ADR-0950](adr/0950-literal-object-repoint-and-flag.md).

- **`edges_group_collapsed` and `edges_group_flagged` report group-statement cliques (#957).** Two
  additive top-level counters, always present (`0` with no ontology). A *group clique* is at least
  three edges of one chunk that share a relation type and a normalised fact text and whose endpoints
  cover every pair of three or more participants (the pairwise edges a sentence such as "A, B, C and
  D discussed X" is sometimes extracted as). `edges_group_collapsed` counts clique edges that were
  **not stored** because every participant also has an edge to an entity outside the group (the topic
  or meeting); they are not in `edges_extracted` and have no `dropped_edges` entry.
  `edges_group_flagged` counts clique edges that **were stored** with `"group_statement": true` in
  their `attributes`, because some participant has no such edge; they are in `edges_extracted`.
  Advertised by the `group_statement_collapse` feature. See
  [Ontology → Group statements](ontology.md#group-statements-957) and
  [ADR-0957](adr/0957-group-statement-collapse.md).

- **`edges_endpoint_duplicate_tie` reports edges stored on a tie-broken duplicate endpoint (#1005).** An
  additive top-level counter, always present. An edge endpoint that is not in the chunk's own
  entity list is resolved against the stored graph. When the graph holds that name more than once
  under **one kind** (same group, same kind, same case-insensitive name: a race duplicate, or one
  that predates the commit-time re-check), the edge is stored on the earliest-ingested holder
  (earliest `ingested_at`, then lowest `uuid`), and the counter counts that edge once. Such an edge
  was already stored on one holder, chosen by `created_at`, then `uuid`; the change makes the choice
  follow commit order and reports it, and does not change `edges_dropped_unresolvable`. A name held under **more than one kind** (a `Person` "Aurora" and a project "Aurora")
  is still ambiguous: the edge is dropped and counted in `edges_dropped_unresolvable`, as before.
  The counter is `0` when no endpoint has a same-kind duplicate. See
  [ADR-1005](adr/1005-commit-time-exact-name-re-resolution.md).

- **`warning` reports oversized input.** A `chunk_text` longer than the advisory threshold
  (`LCG_CHUNK_TEXT_ADVISORY_MAX_CHARS`; see [Configuration](configuration.md#environment-variables))
  adds a `warning` field naming the actual and recommended
  character counts, and emits a `chunk_text_oversized` telemetry event. This is visibility only:
  nothing is truncated or split, and the call succeeds as it did before, unless `chunk_text` is
  over the hard cap `LCG_CHUNK_TEXT_MAX_BYTES`, which is refused with
  `chunk_text_too_large` (see [Request limits](#request-limits), #293). The
  `warning.message` points at `knowledge_process_document` (issue #862): send a whole document or
  a long page there and the server chunks it for you (see
  [Document mode](#document-mode-send-the-whole-document-the-server-does-the-diff-issue-785)).
  The client is not asked to split it by hand (issue #407, reworded by #862).

- **`dedup_paths` reports how this chunk's entities were resolved.** An additive object of
  per-path tallies for the chunk's Phase B entity resolution
  ([ADR-0650](adr/0650-identifier-mismatch-veto-for-extraction-dedup.md)), always present:

  ```json
  {
    "dedup_paths": {
      "exact_name": 3,
      "embedding_merge": 1,
      "vetoed": 2,
      "adapter_rejected": 0,
      "llm_confirmed": 0,
      "llm_rejected": 0,
      "llm_unavailable": 0,
      "salvage_vetoed": 0,
      "short_name": 0,
      "short_name_ambiguous": 0,
      "short_name_document": 0,
      "alias": 0,
      "alias_ambiguous": 0,
      "commit_rebind": 0,
      "commit_rebind_ambiguous": 0
    }
  }
  ```

  `exact_name` counts entities merged by the exact case-insensitive name match;
  `embedding_merge` counts embedding-path merges where a candidate survived the identifier veto
  and the dedup adapter confirmed it; `vetoed` counts entities that had above-threshold
  embedding candidates, all of which were rejected by the identifier-mismatch veto (names
  differing by a number or identifier, such as `ADR 2018` / `ADR 2019`, or by a distinct short
  all-caps code such as `ACDS` / `ACDM`), so a new entity was
  inserted; `adapter_rejected` counts candidates that survived the veto but were rejected by
  a non-LLM (custom) dedup adapter; `llm_confirmed`, `llm_rejected` and `llm_unavailable` count
  candidates judged by the [LLM dedup check](configuration.md) (`LCG_DEDUP_LLM`,
  [ADR-0652](adr/0652-llm-verified-extraction-dedup-via-extractor.md)) as duplicate (merged),
  distinct (inserted) and unanswerable — error, timeout or malformed answer — (inserted); when the
  check is off, a surviving candidate merges and counts as `embedding_merge`; `salvage_vetoed` counts off-list edge endpoints whose salvage candidates
  were all vetoed. `short_name` counts first-name mentions merged into the one same-type full-name
  entity of the same episode before resolution runs
  ([ADR-0958](adr/0958-short-name-resolution.md), types with `short_name_resolution: true` only; a
  merged mention increments only this counter, not one of the paths above); `short_name_ambiguous`
  counts short names skipped because two or more distinct longer names qualified, or the name is
  shared with an entity of another type, and also a short name whose document-scope lookup found
  two or more qualifying full names. `short_name_document` counts first-name mentions resolved,
  in a Phase B step before the exact-name and alias steps, to the one same-type entity mentioned
  by a live episode of the same `doc_id` whose name they are a strict whole-token prefix of
  ([ADR-0973](adr/0973-document-scoped-short-name-resolution.md), feature
  `short_name_resolution_document`); it skips the veto, embedding and LLM steps, records no alias,
  and is `0` for an episode with no `doc_id`. All three are `0` for an ontology that does not opt in.
  `alias` counts names resolved through exactly one entity's alias, or through a merged-away name's
  live survivor ([ADR-0959](adr/0959-entity-aliases.md), `entity_aliases`); the embedding, veto and
  LLM steps are skipped for these. `alias_ambiguous` counts names that matched the alias of more than
  one entity of the same kind: nothing merges and the entity is inserted. Both are `0` for a graph
  with no aliases. `commit_rebind` counts new entities the write-lock re-check at commit bound to
  the one committed entity a concurrent ingest had created since this chunk's lock-free resolution
  ([ADR-1005](adr/1005-commit-time-exact-name-re-resolution.md)); it overlays the path that classed
  the entity new rather than being a path of its own, and is `0` when requests run one at a time.
  `commit_rebind_ambiguous` counts new entities for which several committed entities held the name
  or alias at commit: nothing is bound and the entity is inserted (an alias-only ambiguity already
  counted in `alias_ambiguous` is not counted again). Both are additive and, on
  `knowledge_process_document`, summed across its chunks. The tallies are per chunk; sum them across
  chunks for a run total.

### Progress notifications

Every frame a streaming method writes has a published schema,
`<method>.progress.schema.json`, a `oneOf` over the frame shapes that method emits (each requires
`type: "progress"`; where the code sets `phase`, `phase` is required with its literal value). For
`knowledge_process_chunk`, `knowledge_process_document` and `knowledge_process_batch` the transport
also writes `{"type":"progress","phase":"heartbeat"}` frames to keep the call alive; those three
schemas include that variant (the other seven streaming methods forward handler frames only). `knowledge_rebuild_from_wal`'s frames count replayed
mutations as `mutations_replayed_so_far`; its final result and `health_check`'s busy `progress`
object use the different name `mutations_replayed`. Each is documented in its own schema, so check the
right one.

Over the socket, `knowledge_process_chunk`, `knowledge_process_document` and
`knowledge_process_batch` also stream progress when given `_progress_token`; see
[Ingestion results](#ingestion-results-process_chunk) and
[Parallel extraction and ordered batches](#parallel-extraction-and-ordered-batches-issue-1006-feature-ordered_ingest).
Those three are not bridged to MCP progress notifications.

The seven long-running operations — `knowledge_rebuild_from_wal`, `knowledge_canonicalize_relations`,
`knowledge_backfill_relation_types`, `knowledge_backfill_summary_embeddings`,
`knowledge_reembed_missing`, `knowledge_reprocess_relation_types`, and `knowledge_reprocess_entity_types` — bridge to MCP
progress notifications when the client
attaches a progress token to the `tools/call` request (`_meta.progressToken`), in both
standalone and attached mode. Without a progress token, these calls simply block until they
complete, same as over the socket protocol. In attached mode, each progress notification also
re-arms `LCG_ATTACHED_CALL_TIMEOUT_MS`'s per-read-line idle timer (see
[DB-access modes](#db-access-modes) above), so a progress-tracked call isn't falsely reported as
timed out just because it runs longer than that timeout in total.

### Example MCP client config

```json
{
  "mcpServers": {
    "liminis-context-graph": {
      "command": "liminis-context-graph",
      "args": ["--mcp-stdio", "--scope=read,write"],
      "cwd": "/path/to/your/workspace"
    }
  }
}
```

To attach to an already-running socket service instead of opening the DB directly:

```json
{
  "mcpServers": {
    "liminis-context-graph": {
      "command": "liminis-context-graph",
      "args": ["--mcp-stdio", "--connect", "/path/to/your/workspace/.lcg/service.sock", "--scope=read"]
    }
  }
}
```

See [ADR 0035](adr/0035-mcp-stdio-transport.md) for the transport's internal architecture.

To point the embedder used by an MCP-launched instance at a different backend (a local
OpenAI-compatible server, a hosted provider with an API key, or a non-default sidecar socket),
see [MCP client config recipes](configuration.md#mcp-client-config-recipes) in Configuration.
