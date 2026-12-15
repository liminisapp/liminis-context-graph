# ADR-1042: Opt-in Loopback TCP Listener with Token Authentication

**Status**: Accepted
**Date**: 2026-12-07
**Issue**: #1042 (implements the community request #834; closes the loopback-TCP part of the #581
spike)
**Extends**: [ADR-0009](0009-degraded-mode-startup-recovery.md) (bind before the database opens),
[ADR-0861](0861-process-chunk-progress-and-cancel-on-disconnect.md) (cancel-on-disconnect),
[ADR-0293](0293-request-line-limit-and-chunk-cap.md) (the bounded line reader),
[ADR-0575](0575-lazy-connect-for-attached-mcp-stdio.md) and
[ADR-0040](0040-attached-mode-reconnect-retry-boundary.md) (attached mode),
[ADR-0742](0742-per-group-write-allow-list.md) (one policy per daemon)

## Context

The macOS App Sandbox denies `connect()` to a Unix domain socket outside the app's container; no
entitlement, temporary exception or security-scoped bookmark lifts it (Apple DTS confirmed this to
the reporter of #834). The service listens only on `LCG_SOCKET_PATH` (a Unix socket, or a named
pipe on Windows), so a sandboxed app, and any helper it spawns, cannot reach it. Users bridged the
gap by hand with `socat TCP-LISTEN:…,bind=127.0.0.1 … UNIX-CONNECT:…`: one more process that can
fail, and one that hands every local process full access with no check, since the socket's
filesystem permissions stop mattering once it is bridged to TCP.

The #581 spike (Windows IPC) recorded loopback TCP as "rejected as the default … only acceptable
with a per-session token … written to a user-only file in `.lcg/` and sent on the first line".
Windows then shipped on a named pipe, so that question was left open. This ADR settles it.

Prior art: Tor's ControlPort cookie authentication (a user-only cookie file, `AUTHENTICATE` as the
mandatory first command), Bitcoin Core's `.cookie` (regenerated per start), and Jupyter's
connection files (a discovery file in a user-only directory, which also holds the secret).
Unauthenticated loopback services (remote-debugging ports, some local model servers) show what is
being designed out: any local process, and sometimes a web page through DNS rebinding, can drive
them.

## Decision

### 1. An opt-in loopback listener beside the socket

`--listen-tcp <ip>:<port>` / `LCG_LISTEN_TCP` (the flag wins; a set-but-empty value is fatal, never
"off") adds a TCP listener serving the same newline-delimited JSON-RPC. The socket is unchanged.

- **Loopback IP literals only**: any `127.0.0.0/8` address or `::1`. Refused at startup, naming the
  setting, before anything is bound: wildcards, every other address, **IPv4-mapped IPv6**
  (`::ffff:127.0.0.1`, whose dual-stack meaning varies by platform and which
  `Ipv6Addr::is_loopback` does not treat as loopback), hostnames (no name resolution for a security
  boundary, so `localhost` is refused with a hint), a missing port. Port `0` binds a free port.
- **Startup order**, all before `bootstrap_app_state` (ADR-0009, so TCP clients reach `health_check`
  and recovery while degraded): load or create the token file → bind TCP → bind the Unix socket →
  write the endpoint file. A second instance with the same socket path is refused before it binds
  anything, so it cannot take over the first instance's socket path (the Unix bind unlinks an
  existing socket unconditionally) or overwrite its endpoint file:
  - **Same fixed port:** the TCP bind fails with `EADDRINUSE`.
  - **Another port, or port `0`:** startup fails if the existing endpoint file names a live
    instance. "Live" means its recorded pid is a running process other than this one *and* its
    recorded loopback address accepts a connection. A stale file left by a crash, even one whose
    pid has since been reused, normally fails the second test and is overwritten. The error
    names the file and says to remove it if it is stale. The connection test is a real
    connection to the live daemon that closes without authenticating, so each refused second
    start briefly holds one of its pre-auth slots and is logged there once as a
    refusal, usually `closed_before_auth` (within the refusal rate limit). A pid check alone was rejected because
    a reused pid would then block startup after a crash. Two instances starting at the same
    instant can both pass the check; that race is accepted.

  A bind failure fails startup; the service never runs socket-only when TCP was asked for.
