---
layout: default
title: Integrator Guide
---

# Integrator Guide

This guide is for a developer building a **client** of `liminis-context-graph` (LCG): something
that ingests text, searches it, shows what an entity is connected to, and removes content again.
LCG has about 60 methods; a client like that needs nine of them. This page names those nine,
shows how to connect, and says which parameters to set. It links to the
[IPC & MCP Reference](ipc-mcp-reference.md) for every field instead of repeating it, so the
reference stays the one place a response shape is defined.

Before you build anything, check the list of methods below. Most of the features a first client
tries to rebuild already exist: deleting by source (`knowledge_delete_by_source`), ingesting a
whole page (`knowledge_process_document`), per-episode `attributes` and `title`, and listing the
entities of a source (`knowledge_get_entities_by_source`).

## The minimal client profile

These nine methods are the **minimal client profile**. LCG keeps their names, required
parameters, result fields and error codes compatible across releases
([ADR-0862](adr/0862-minimal-client-profile-compatibility.md)). Everything else may change in a
minor release; build against these and you do not need to track it.

| Method | Use it to | Scope |
|---|---|---|
| `knowledge_capabilities` | Ask the running server what it is and what it supports. | read |
| `health_check` | Check that the server is alive, and ready for reads or writes. | not an MCP tool |
| `knowledge_process_chunk` | Ingest one chunk of text (and re-send it to update it). | write |
| `knowledge_process_document` | Ingest a whole document or web page, and re-send it to update it. | write |
| `knowledge_retire_document` | Stop believing a document that no longer exists, without deleting it. | write |
| `knowledge_delete_by_source` | Destroy everything ingested from a source. | write |
| `knowledge_search_passages` | Search the ingested text. | read |
| `knowledge_find_entities` | Search entities by name or meaning, and get the `uuid` that `knowledge_get_entity_neighbors` needs. | read |
| `knowledge_get_entity_neighbors` | Show an entity's connected facts and neighbouring entities. | read |