- **Accept loop**: a second `select!` arm in `run_socket_service`, feeding the same `JoinSet`, so
  shutdown drains and aborts TCP connections exactly like socket ones. A TCP accept error is logged
  and retried after 100 ms (it is transient for TCP), unlike a fatal Unix accept error.
- **Windows: not supported.** Setting the listener there is a startup error (FR-004). Windows
  already has an owner-only named pipe and has no `0600` mode for the token file. Windows TCP is a
  possible follow-up.

### 2. Token authentication in the connection layer

**Mutual challenge-response; the token never crosses the connection** (maintainer decision on
PR #1049, amending FR-011's "an authentication request carrying the token"). The handshake runs in
four steps:

1. **Greeting.** On accept the server sends the notification
   `{"jsonrpc":"2.0","method":"auth_challenge","params":{"server_nonce":"<64 hex>"}}`, carrying a
   fresh 32-byte nonce from the OS random source.
2. **Client proof.** The client's first line must be
   `{"jsonrpc":"2.0","id":…,"method":"auth","params":{"client_nonce":"<64 hex>","proof":"<64 hex>"}}`
   with `proof = HMAC-SHA256(token, "lcg-tcp-client" || port || server_nonce || client_nonce)`.
3. **Server proof.** The server verifies the proof in constant time and replies with
   `{"result":{"authenticated":true,"server_proof":"<64 hex>"}}`, where
   `server_proof = HMAC-SHA256(token, "lcg-tcp-server" || port || client_nonce || server_nonce)`.
4. **Client check.** The client checks `server_proof` in constant time before it sends any
   request.

`port` is the daemon's TCP port as a 2-byte big-endian `u16` (maintainer decision on PR #1049,
from Pruefer's relay finding). **The client uses the port it dialled**, the one in the endpoint
file or `--connect`. **The server uses its own bound local port**, never the peer's.

From then on the connection is a socket connection.

Why this handshake:
- **No reflection.** The two labels differ, so neither side's proof can be reflected back as the
  other's. The labels are 14 bytes, the port 2 and the nonces 32, all fixed lengths, so the HMAC
  input is unambiguous.
- **No replay.** The server greets every connection with a fresh nonce, so a proof captured from
  one connection is useless on the next.
- **The squatter learns nothing about the token.** It gets a client nonce and a proof bound to
  its own nonce, and neither yields the token.
- **The client authenticates the server and the port.** A client that checks `server_proof`
  sends no request to a peer that cannot get a proof from the token holder. Because both proofs
  cover the port, a peer that listens on port A and *relays* the handshake to the real daemon on
  port B fails too: the daemon rejects a client proof made for A (`-32009`), and the client would
  reject a server proof made for B. The address is not bound, only the port; see "Port squatting"
  under the threat model for what that leaves.
- **One protocol only.** The plain `{"token": …}` form is refused (`-32009`) rather than kept
  alongside: nothing used the listener yet, so there was nothing to stay compatible with.
- **HMAC is hand-written on `sha2`.** It is the standard RFC 2104 construction, about 15 lines,
  checked against RFC 4231 test vectors. This avoids a new direct dependency. `crate::tcp_auth`
  holds it, compiled on every platform and run only on Unix. The test client re-implements it
  independently, so the tests check the wire format rather than reuse the code under test.

- **Handled before dispatch, not as a dispatcher method.** `serve_connection` takes an optional
  `AuthGate` and reads the first line on the connection's own `BoundedLines` with its limit lowered
  to the pre-auth bound, then restores it, so bytes pipelined after the `auth` line are kept. The
  token therefore never reaches `dispatch_inner`, `IpcCall` telemetry or the unknown-param warnings,
  and there are no `METHODS`, `CLASSIFICATION`, contract or MCP-registry rows to keep consistent
  (ADR-0937). The cost: `auth` is not in `knowledge_capabilities.methods`; the `tcp_listener`
  feature is how a client discovers it. A dispatched method was rejected because it would carry the
  token through every logging and telemetry path.
- **Refusals** (each answered where possible, then the connection is closed, and no method runs):
  any other method, invalid JSON, a non-JSON line (`GET / HTTP/1.1`), a non-object or a line over the
  bound → **`-32008`, `auth_required`**; `auth` with a wrong proof, or a missing or malformed
  `client_nonce` or `proof` (including the plain `{"token": …}` form) → **`-32009`,
  `auth_failed`**, with no `server_proof`. `-32008` and `-32009` were the first free codes. Messages are fixed
  strings; the line is parsed as a `serde_json::Value`, never as `IpcRequest`, so serde error text
  (which can quote the input) is never produced or echoed; only a scalar `id` is echoed. Non-UTF-8,
  EOF and silence close without a reply.
- **Constant time, and the server holds the key.** The HMAC needs the raw key, so
  `ExpectedToken` now holds the token bytes for the daemon's lifetime, replacing the SHA-256
  digest it held before. The bytes are never logged or sent, `Debug` is redacted, and anyone who
  could read the daemon's memory could already read its token file. The expected proof is always
  computed in full and compared with an XOR fold over all 32 bytes, with no early exit. Proofs
  have a fixed length, so nothing depends on the token's length.
- **Pre-auth bounds (FR-014)**: first line ≤ **4096 bytes** (an `auth` line is about 200), the
  greeting write and the first line together within **10 s** of accept (so a peer that never
  reads cannot stall the greeting), and at most **64** connections awaiting authentication at once (a `Semaphore`; a
  connection beyond it is closed at accept and logged `auth_backlog`). Each connection holds a
  64 KiB read buffer, so the cap is what bounds a flood. Constants, not settings. After
  authentication there is no new idle timeout, as on the socket.
- **`auth` elsewhere is a no-op.** A second `auth` on an authenticated connection, and `auth` on
  the socket or named pipe, answers the same success without examining its params. One client code
  path then serves both transports, a connection can never de-authenticate, and the socket's
  surface is unchanged (it never requires `auth`). Answering `Method not found` on the socket was
  rejected: it would push the line, token included, through dispatch.
- **Logging (FR-015)**: `tcp connection from <peer> refused: <reason>` with `auth_required`,
  `auth_failed`, `auth_timeout`, `closed_before_auth` or `auth_backlog`; never a token. The lines
  are rate-limited (Pruefer review, PR #1049): at most 10 per 10-second window, the rest counted
  by reason and reported in one summary line at the first refusal of a later window. The counts
  are not flushed on a timer or at shutdown, so if a flood ends and no further refusal arrives,
  the suppressed refusals are never logged, not even as counts; the first 10 of each window always
  are. Without it, an unauthenticated local process opening and closing
  connections in a loop could grow a file-backed stderr log without bound. A per-peer limit was
  not used, since every loopback client shares `127.0.0.1`.

### 3. The token file

Default beside the socket, the socket path with extension `token` (`.lcg/service.token`);
`--tcp-token-file` / `LCG_TCP_TOKEN_FILE` moves it (FR-031), so it can live where a sandboxed
client may read it. It is made absolute for the log and the endpoint file.

- **Created when absent**: 32 bytes from the OS CSPRNG (`getrandom`), lower-case hex, written with a
  newline to a `create_new`, `0600`, `O_NOFOLLOW` temporary file in the same directory, synced, then
  **hard-linked** into place, so no reader sees a partial file and an existing file is never
  clobbered; losing that race (`EEXIST`) reads the winner's file. On a filesystem without hard
  links (FAT/exFAT, some network, FUSE or container volumes) the link fails and the file is
  created in place instead, still `create_new`, `0600` and `O_NOFOLLOW`, so it is never
  clobbered and never readable by others. That path is not atomic: a second instance starting at
  the same moment may read the file while it is still empty and fail to start as malformed.
- **Reused when present**, opened with `O_NOFOLLOW | O_NONBLOCK` and checked on the open descriptor
  (no check-then-open race): refuse a symlink, a non-regular file, another owner (`uid ≠ euid`), any
  group/other mode bit, more than 4096 bytes, non-UTF-8, or a token outside 32–256 characters of
  `[A-Za-z0-9._~+/=-]` after trimming trailing whitespace (so `echo … >` and `openssl rand -base64`
  both work). Errors name the file, never its contents.
- **Too-loose permissions are refused, not tightened (FR-010).** It fails closed: a file another
  user could read may already have been read, and silently `chmod`-ing it would hide that. The
  error gives the octal mode and `chmod 600 <path>`.
- **Persistent; rotation = replace or delete the file and restart.** Read once at startup. Bitcoin
  Core's per-start cookie was considered and rejected: it would force a sandboxed app to re-obtain
  file access on every daemon restart. Open connections keep working until they close; a restart
  closes them. There is one token per service, no per-client identity, consistent with ADR-0742.

### 4. The endpoint file

The socket path with extension `tcp.json` (`.lcg/service.tcp.json`): JSON with `transport: "tcp"`,
`address`, the actual `port`, the absolute `token_file`, `pid` and `version`; **never the token**.
The name and the `transport` field keep it distinct from Windows' `service.endpoint` (a bare pipe
name). Written atomically (temporary file + `rename`) after the bind. An RAII guard in the socket
arm removes it on every graceful exit — SIGTERM/SIGINT, `knowledge_close`, a startup-signal exit, an
error return — but only while it still records this process's `pid`, so a later instance's file is
never deleted. A crash leaves it stale; clients treat it as a hint. A stale port yields
connection-refused, or, if another process owns it now, a handshake that cannot complete, and
the client reports an authentication failure without sending a request. Because both proofs are
bound to the port, this holds even when the squatter relays the handshake to the real daemon on
its new port:
- **A squatter that answers by itself** cannot produce a valid `server_proof`. A client that checks
  it closes, and the bundled helper reports "is not the lcg service holding the token".
- **A squatter that relays to the daemon** forwards a client proof made for the stale port. The
  daemon checks it against its own bound port and refuses it with `auth_failed` (`-32009`), and the
  client reports that refusal. Had the daemon's proof been passed back instead, the client would
  reject it, since it was made for the daemon's port, not the one dialled.
**Not relocatable**: FR-017
puts it beside the socket, and a sandboxed app is better served by a fixed port plus a token file
it can read, which needs no endpoint file. A configurable endpoint path is deferred.

### 5. Scopes and policy (FR-022, FR-023)

The socket has no scopes, so neither does TCP: an authenticated connection has exactly the socket's
method surface, and every service-wide policy applies unchanged because the same
`handle_connection` → `dispatch_cancellable` → `handle()` path runs: the degraded guard,
`--writable-groups` and its cypher refusal, `LCG_REQUEST_MAX_BYTES`, one request at a time,
deadlines, cancel-on-disconnect. Read-only access is an MCP helper's `--scope=read`, which now
works over TCP too. A TCP-level scope was not adopted: it would need per-token identities, which
this threat model does not call for.

### 6. TCP has no half-close (an exception to ADR-0861)

ADR-0861 supports a client that half-closes (`shutdown(SHUT_WR)`) and still waits, by asking the
`PeerProbe` whether the peer has fully closed (`POLLHUP`). That works for Unix sockets only. A TCP
peer that calls `close()` sends just a FIN, indistinguishable from a half-close until something is
written and answered with a reset, so reusing the Unix probe would let a TCP client that timed out
and closed keep its `process_chunk` running to commit — breaking cancel-on-disconnect for plain
requests (streaming ones are still caught at the next frame write). `PeerProbe for TcpStream`
therefore treats read EOF as gone, as the Windows pipe does. **The half-close carve-out is
Unix-socket-only; a TCP client must not half-close while it waits for a response.** No client used
half-close over TCP before this listener existed.

### 7. Attached MCP gains a TCP form (FR-020: adopted)

`--mcp-stdio --connect tcp://<ip>:<port>` plus `--tcp-token-file` / `LCG_TCP_TOKEN_FILE`
(required; a startup error otherwise, in lazy and eager mode alike). The issue names a sandboxed
app's helper as the main user, and that helper inherits the sandbox, so without this form it could
not attach at all.

- The same loopback validator applies, so the helper never dials off the machine; port `0` is
  refused (it cannot name a daemon).
- `AttachedBackend` holds an `AttachTarget` (`Local(path)` or `Tcp { addr, token_file }`) and a boxed
  stream. `dial()` is used by `--connect-eager`, the first lazy dial and every redial. It connects,
  reads the greeting, sends `auth` with its proof, and checks the daemon's `server_proof` before
  forwarding anything. Every read is bounded by `LCG_ATTACHED_CALL_TIMEOUT_MS`. It **re-reads the token file
  on every dial**, so a rotation plus a daemon restart is picked up without restarting the helper.
  The helper checks only the token's format, not its mode or owner: the daemon owns those checks,
  and the file may sit in an App Group container whose ownership the helper cannot judge.
- Every failure is a `-32000` naming `tcp://<addr>` and the token file, never the token: an
  unreadable or malformed file, `auth_failed`, EOF, a timeout, or a peer with no valid greeting or
  `server_proof` ("is not the lcg service holding the token in …"). In lazy mode it is an
  `isError` tool result; in eager mode the helper exits, consistent with ADR-0575.
- **ADR-0040 note.** On TCP a write to a daemon that has restarted usually succeeds (the reset
  arrives later), so the failure surfaces in the read phase and that call is not retried; it fails
  and the next call redials. Safe under ADR-0040's boundary, but different from the socket, where
  the write gets `EPIPE` and is retried once.
- **`--connect <endpoint-file>`** (re-reading the endpoint file on every dial, which would survive a
  port-`0` daemon restart) is **deferred**: the guide recommends a fixed port for helpers.

### 8. CLI interactions

`--listen-tcp` with `--mcp-stdio` is a CLI error. `LCG_LISTEN_TCP` in either MCP mode is ignored
with a warning (as `LCG_WRITABLE_GROUPS` is in attached mode), so a shell-wide value cannot break
spawned helpers. `--tcp-token-file` on a daemon without the listener logs a warning and touches
nothing; with standalone MCP or a socket `--connect` it is a CLI error. `LCG_TCP_TOKEN_FILE` with the
listener off is silently ignored, because it is legitimately shared with helper processes.

### 9. `--extra-socket` (#834's alternative): deferred

#834 also proposed a second Unix socket inside an App Group container the sandboxed app can reach.
Deferred, not rejected: since macOS 15, App Group container protection prompts when a process
outside the group (here the non-sandboxed daemon) uses a group container, so the daemon itself
would raise a privacy prompt; it would duplicate the socket lifecycle (bind, stale-file handling,
cleanup) for one platform; and loopback TCP with a token covers the case with one cross-platform
mechanism that also serves non-Apple sandboxes. Revisit it if App Store review or that prompt makes
TCP unworkable for a real app.

### 10. Capability

`tcp_listener` joins `FEATURES` as a `#[cfg(unix)]` element: it reports that the build supports the
listener, whether or not it is enabled (ADR-0854), and is absent on Windows builds. No
`PROTOCOL_VERSION` bump: the change is additive.

## Threat model

- **Who can connect:** any local process, under any user, that can read the token file — with the
  full method surface. The socket's filesystem permission check does not apply to TCP clients; the
  token file's `0600` mode and its directory are the boundary instead.
- **Not in scope:** remote access, TLS (traffic never leaves loopback), multi-user or per-client
  identity, automatic rotation or expiry.
- **Browsers:** a page can send `POST / HTTP/1.1` to `127.0.0.1:<port>` (directly or by DNS
  rebinding) but cannot read the token file, and the first line must be a JSON `auth` request
  carrying a proof made from the token for this connection's challenge, so the request is refused
  before anything runs.
- **Port squatting (token exposure and relay closed):** while the daemon is down, any local process can
  bind the same loopback port. With the mutual challenge-response (section 2), a client that
  connects to it sends neither the token nor any request. The client gets no valid
  `server_proof`, so it fails with "endpoint … is not the lcg service holding the token". The
  squatter receives at most a client nonce and a proof bound to its own nonce, which yield neither
  the token nor anything replayable against the real daemon. What remains is availability: a
  squatter can make connections fail while it holds the port, and can see that a client tried. A
  fixed port, as recommended for sandboxed apps, makes the port predictable, so supervised
  restarts are still worth having. Hand-written clients must check `server_proof` to get the
  "no request reaches a squatter" half; the token itself is safe either way. The first version
  of this PR sent the token in clear on the `auth` line and recorded this as an accepted limit
  (Pruefer [1]); the maintainer chose to fix it before merge.

  **Relay (closed by binding the port; Pruefer review of PR #1049).** Without the port in the
  proofs, a squatter could relay the handshake to a real daemon listening on another port: both
  proofs would check out, and the squatter could read, alter and inject requests on that session.
  The realistic trigger was a port-`0` daemon that crashed and restarted on a new port, with a
  client still dialling the old port from a stale endpoint file. Both proofs now cover the port
  (section 2): the client uses the port it dialled and the daemon its own bound port, so a relay
  from port A to port B fails at the daemon (`-32009`) and, were the daemon's proof passed back, at
  the client. The maintainer chose this over narrowing the claims. **Residual:** only the port is
  bound, not the address. A relay on the *same* port at another loopback address (for example a
  client dialling `127.0.0.2:P` from a stale file while the daemon now listens on `127.0.0.1:P`)
  is not detected. That needs the daemon to have moved between loopback addresses while keeping
  its port, and a squatter positioned on the old address; a fixed address and port, as recommended
  for sandboxed apps, rules it out.
- **Traffic after the handshake** is neither encrypted nor MAC'd. The handshake authenticates the
  peer, not each message. Apart from the residual relay case above, seeing or altering loopback traffic
  needs privileges that also read the token file, so per-message protection would add no
  defence.
- **Exhaustion:** unauthenticated connections are bounded in time, line size and number (above).
  The 64-slot cap is one pool, so any local process can hold every slot with idle connections and
  lock all other TCP clients out (`auth_backlog`) for as long as it keeps reopening them. This is
  availability only — nothing is read or changed, the Unix socket is unaffected, and service
  resumes when it stops — and is documented rather than designed out: on loopback every client
  shares one source address, so a per-peer cap would not separate an attacker from the app.
  Wrong-token retries are not rate-limited; a 256-bit generated token makes guessing impractical.
- **Leakage:** the token is never logged, put in an error or response, emitted in telemetry, or
  written to the endpoint file, and it never crosses the connection: only HMAC proofs do. The
  daemon holds it in memory as the HMAC key (section 2). Tests grep stderr, every response and the
  endpoint file for it, and check that a fake server receives neither it nor any request.

## Consequences

- Sandboxed apps (and their MCP helpers) can use the service without a bridge, and the access they
  get is authenticated; the default — no listener, no new files — is unchanged.
- An operator who enables the listener widens access from "can open `.lcg/`" to "can read the token
  file"; the operations guide says so and documents rotation.
- The real-sandbox path (entitlement, App Group or bookmark access, the macOS 15 prompt) is
  documented but verified only by tests outside a sandbox.
- Deferred: `--connect <endpoint-file>`, a configurable endpoint-file path, Windows TCP,
  and `--extra-socket`.