`health_check` is dispatched on the socket but is **not** an MCP tool, so an MCP client cannot call
it; it uses `knowledge_status` and `knowledge_capabilities` instead (see [Health](#health)).

The same list, in the form the compatibility test reads. Do not edit one without the other; the
test fails when this block and the test's list disagree.

<!-- minimal-profile:begin -->
```text
health_check
knowledge_capabilities
knowledge_delete_by_source
knowledge_find_entities
knowledge_get_entity_neighbors
knowledge_process_chunk
knowledge_process_document
knowledge_retire_document
knowledge_search_passages
```
<!-- minimal-profile:end -->

What the guarantee covers, and what it does not, is in the ADR. In short: method names, required
parameters, the names and types of result fields and the documented error codes (for example
`document_too_large`) stay; new optional parameters and new result fields may be added at any
time, so **ignore fields you do not know**.

## Connecting

**Socket.** The service listens on `<workspace>/.lcg/service.sock`, a Unix domain socket. On
Windows it is a named pipe whose name is written to `.lcg/service.endpoint`
([Windows: named pipe](ipc-mcp-reference.md#windows-named-pipe)). `LCG_SOCKET_PATH` overrides the
location. The socket has no authentication; anything that can open it can use it, so its
protection is the filesystem permissions of `.lcg/`. A client that cannot open the socket — a
sandboxed macOS app — uses the opt-in loopback TCP listener instead, which does require a token
(see [Sandboxed macOS apps](#sandboxed-macos-apps-replacing-a-socat-bridge) below).

**Framing.** [JSON-RPC 2.0](https://www.jsonrpc.org/specification), one JSON object per line, in
each direction, terminated by `\n`. A request needs `jsonrpc`, `id`, `method` and `params`:

```python
import json, socket

s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(".lcg/service.sock")
f = s.makefile("rw", encoding="utf-8", newline="\n")

def call(method, params=None, id=1):
    f.write(json.dumps({"jsonrpc": "2.0", "id": id, "method": method, "params": params or {}}) + "\n")
    f.flush()
    reply = json.loads(f.readline())
    if "error" in reply:
        raise RuntimeError(reply["error"])
    return reply["result"]
```

A failure comes back as a JSON-RPC `error` object with a `message`; some messages begin with a
stable code, such as `document_too_large:` or `empty_document:`.

**One request at a time per connection.** The service answers the requests on a connection
strictly in order. A search sent on the same connection as a slow ingest waits behind it. Open a
second connection for reads, and one connection per concurrent ingest. Connections do not block
each other. The service does not pipeline several requests on one connection and answer them out of
order (considered and declined, [ADR-0914](adr/0914-declined-pipelining-on-one-connection.md)), so
"open N connections" stays the way to run N requests at once. See
[Connections, concurrency and timeouts](ipc-mcp-reference.md#connections-concurrency-and-timeouts-issue-861).

**Timeouts.** Ingest time is dominated by the embedder and the LLM, so there is no fixed bound.
Pass your budget as **`deadline_ms`** (feature `process_deadline`): a request that cannot reach
commit in time fails with code `-32006` (if the deadline passes after commit has begun, the commit
finishes and the result says `"deadline_exceeded": true`). A `knowledge_process_chunk` that fails
this way has written nothing, so a retry is safe. A `knowledge_process_document` leaves the units it
already extracted as pending (never believed) rows and is resumable: resend the same document while
`units_done` grows. Alternatively, send `"_progress_token": "x"` and treat silence as the timeout;
the service streams progress lines and a `heartbeat` about every 10 seconds. If a call times out
client-side, **close the connection** and retry on a new one: closing cancels the original if it
has not reached commit (a commit already under way finishes, and the identical retry is then a
no-op, `unchanged_noop`), and an identical `knowledge_process_chunk` still in flight is joined
rather than extracted twice (`"joined": true`, feature `chunk_join_inflight`). Keep reading while a request
runs; a client that stops reading is treated as disconnected. See
[Deadline](ipc-mcp-reference.md#deadline-deadline_ms-issue-914) and
[Joining a duplicate in-flight request](ipc-mcp-reference.md#joining-a-duplicate-in-flight-request-issue-914).

An MCP client uses `--mcp-stdio` instead of the socket and gets the same methods as tools; the
rest of this guide applies unchanged
([MCP-over-stdio transport](ipc-mcp-reference.md#mcp-over-stdio-transport)).

### Sandboxed macOS apps (replacing a `socat` bridge)

The macOS App Sandbox denies `connect()` to a Unix domain socket outside the app's container, and
no entitlement or exception lifts that, so a sandboxed app, and every helper it spawns (they inherit
the sandbox), cannot reach `.lcg/service.sock`. The workaround used to be a hand-made bridge such as
`socat TCP-LISTEN:44100,bind=127.0.0.1,fork,reuseaddr UNIX-CONNECT:$HOME/.lcg/service.sock`: an
extra process that can fail, and one that lets every local process in with no check at all. Use the
service's own **loopback TCP listener** instead (macOS and Linux, issue #1042). It speaks the same
protocol, beside the socket, and every connection must authenticate with a token first.

**1. Start the daemon with a fixed port and a token file the app can read.**

```sh
liminis-context-graph --listen-tcp 127.0.0.1:44100 \
    --tcp-token-file "$HOME/Library/Group Containers/<TEAM>.<group>/lcg/service.token"
```

- A **fixed port** means the app needs no discovery. (With port `0` the bound port is written to
  `.lcg/service.tcp.json` beside the socket, which a sandboxed app usually cannot read; that form
  suits non-sandboxed clients.) A known port is safe to squat on only in a limited way: the
  handshake below never sends the token, and the client checks the server's proof before sending
  any request. So a process that binds the port while the daemon is down learns nothing about
  the token, though it can make connections fail until the daemon is back. Both proofs cover the
  port, so a squatter cannot relay your session to the daemon on another port either; with port
  `0`, still re-read the endpoint file before every dial (see the threat model). Run the daemon
  under a supervisor that
  restarts it at once. See [the threat model](operations.md#loopback-tcp-listener-threat-model).
- The **token file** must be somewhere the app may read. Two ways:
  - Put it inside a location the app already has access to, such as an **App Group container**
    the app belongs to, with `--tcp-token-file` (or `LCG_TCP_TOKEN_FILE`). The daemon creates it
    there, mode `0600`, on first start. Since macOS 15, a process outside the group touching a
    group container may trigger a privacy prompt for the daemon; this has not been verified with
    the listener.
  - Or keep the default (`~/.lcg/service.token`, beside the socket) and have the user grant the
    app access to that file (or `~/.lcg/`) once through an open panel, storing a
    **security-scoped bookmark** so the grant survives relaunches.
- For a daemon shared by several clients, use the machine-wide layout in
  [Operations](operations.md#loopback-tcp-listener-threat-model): a fixed
  `LCG_SOCKET_PATH=~/.lcg/service.sock`, so the token and endpoint files sit at
  `~/.lcg/service.token` and `~/.lcg/service.tcp.json`.

**2. Give the app the network-client entitlement.** Outbound TCP, even to `127.0.0.1`, needs
`com.apple.security.network.client` in a sandboxed app's entitlements.

**3. Connect, run the handshake, then use the protocol as usual.** The token never crosses the
connection (wire format:
[IPC reference: Loopback TCP](ipc-mcp-reference.md#loopback-tcp-issue-1042)):

1. Read the server's `auth_challenge` greeting and its `server_nonce`.
2. Send `auth` with a fresh random `client_nonce` and
   `proof = HMAC-SHA256(token, "lcg-tcp-client" || port || server_nonce || client_nonce)`.
3. Check the reply's `server_proof` against
   `HMAC-SHA256(token, "lcg-tcp-server" || port || client_nonce || server_nonce)` **before sending
   anything else**. If it is missing or wrong, the peer is not the service: close the connection.

The key is the token file's contents with the trailing newline removed. `port` is the port you
dialled, as 2 bytes, big-endian (44100 is `ac 44`); it stops a squatter relaying your session to
the daemon on another port. The port and the nonces are hashed as raw bytes, after the ASCII
label. Detect support with the `tcp_listener` feature of
`knowledge_capabilities` (asked after authenticating).

```python
import hashlib, hmac, json, secrets, socket

key = open(TOKEN_FILE).read().rstrip().encode()
PORT = 44100
port = PORT.to_bytes(2, "big")  # the port dialled, bound into both proofs
mac = lambda label, a, b: hmac.new(key, label + port + a + b, hashlib.sha256).digest()

s = socket.create_connection(("127.0.0.1", PORT))
f = s.makefile("rw", encoding="utf-8", newline="\n")
greeting = json.loads(f.readline())          # {"method":"auth_challenge","params":{"server_nonce":…}}
server_nonce = bytes.fromhex(greeting["params"]["server_nonce"])
client_nonce = secrets.token_bytes(32)
f.write(json.dumps({"jsonrpc": "2.0", "id": 0, "method": "auth", "params": {
    "client_nonce": client_nonce.hex(),
    "proof": mac(b"lcg-tcp-client", server_nonce, client_nonce).hex()}}) + "\n")
f.flush()
reply = json.loads(f.readline())
if "error" in reply:            # -32008 auth_required / -32009 auth_failed; the server has closed
    raise RuntimeError(reply["error"]["data"]["reason"])
if not hmac.compare_digest(bytes.fromhex(reply["result"].get("server_proof", "")),
                           mac(b"lcg-tcp-server", client_nonce, server_nonce)):
    raise RuntimeError("endpoint is not the lcg service holding this token")
# ... now exactly like the socket: call("health_check"), call("knowledge_status"), ...
```

```swift
import CryptoKit
import Foundation

let token = try String(contentsOf: tokenURL, encoding: .utf8)
    .trimmingCharacters(in: .whitespacesAndNewlines)
let key = SymmetricKey(data: Data(token.utf8))
let port: UInt16 = 44100  // the port dialled, bound into both proofs
let portBytes = Data([UInt8(port >> 8), UInt8(port & 0xff)])  // 2 bytes, big-endian
func mac(_ label: String, _ a: Data, _ b: Data) -> Data {
    Data(HMAC<SHA256>.authenticationCode(for: Data(label.utf8) + portBytes + a + b, using: key))
}

// After reading the greeting line and hex-decoding params.server_nonce into `serverNonce`:
var clientNonce = Data(count: 32)
_ = clientNonce.withUnsafeMutableBytes { SecRandomCopyBytes(kSecRandomDefault, 32, $0.baseAddress!) }
let proof = mac("lcg-tcp-client", serverNonce, clientNonce)
// Send {"jsonrpc":"2.0","id":0,"method":"auth","params":{"client_nonce":<hex>,"proof":<hex>}}.
// Then, before sending any request, check the reply's result.server_proof (hex-decoded):
guard let serverProof, serverProof.count == 32,
      HMAC<SHA256>.isValidAuthenticationCode(serverProof,  // constant time
          authenticating: Data("lcg-tcp-server".utf8) + portBytes + clientNonce + serverNonce,
          using: key)
else { throw LCGError.notTheService }  // close the connection
```

- **Errors.** `-32009` (`auth_failed`) means the proof did not match, so the token is wrong: re-read the file (it changes
  only when an operator rotates it and restarts the daemon). `-32008` (`auth_required`) means the
  first line was not an `auth` request. Either way the connection is closed: open a new one. A
  connection that sends nothing for 10 s is closed without a reply.
- **Do not half-close.** Keep your write side open until you have read the response: over TCP the
  service treats read EOF as a disconnect and cancels an in-flight `knowledge_process_chunk`.
- **Never log the token**, and do not copy it anywhere less protected than its file. Anyone who
  can read it can call every method; see the
  [threat model](operations.md#loopback-tcp-listener-threat-model). For read-only access, use an
  MCP helper with `--scope=read` (below); the TCP listener itself has no scopes.

**4. An MCP helper inside the sandbox.** If the app reaches the service through an
`--mcp-stdio` helper it spawns, point the helper at the TCP listener:

```sh
liminis-context-graph --mcp-stdio --connect tcp://127.0.0.1:44100 \
    --tcp-token-file "<the same token file>" --scope=read
```

The helper authenticates on every dial (re-reading the token file each time), keeps its `--scope`
restriction, and is subject to the daemon's `--writable-groups`. A wrong or unreadable token file
makes the `tools/call` fail with an error naming the file, never the token. Use a fixed port: a
helper cannot follow a port-`0` daemon across restarts.

This path has been exercised by automated tests outside the sandbox; the sandboxed-app steps above
(entitlement, App Group or bookmark access) have not been verified from a real sandboxed app.

## Discover the server

Call `knowledge_capabilities` first. It takes no parameters, reads no database and answers even
when the service is degraded:

```json
{"server_version": "0.24.2", "protocol_version": 1,
 "features": ["cancel_on_disconnect", "…"], "methods": ["health_check", "…"]}
```

- `protocol_version` changes only on a breaking protocol change. Refuse to run against a version
  you do not know.
- `features` is a sorted, append-only list of stable strings. Test for a feature before you use
  what it adds, for example `process_document`, `retire_document`, `entity_provenance`,
  `walk_provenance`, `unchanged_noop`, `document_max_bytes_env`, `request_size_limits` and `read_paging`. A missing feature means an
  older server: fall back or tell the user.
- `methods` lists every method the dispatcher accepts, so a client never has to probe with a
  trial call.

The feature table is in [Capabilities](ipc-mcp-reference.md#capabilities).

**Contract-test your client against the schemas.** Every method has a published params schema and
result schema (and streaming methods a progress-frame schema), so validate the requests you build
and the responses you read against the release you pin; see
[Response contract](ipc-mcp-reference.md#response-contract-json-schemas-issues-852-and-937). Two run-time
behaviours help while you do:

- A request key the method does not read (a typo, or a name lcg does not support, such as `offset`
  where lcg reads `cursor`) is **not** silently dropped: the result carries a `warnings` entry naming
  it. Treat a `warnings` entry on a call you wrote as a bug in the call. In tests, send
  `"_strict": true` to have such a request rejected (`-32602`) before it does anything.
  See [Unknown params](ipc-mcp-reference.md#unknown-params-warnings-and-_strict).
- A method lcg does not have answers `Method not found: <name>` even when the database is degraded,
  so a missing method is never mistaken for an outage.

## Groups

A **group** (`group_id`) is a separate graph inside one workspace, with its own entities, episodes
and WAL stream. **Always pass your own `group_id`.** The default group `liminis` is the Liminis
app's own graph: anything you write there is entity-resolved together with the user's notes.
Omitting `group_id` on a write still works and goes to `liminis`, but the result carries a
`warnings` entry saying so, so you see it in testing (feature `implicit_default_group_warning`;
[Implicit default-group writes](ipc-mcp-reference.md#implicit-default-group-writes)).

What an omitted group means differs by method; for the profile methods:

| Method | Group parameter | If you omit it |
|---|---|---|
| `knowledge_process_chunk` | `group_id` | Writes to `liminis`, with a warning. |
| `knowledge_process_document` | `group_id` | Writes to `liminis`, with a warning. |
| `knowledge_retire_document` | `group_id` | **Refused.** Required. |
| `knowledge_delete_by_source` | `group_ids` (array) | **Refused.** Required and non-empty; there is no all-groups delete. |
| `knowledge_search_passages` | `group_ids` (array) | Searches **every** group. |
| `knowledge_find_entities` | `group_ids` (array) | Searches **every** group. |
| `knowledge_get_entity_neighbors` | `group_ids` (array) | Every group. |
| `knowledge_entity_context` | `group_ids` (array) | Every group; a `name` is resolved in the default group unless `group_ids` is given. |
| `knowledge_capabilities`, `health_check` | none | Takes no group. |

So: writes take a singular `group_id`, reads and deletes take a plural `group_ids` array, and a
read that omits it spans every group. Pass `group_ids: ["your-group"]` on every read, or you will
see other clients' data. An explicit `group_id: ""` is a distinct group, not the default. The
full table for all methods is
[Omitted-group behaviour per method](ipc-mcp-reference.md#omitted-group-behaviour-per-method-issue-856).

An operator can start the service with `--writable-groups=<your-group>` (or
`LCG_WRITABLE_GROUPS`) so that a write to any other group, including the defaulted one, is
refused ([ADR-0742](adr/0742-per-group-write-allow-list.md)). A refused write returns error code
`-32004`.

## Ingest, update, retire, delete

The four operations side by side. In every row the group is the one you ingested into.

| You want to | Call | What happens | Reversible? |
|---|---|---|---|
| **Ingest** a whole document or web page | `knowledge_process_document` with `doc_id`, `content`, `group_id` | The server chunks it by section, extracts each section, and records a revision. | Yes: retire or delete it. |
| **Ingest** one chunk you cut yourself | `knowledge_process_chunk` with `chunk_text`, `chunk_id`, `source_file`, `group_id` | One episode. Facts are extracted and written. | Yes. |
| **Update** a document | `knowledge_process_document` again, with the same `doc_id` and the new full `content` | Only changed sections are re-extracted, the old versions are superseded, and sections you removed are retired. An identical resend makes no extraction call (`status: "unchanged"`). | Yes: history is kept. |
| **Update** a chunk | `knowledge_process_chunk` again, with the same `chunk_id` and new text | The earlier episode is superseded once the new one succeeds. An identical resend is a no-op (`status: "unchanged"`). | Yes: history is kept. |
| **Retire** a document that no longer exists | `knowledge_retire_document` with `group_id`, `doc_id` | Every live episode of it is superseded (`document_removed`). The episodes and facts stay readable as history; searches stop believing them. Idempotent. | Nothing is deleted; the history stays. |
| **Delete** a source for good | `knowledge_delete_by_source` with `source_file`, `group_ids` | The episodes whose stored `source_file` equals the value exactly, superseded ones included, are destroyed. Returns the entities it left stranded. | **No.** |

How to choose:

- **Prefer `knowledge_process_document` for anything longer than a few paragraphs**, including
  web pages. You send the whole document every time; you do not chunk, diff or track what
  changed. Use `knowledge_process_chunk` only when you already have natural chunks with stable
  ids (a chat message, a log entry). A chunk over about 8,000 characters still succeeds but
  returns a `warning` that points you to `knowledge_process_document`.
- **Update is just ingest again.** There is no separate update call. Re-send the full document and
  let the server work out what changed.
- **Retire when the content is gone but the history matters**; **delete when the record itself
  must go** (a privacy request, a mistake). Retiring deletes nothing; deleting cannot be undone.
- `knowledge_delete_by_source` needs `group_ids`, matches `source_file` byte for byte (deleting
  `https://a.com` leaves `https://a.com:8443/x` alone), and by default leaves the entities that
  lost their last mention in place. They are returned as `orphaned_entity_uuids`; pass
  `"prune_orphans": true` to remove them in the same call
  ([Deletion](ipc-mcp-reference.md#deletion-delete_chunk_episode-delete_by_source)).
- A document is identified by `doc_id`, a chunk by `chunk_id`, and a source by `source_file`.
  `knowledge_process_document` uses `source_path` (or `doc_id`) as the episode's source, so
  `delete_by_source` on that value removes the document's episodes. Pick ids you can reproduce.
- **Chunk mode now, document mode later?** Send `doc_id` on `knowledge_process_chunk`, or at least a
  `source_file` equal to the `doc_id` you will use later. The first (and every later)
  `knowledge_process_document` revision supersedes that document's chunk-mode episodes and lists
  them in `mode_transition_superseded_episode_uuids`, so the text exists once. It finds them by
  `doc_id`, and, for chunk-mode episodes with **no** `doc_id`, by a `source_file` byte-equal to the
  document's `doc_id` (for legacy rows with no stored `source_file`, by the same rule
  `knowledge_delete_by_source` uses) within the same group. It never matches prefixes or substrings
  (`notes/a.md.bak`, `notes/`), `chunk_id` prefixes, episodes with a *different* `doc_id`,
  document-mode episodes or other groups. A document sent with a `source_path` that differs from its
  `doc_id` is matched on `doc_id`, not `source_path`. Adoption is permanent once superseded. Edge:
  a pre-0.19.0 raw `add_episode` row whose `source_description` equals the `doc_id` counts as a
  chunk-mode row. Do not call `knowledge_delete_by_source` as a workaround; it also removes
  document-mode rows.

**Size limits.** By default `knowledge_process_document` accepts up to **2 MiB** of UTF-8 and
refuses a larger document with `document_too_large`, writing and truncating nothing. A request
line over **16 MiB** is refused with `-32005` and `id: null` (handle it by `error.code`; the
connection keeps working), and a `chunk_text` over **512 KiB** with `chunk_text_too_large`, so send
long texts to `knowledge_process_document`. The operator sets all three caps
(`LCG_DOCUMENT_MAX_BYTES`, `LCG_REQUEST_MAX_BYTES`, `LCG_CHUNK_TEXT_MAX_BYTES`;
[Configuration](configuration.md#environment-variables)); a client cannot change them, so cut a
document at a section boundary yourself if you must stay under a smaller cap. See
[Request limits](ipc-mcp-reference.md#request-limits) and
[Document mode](ipc-mcp-reference.md#document-mode-send-the-whole-document-the-server-does-the-diff-issue-785).

**Aliases and duplicate entities (#959).** If your app already knows alternative names for an
entity (a person page's `aliases:` frontmatter, say), pass them when you assert it:
`knowledge_assert_entity` with `{"name": "Dana Whitfield", "aliases": ["Dana", "D. Whitfield"]}`. A later
extraction of `Dana` in the same group and kind resolves to that entity instead of creating a
duplicate. Aliases are added to the entity's existing set on every call, never replaced, and
entities read back with `aliases`. To clean up duplicates that already exist, merge them with
`knowledge_merge_entities`: the merged-away name and its aliases become aliases of the survivor, so
the old name stops re-creating the duplicate on the next ingest. A first-name merge
(`short_name_resolution`, within an episode or within a document) records no alias, because aliases match group-wide and persist and a
first name is a weak identifier; pass `aliases` yourself if you want a bare first name to resolve
across documents. Detect support with the
`entity_aliases` feature. See [Entity aliases](ipc-mcp-reference.md#entity-aliases-issue-959).

A minimal ingest, update and delete:

```python
call("knowledge_process_document", {
    "group_id": "my-app", "doc_id": "page-42", "title": "Release notes",
    "source_path": "https://example.com/notes", "content": page_text,
    "attributes": {"crawl": "2026-11-23"},   # an object, not a JSON string
})
call("knowledge_process_document", {   # later: the page changed, send it all again
    "group_id": "my-app", "doc_id": "page-42", "title": "Release notes",
    "source_path": "https://example.com/notes", "content": new_page_text,
})
call("knowledge_delete_by_source", {
    "group_ids": ["my-app"], "source_file": "https://example.com/notes",
})
```

### Ingesting faster: parallel extraction, in-order commit

A large import is bound by extraction calls. `knowledge_process_document` already extracts up to
N of one document's units at once (`extraction_concurrency`, default 4). For many documents, send
them as one ordered list to `knowledge_process_batch` (feature `ordered_ingest`): it extracts in
parallel but commits in list order, so you get the graph that ingesting the list one at a time
builds. Prefer it to N parallel connections, whose resolution follows commit order and can differ
from run to run, and never run two operations on the same document or `chunk_id` at once outside a
batch. N = 4 matches the sidecar pools; for an HTTP extraction endpoint use its concurrency limit,
remembering that summary consolidation (`LCG_CONSOLIDATION_CONCURRENCY`) adds its own calls on
top. See [Parallel extraction and ordered batches](ipc-mcp-reference.md#parallel-extraction-and-ordered-batches-issue-1006-feature-ordered_ingest)
and [ADR-1006](adr/1006-ordered-extraction-pipeline.md).

### Syncing a large corpus: detached batch, poll, resubmit

A multi-hour sync should not need one socket held open. Submit the list with `detach: true`
(feature `detached_batch`), keep the `job_id`, and disconnect if you like:

```python
job = call("knowledge_process_batch", {"detach": True, "items": items, "extraction_concurrency": 4})
cursor = None
while True:
    try:
        page = call("knowledge_job_status", {"job_id": job["job_id"], "cursor": cursor})
    except JobNotFound:            # error.data.reason == "job_not_found": the service restarted
        job = call("knowledge_process_batch", {"detach": True, "items": items})   # resubmit the same list
        cursor = None
        continue
    handle(page["items"])          # list order, each entry once
    cursor = page.get("next_cursor", cursor)
    if page["state"] != "running" and "next_cursor" not in page:
        break
    time.sleep(5)
```

- **One job at a time.** A second detached call is refused with `ingest_job_running` and the running
  `job_id`; poll that job, or `knowledge_job_cancel` it.
- **Restarts.** A job lives in the service's memory. After a restart `knowledge_job_status` returns
  `job_not_found` (with `service_started_at`). Resubmit the **same** list: units that committed are
  adopted and unchanged documents are no-ops, so only unfinished work is redone. The same applies
  after `knowledge_job_cancel`.
- **Cancel is not instant.** `knowledge_job_cancel` returns while the job is still `running` with
  `cancel_requested: true`: a commit in flight has to finish first. The job holds the one-job slot
  until it ends, so a `detach: true` call sent straight away is refused with `ingest_job_running`
  naming the job you just cancelled. Poll `knowledge_job_status` until `state` is no longer
  `running`, then resubmit.
- **Finished jobs expire** after 1 hour or when 16 newer ones finish; read the result before then.
- **Health.** While the job runs `health_check` is `busy` with `activity: "ingesting"` (and `ok` and
  `ready_for_reads` still `true`). Do not restart the service for it; `knowledge_status` shows the
  same `job_id` and `progress`.
- Use a socket service (or `--connect`). A standalone `--mcp-stdio` process exits with its client
  and refuses `detach`.

See [Detached batches](ipc-mcp-reference.md#detached-batches-issue-1039-feature-detached_batch) and
[ADR-1039](adr/1039-detached-ingest-jobs.md).

## Search

Two searches, for two questions.

**Passages: "which text says this?"** `knowledge_search_passages` ranks the ingested text.

| Parameter | Recommendation |
|---|---|
| `query` | Required. A natural-language question or phrase. |
| `group_ids` | **Always set**, for example `["my-app"]`. Omitted means every group. |
| `num_results` | Default 10, at most 100. Ask for what you will show. |
| `min_score` | The floor on the vector cosine similarity (0.0 to 1.0). Omit it to use the operator's default (`LCG_SEARCH_MIN_SCORE`, **0.5** when unset; `knowledge_status` reports it as `search_min_score_default`). Your explicit value, including `0.0`, always wins. |
| `mode` | `vector` or `hybrid`; omit it to use the server default. In `hybrid`, `score` is a rank-only value (at most about 0.023) and is **not** a relevance. Use `similarity` (the cosine, present when the vector leg matched) and `legs` to judge a hit. `min_score` does not stop lexical-only hits. |
| `include_superseded` | Leave it unset (`false`) when you answer from the passages: text that a revision or a replacing document has superseded is **left out**, so you never quote replaced text. Send `true` for a history or audit view; each superseded passage is then marked (below). Feature `passages_exclude_superseded`. |

The result is `{passages, count}`. Each passage carries the `attributes` and `origin` of its
episode, so there is no second fetch for them. Every passage also carries `belief` (`current` or
`superseded`). Since 0.25.0 superseded passages are **not returned by default**, whatever
`belief_aware` says; see [Hybrid passage search](ipc-mcp-reference.md#hybrid-passage-search-knowledge_search_passages-issue-789).

**Citing passages after revisions.** A revised chunk keeps its `name`, so with
`include_superseded: true` the current passage and the replaced one share it. Cite and de-duplicate
by `uuid` (and `source_file` plus `chunk_id`), and read `belief` to tell them apart: quote only
`belief: "current"` text. A superseded passage also carries `superseded_at`, `superseded_by` (the
superseding episode's `uuid`, or the replacing document's `doc_id`) and `supersession_reason`. A
supersession scheduled for a future instant is still current and is returned either way. Do not
infer currency from `score`: a superseded passage ranks just below its successor by a margin of
about 1e-9.

**Entities: "what do I know about X?"** `knowledge_find_entities` finds entities by name or
meaning and returns each one's `uuid`. Set `group_ids` and `num_results` (`num_results`, not
`limit`: an unknown key is not applied, so the default of 10 is used and the result carries a
`warnings` entry naming `limit`). Add **`include_episodes: true`** to get, for each entity, the
live episodes that mention it (`episode_uuids`, `source_descriptions` and `source_files`). Without
the flag those fields are empty lists, which is the single most common thing integrators trip
over. Feature `entity_provenance`
([Entity provenance](ipc-mcp-reference.md#entity-provenance-which-episodes-mention-an-entity-issue-857-feature-entity_provenance)).

**Context for one concept: "give me everything about X."** One call replaces the old recipe of
`knowledge_find_entities`, a scan of recent episodes, substring-matching the name against their
text, and a `knowledge_get_entity_neighbors` call per seed (that attribution was wrong whenever a name
was ambiguous). `knowledge_entity_context` takes `entity_uuid`, or a `name` (with an optional
`kind`, resolved exactly as `knowledge_resolve_entity`), and returns the entity, the newest live
episodes that **mention** it as `excerpts` (from stored mentions, never text matching), its top
`facts` with their own provenance and `belief`, and the `neighbors` at the other end of those facts
with the `relation_types` that link them. `max_excerpts`, `max_facts`, `max_neighbors` and
`excerpt_chars` bound it; every list has `counts` and `truncated`, and a cut list names the paged
read that continues it in `next`. No LLM is called. Feature `entity_context`
([details](ipc-mcp-reference.md#one-entity-in-one-call-knowledge_entity_context-issue-1041-feature-entity_context)).

```python
ctx = call("knowledge_entity_context",
           {"name": "Ada Lovelace", "group_ids": ["my-app"], "max_excerpts": 5, "max_facts": 10})
if ctx["found"]:
    for ex in ctx["excerpts"]:   # newest live mentions: ex["text"], ex["source_file"]
        ...
    for fact in ctx["facts"]:    # ranked: fact["fact"], fact["belief"], fact["corroboration"]
        ...
```

**Neighbours: "what is it connected to?"** `knowledge_get_entity_neighbors` takes the `entity_uuid`
from `knowledge_find_entities`, plus `group_ids` and `num_results` (default 50), and returns the
facts (edges) around it and the entities at their other ends. Unlike `find_entities
include_episodes`, a node's `episode_uuids` include superseded episodes. Replies stay small by
default (issue #1033): a node lists only its newest 20 mentions (`mentions_limit`, max 500) with
`mention_count` and `mentions_truncated`, and an edge omits `episode_uuids` and
`source_descriptions` unless you pass `include: ["endpoint_mentions"]`. Those are the episodes that
mention either endpoint, not evidence for that one fact; the edge's own sources are `episodes` and
`episode_source_descriptions`. Page every mention of an entity with `knowledge_get_episodes` and
`entity_uuid`.

```python
hits = call("knowledge_find_entities",
            {"query": "release schedule", "group_ids": ["my-app"], "num_results": 5,
             "include_episodes": True})
entity = hits["nodes"][0]
around = call("knowledge_get_entity_neighbors",
              {"entity_uuid": entity["uuid"], "group_ids": ["my-app"], "num_results": 20})
passages = call("knowledge_search_passages",
                {"query": "when is the next release?", "group_ids": ["my-app"],
                 "num_results": 5, "min_score": 0.6})
```

`knowledge_find_entities` and `knowledge_get_entity_neighbors` return `nodes` (and `count`; the
neighbours call also returns `edges`, `center_uuid`, `node_count` and `edge_count`). The snippets
show the call shape; the params, result and progress-frame schemas for every method are in
[Response contract](ipc-mcp-reference.md#response-contract-json-schemas-issues-852-and-937).

### Walking a whole group, or a hub, in pages

A read that returns edges or entities is bounded by the server's reply ceiling
(`limits.response_max_bytes` in `knowledge_capabilities`, 16 MiB by default). To read more than one
reply holds, page it: send `cursor: ""`, then send back each `next_cursor` until it is `null`.
`knowledge_list_relationships`, `knowledge_get_edges_by_group`, `knowledge_get_nodes_by_group`,
`knowledge_get_entity_neighbors`, `knowledge_walk`, `knowledge_find_relationships` and
`knowledge_find_entities` all take the same cursor, and so do `knowledge_get_episodes` and
`knowledge_list_entities`.

```python
def walk_group(group, method="knowledge_list_relationships", key="edges", **filters):
    cursor = ""
    while cursor is not None:
        page = call(method, {"group_ids": [group], "cursor": cursor, "num_results": 500,
                             "fields": ["uuid", "source_node_uuid", "target_node_uuid", "name"],
                             **filters})
        yield from page[key]
        cursor = page["next_cursor"]          # null on the last page

# Every edge of a group, then only the OWNS edges touching one entity:
all_edges = list(walk_group("my-app"))
owns = list(walk_group("my-app", relation_types=["OWNS"], endpoint_uuid=entity_uuid))
```

- **Keep the request the same between pages.** The cursor is bound to the group scope, filters and
  query; change one and the call fails with `-32602` / `invalid_cursor`. `fields` and `num_results`
  may change.
- **`truncated: true` is not an error.** The server cut the page to stay under its ceiling; keep
  following `next_cursor`. Ask for a smaller `num_results` or a `fields` projection to get fuller
  pages. A cut call that had no `cursor` continues only through what that call would have returned
  uncut, never past it: following `next_cursor` to `null` on a cut `knowledge_list_relationships`
  with `num_results: N`, or on a cut search, yields the rest of those same N hits. (An unpaged
  `knowledge_get_edges_by_group` / `knowledge_get_nodes_by_group` has no `num_results`; its
  cursor continues through the whole group.)
- **`response_too_large` (`-32007`) is an error.** Either the read cannot be paged
  (`knowledge_lint`, `knowledge_get_edges_by_uuids`, …) or one item alone is over the ceiling. Narrow
  the request, or ask the operator to raise `LCG_RESPONSE_MAX_BYTES`.
- **A hub.** `knowledge_get_entity_neighbors` pages the *edges* of the hub at a fixed
  `num_results` and returns the nodes each page's edges reach; dedupe nodes by `uuid`.
- **Searches page one ranking.** `knowledge_find_entities` / `knowledge_find_relationships` keep the
  first page's ranking in the cursor, so pages never repeat or skip a hit even if the graph changes.
- **No cursor, no change.** A call without `cursor` returns what it always did, unless the reply
  would pass the ceiling, in which case it is cut with `truncated: true` and a `next_cursor`.

The full protocol, the filters and the limits are in
[Read paging and the reply-size guard](ipc-mcp-reference.md#read-paging-and-the-reply-size-guard-issue-1034-feature-read_paging).

## Provenance and citations

Every fact traces back to the text it came from, so a client can cite its sources.

- **Source identity.** Each episode stores the `source_file` and `chunk_id` it was ingested with
  (feature `episode_source_fields`). A passage result carries them (and so do the items of
  `knowledge_get_episodes`), so a citation is the `source_file` plus the passage text
  ([Source identity](ipc-mcp-reference.md#source-identity-source_file-and-chunk_id-issue-853)).
- **Entity to episodes.** `knowledge_find_entities` with `include_episodes: true` gives the live
  episodes behind each entity (above). Turn the UUIDs into episodes with `knowledge_get_episodes`
  and its `uuids` parameter.
- **Fact to episodes.** `knowledge_walk` with `include_provenance: true` adds the live episodes
  and source files that produced each edge. Check the `walk_provenance` feature first
  ([Provenance](ipc-mcp-reference.md#provenance-include_provenance)). The walk is outside the
  minimal profile.
- **Document spans.** An episode ingested through `knowledge_process_document` carries
  `revision_id`, `byte_start` and `byte_end`: `content[byte_start..byte_end]` of the revision is
  the episode's text, and `heading_path` locates it, so a citation can link to a section.

Superseded and retired episodes are never listed as live provenance. To show what was believed
before a change, read the history reads with `as_of`
([Belief time](ipc-mcp-reference.md#belief-time-corrections-supersede-they-do-not-delete-issue-705)).

## Health

Run these checks, in this order, before you send work and while you run.

1. **Connect, then ask `health_check`.** A successful `connect()` does **not** mean the service is
   ready: the socket is bound before the database opens. Poll `health_check` until the state you
   need.
2. **Read three fields**, each a different fact
   ([Health check contract](ipc-mcp-reference.md#health-check-contract),
   [ADR-0855](adr/0855-health-check-ready-for-reads.md)):

   | Field | Gate on it for | Meaning |
   |---|---|---|
   | `ok` | Restart decisions and liveness probes. | The process is alive and answered. |
   | `ready_for_reads` | Sending reads. | The database is loaded. `true` even while `busy`. |
   | `healthy` | Sending writes. | The database is loaded and no write is pending or running. It is **not** a liveness signal. |

   `state` is `healthy`, `busy` (alive, serving reads, a write is running, such as a rebuild;
   keep waiting for writes and do not restart) or `degraded` (alive but the database did not
   load; see `reason`). **No answer** means dead or wedged: restart it.
3. **Do not retry a `degraded` state forever.** It can be a real outcome, such as unrecovered
   corruption; the operator recovers it ([Operations](operations.md)).
4. **MCP clients** have no `health_check` tool. Call `knowledge_capabilities` for liveness and
   `knowledge_status` for readiness: wait until `connected` and `queryable` are `true` and
   `initializing` is `false`.

Every `health_check` response also carries `server_version` and `protocol_version`, so one call
is enough to confirm you are talking to a server you support.

## Where to go next

- [IPC & MCP Reference](ipc-mcp-reference.md): every method, field and error.
- [Configuration](configuration.md): every environment variable and flag, including
  `LCG_SEARCH_MIN_SCORE`, `LCG_DOCUMENT_MAX_BYTES`, `LCG_REQUEST_MAX_BYTES`,
  `LCG_RESPONSE_MAX_BYTES` and `LCG_CHUNK_TEXT_MAX_BYTES`.
- [Test Providers](test-providers.md): `--embedder test --extractor test`, to test your client
  without an LLM or a network.
- [Operations](operations.md): the WAL, degraded mode and recovery.
