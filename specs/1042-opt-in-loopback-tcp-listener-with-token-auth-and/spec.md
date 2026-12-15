# Feature Specification: Opt-in loopback TCP listener with token auth and an endpoint file, for sandboxed clients

**Feature Branch**: `fabrik/issue-1042`
**Created**: 2026-12-07
**Status**: Specified
**Input**: User description: the original issue body, reproduced verbatim below.

<details>
<summary>Original request (verbatim)</summary>

```
Implements community request #834. #834 is the reporter-facing record; this is the spec. It changes how clients authenticate to the service, so Plan must be explicit, and the ADR records the threat model.

## Problem

The macOS App Sandbox denies `connect()` to a Unix domain socket outside the app's container, and no entitlement lifts this (confirmed by Apple DTS). lcg serves only a Unix socket at `LCG_SOCKET_PATH` (default `.lcg/service.sock`, relative to the working directory), or a named pipe on Windows (`crates/service/src/transport.rs`). So a sandboxed app, and any helper it spawns, cannot reach the service.

Users today run a hand-made `socat` bridge from `127.0.0.1:<port>` to the socket. That adds a process that can fail, and it gives anyone on the machine access with no check at all.

#581 (the Windows IPC spike) was to settle loopback TCP too. Windows has since shipped on a named pipe, so the TCP design is settled here.

## Change

1. **Opt-in loopback TCP listener:** `--listen-tcp <addr:port>` / `LCG_LISTEN_TCP`.
   - Off by default.
   - Only loopback addresses are accepted (`127.0.0.1`, `::1`); anything else is a startup error.
   - Port `0` picks a free port.
   - It serves the same newline-delimited JSON-RPC as the socket, alongside it. The socket is unchanged.
2. **Token authentication.**
   - At start, the service creates a token file with mode 0600 (default: beside the socket, for example `.lcg/service.token`; configurable), or reads an existing one, and documents rotation.
   - A TCP connection's first line must be an `auth` request carrying the token, compared in constant time.
   - Anything else, or a wrong token, gets a distinct error and the connection is closed. It is logged without the token.
   - A connection over the Unix socket needs no token, as today.
   - Plan decides whether `--mcp-stdio --connect` gains a TCP form (`--connect tcp://127.0.0.1:<port>` plus the token file) and says why. A sandboxed app's helper is the main user of that path.
3. **Discovery.**
   - When TCP is on, write an endpoint file (in the style of Windows's `.lcg/service.endpoint`) recording the bound address and port and the token file's path, never the token itself, so clients don't guess.
   - Document the recommended machine-wide location for a service that serves several clients (for example a fixed `LCG_SOCKET_PATH` under `~/.lcg/`), and where the files live.
4. **Scopes and limits.** TCP connections get the same scopes and connection limits as socket connections. They also respect `--writable-groups` and the read-only scope; Plan says how a TCP client picks its scope.
5. **Docs, capabilities and changelog:**
   - `configuration.md` (the flag, env vars, files);
   - `operations.md` (the threat model: any local process that can read the token file can connect; the socket's filesystem check no longer applies to TCP clients);
   - `integrator-guide` (sandboxed apps: replace the `socat` recipe);
   - a feature string in `knowledge_capabilities` (for example `tcp_listener`);
   - a changelog fragment;
   - an ADR. The ADR closes the TCP part of #581 and says whether `--extra-socket` (a second socket inside an App Group container, #834's alternative) is rejected, deferred or included, with the reason.

## Constraints

- The default behaviour is unchanged: no listener, no token file, no new files.
- Never bind to a non-loopback address. No TLS (loopback only).
- The token is never logged, put in an error message, or written to the endpoint file.
- No storage, WAL or migration change.

## Acceptance criteria

1. With `--listen-tcp 127.0.0.1:0`:
   - a client that sends the token from the 0600 file can call any method it could call over the socket;
   - a client with no token or a wrong one is refused with the documented error, and the connection is closed.
2. A non-loopback address is refused at startup.
3. The token file is created with 0600 permissions, and an existing file with looser permissions is refused or tightened (Plan picks one). The endpoint file never contains the token.
4. Scopes and `--writable-groups` apply to TCP clients exactly as to socket clients (tests).
5. Without the flag, nothing changes: no listener and no new files (test).
6. Docs, capabilities and the changelog are updated. Full suite and e2e jobs pass. The macOS sandbox path is described in the integrator guide. Verifying it from a real sandboxed app is a manual check recorded in the PR if feasible, otherwise noted as unverified.

## Out of scope

- Remote (non-loopback) access, TLS, multi-user auth.
- Changes to the Windows named-pipe transport.

## References

#834, #581, `crates/service/src/transport.rs`, `crates/service/src/cli.rs` (`--connect`), `crates/service/src/main.rs` (`LCG_SOCKET_PATH`), the connection scopes and `--writable-groups` docs in `docs/ipc-mcp-reference.md`.
```

</details>

## Background

This implements community request #834. #834 is the record for the reporter; this issue is the spec. The change alters how clients authenticate to the service, so the Plan stage must be explicit about every decision, and the ADR records the threat model.

**The problem.** The macOS App Sandbox denies `connect()` to a Unix domain socket outside the app's own container. No entitlement, temporary exception or security-scoped bookmark lifts this, and Apple DTS has confirmed it. The service listens only on a Unix socket at `LCG_SOCKET_PATH` (default `.lcg/service.sock`, relative to the working directory), or on a named pipe on Windows. So a sandboxed app cannot reach the service at all, and neither can any helper it spawns, since the helper inherits the sandbox. That includes an `--mcp-stdio --connect` helper, because it still dials the Unix socket.

**Today's workaround.** Users run a hand-made `socat` bridge from `127.0.0.1:<port>` to the socket, for example `socat TCP-LISTEN:44100,bind=127.0.0.1,fork,reuseaddr UNIX-CONNECT:$HOME/.lcg/service.sock`. This was reported from WebBrain, a sandboxed macOS app with an optional LCG plugin. The bridge is an extra process that can fail. Worse, it gives every local process full access with no check at all: the socket's filesystem-permission check no longer applies once the socket is bridged to TCP.

**Why now.** The Windows IPC spike, #581, was meant to settle loopback TCP as well. Windows has since shipped on a named pipe, so the TCP design no longer waits on #581 and is settled here.

**Consistency with existing features (findings from the docs).**
- *Scopes are an MCP concept.* `docs/ipc-mcp-reference.md` states that the IPC socket "has no scopes at all". Scopes (`--scope=read,write,cypher,admin`) only decide which tools an `--mcp-stdio` process advertises and allows. So "TCP connections get the same scopes as socket connections" means a TCP connection, once authenticated, has the socket's full method surface. Scope restriction stays where it is today: in an MCP process that forwards to the service. FR-022 and FR-023 record this.
- *There is no per-socket connection limit today.* The limits that apply to socket connections are the request-line size limit (`LCG_REQUEST_MAX_BYTES`) and the rule of one request at a time per connection. "Same limits" in this spec means those.
- *`--writable-groups` is enforced inside the service*, at the one point every request reaches, so it applies to a TCP transport without any new policy.
- *The Windows `.lcg/service.endpoint` file* is plain text holding a pipe name. The TCP endpoint file follows its spirit: a discovery file beside the socket, so clients don't guess. It must not be confused with the Windows file.
- *The socket is bound before the database opens*, so recovery methods (`knowledge_recover`, `health_check`) are reachable while the service is degraded. TCP clients need the same reachability.
- *`knowledge_capabilities` feature strings* advertise what a build supports, never what is configured at run time.

**Prior art (web research).**
- *Tor ControlPort cookie authentication* is the closest analogue: a loopback TCP control port; a cookie file that only permitted users can read; and an `AUTHENTICATE` command that must come first, with an unauthenticated connection closed on any other command.
- *Bitcoin Core RPC* writes a `.cookie` file in the data directory at startup and accepts it as credentials on its loopback port. It regenerates the cookie on every start, which is a different rotation model from the persistent token requested here.
- *Jupyter kernels* write a connection file (ports plus an HMAC key) with user-only permissions in a runtime directory. It is the discovery-file pattern, though Jupyter puts the secret in the file itself, which this spec forbids.
- *Unauthenticated loopback services* (for example Chrome's remote-debugging port, and Ollama's default) show the risk being designed out here. Any local process, and in some cases a web page using DNS rebinding or cross-origin requests to `127.0.0.1`, can drive them.
- *Browser-originated requests.* Because the first line must be a valid authentication message carrying a proof made from the token, a browser's HTTP request to the port (`POST / HTTP/1.1`) is refused before anything runs.
- *macOS App Sandbox.* Outbound TCP, even to loopback, needs the `com.apple.security.network.client` entitlement. A sandboxed app also cannot read arbitrary files outside its container, so reading the endpoint and token files needs a user-granted security-scoped bookmark, or files placed where the app may read them, for example an App Group container. This is why the token file's location must be configurable, and why the integrator guide must cover it.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - A sandboxed app calls the service over authenticated loopback TCP (Priority: P1)

An operator starts the service with a loopback TCP listener. The service creates (or reuses) a token file that only the owning user can read, and listens on the requested loopback address alongside its Unix socket. A sandboxed macOS app (or a client in any language) connects to the port, answers the server's challenge with an authentication message as its first line (a proof made from the token, never the token itself), checks the server's own proof, and then uses the same newline-delimited JSON-RPC methods it would use over the socket.

**Why this priority**: This is the whole point of the request. Without it, sandboxed apps need an unauthenticated `socat` bridge.

**Independent Test**: Start the service with the listener on `127.0.0.1` port `0`. Read the bound port and the token file. Connect over TCP, authenticate, call `health_check`, `knowledge_status` and a write method, and get the same responses a socket client gets.

**Acceptance Scenarios**:

1. **Given** the service started with the loopback listener on port `0`, **When** it is ready, **Then** it is listening on a free loopback port. It reports the actual bound port (endpoint file and startup log), and the Unix socket still serves requests exactly as before.
2. **Given** a TCP client holding the correct token, **When** it sends the authentication message as its first line, **Then** it gets a success response, and every later request on that connection is served exactly as on the socket. That covers any method, progress/heartbeat streaming, cancel-on-disconnect, deadlines and the request-size limit.
3. **Given** an authenticated TCP connection, **When** the client calls any method a socket client can call, **Then** the result is the same as over the socket, including errors.
4. **Given** the service is degraded (database not yet open, or recovery needed), **When** an authenticated TCP client calls `health_check` or a recovery method, **Then** it is reachable exactly as it is over the socket.

---

### User Story 2 - Unauthenticated or wrongly authenticated TCP clients are refused (Priority: P1)

Any local process can open a TCP connection to a loopback port. The service accepts requests only from a client that proves it can read the token file. Anything else is refused with a distinct, documented error, the connection is closed, and the attempt is logged without the token.

**Why this priority**: This is the security boundary that replaces the socket's filesystem permission check. Without it the listener is the `socat` bridge again.

**Independent Test**: Connect with no token, with a wrong token, with a valid JSON-RPC method other than auth as the first line, and with non-JSON (e.g. an HTTP request line). Each gets the documented refusal (where a response can be written), the connection is closed, no method runs, and the log records the refusal without the token.

**Acceptance Scenarios**:

1. **Given** a TCP connection, **When** its first line is a request for any method other than authentication (e.g. `health_check`), **Then** the service answers with the documented "authentication required" error, closes the connection, and does not run the method.
2. **Given** a TCP connection, **When** its first line is an authentication message with a wrong, empty or missing token, **Then** the service answers with the documented "authentication failed" error, closes the connection, and logs the refusal without the presented or expected token.
3. **Given** a TCP connection, **When** its first line is not valid JSON-RPC (e.g. `GET / HTTP/1.1`), **Then** the connection is refused and closed without running anything.
4. **Given** a TCP connection that sends nothing, or an oversized first line, **When** the pre-authentication time or size bound is exceeded, **Then** the service closes the connection.
5. **Given** a Unix-socket client, **When** it sends requests with no authentication, **Then** it is served exactly as today.

---

### User Story 3 - Clients discover the endpoint instead of guessing (Priority: P2)

When the listener is on, the service writes an endpoint file beside the socket. It records the bound address, the port and the path of the token file, and never the token itself. A client (or the app's user, granting access once) reads the endpoint file, then the token file, and connects. The docs give a recommended machine-wide location for a service shared by several clients, so clients stop guessing `~/.lcg/service.sock`.

**Why this priority**: With port `0`, a client cannot connect without discovery. Even with a fixed port, a discovery file removes guesswork and points at the token. It is secondary to the listener and auth themselves.

**Independent Test**: Start with port `0`. Read the endpoint file, connect to the address it names, read the token from the path it names, authenticate and call a method. Assert the endpoint file does not contain the token string.

**Acceptance Scenarios**:

1. **Given** the listener is on, **When** the service has bound it, **Then** an endpoint file exists recording the actual bound address, port and token-file path, and it does not contain the token.
2. **Given** the service shuts down gracefully, **When** shutdown completes, **Then** the endpoint file no longer advertises a live listener. The token file is kept.
3. **Given** the documentation, **When** an integrator sets up a machine-wide service for several clients, **Then** they find a recommended fixed location for the socket, endpoint and token files and know where each file lives.

---

### User Story 4 - A sandboxed app's MCP helper reaches the service (Priority: P2)

A sandboxed app often reaches the service through an `--mcp-stdio` helper it spawns (attached mode). That helper inherits the sandbox and today dials the Unix socket. The Plan stage decides whether attached mode gains a TCP form (a TCP endpoint plus the token file) and records why. If it does, the helper connects and authenticates over TCP and keeps its own `--scope` restriction. If it does not, the integrator guide says how a sandboxed helper should reach the service instead.

**Why this priority**: The issue names the helper as the main user of this path, but a direct TCP client (User Story 1) already unblocks sandboxed apps. The helper form is therefore a decision to make and document, not a prerequisite.

**Independent Test**: If a TCP form is adopted: run `--mcp-stdio` attached over TCP with `--scope=read`, then call a read tool (works) and a write tool (refused by scope). If it is not adopted: the ADR and integrator guide state the reason and the alternative.

**Acceptance Scenarios**:

1. **Given** the TCP form of attached mode is adopted, **When** the helper's first `tools/call` dials, **Then** it authenticates with the token from the token file and forwards the call. Its `--scope` limits its tools exactly as over the socket, and the daemon's `--writable-groups` applies.
2. **Given** the TCP form is adopted and the token is wrong or unreadable, **When** the helper dials, **Then** the call fails with a clear error naming the token file (never the token), and does not hang.

---

### User Story 5 - Operators understand and control the security trade-off (Priority: P3)

An operator enabling the listener can read, in one place, what changes: any local process that can read the token file can connect, and the socket's filesystem-permission check no longer protects TCP clients. They can also find how to rotate the token, how to confirm the default is unchanged, and how `knowledge_capabilities` advertises the feature. The ADR records the threat model, closes the TCP part of #581, and decides the `--extra-socket` alternative.

**Why this priority**: Documentation and capability advertising are required, but they are not on the critical path of the working slice.

**Independent Test**: The docs and ADR contain the threat model, the rotation procedure and the `--extra-socket` decision. `knowledge_capabilities` lists the new feature string on builds that support the listener.

**Acceptance Scenarios**:

1. **Given** a build that supports the listener, **When** a client calls `knowledge_capabilities`, **Then** `features` includes the new feature string (e.g. `tcp_listener`), whether or not the listener is enabled.
2. **Given** an operator wants a new token, **When** they follow the documented rotation procedure, **Then** clients using the old token are refused afterwards and clients using the new token are accepted.

---

### Edge Cases

- **Non-loopback address** (`0.0.0.0`, `::`, a LAN IP, a public IP): startup fails with an error naming the setting and the address. Nothing is bound.
- **A hostname instead of an IP literal** (`localhost`): refused at startup with an error that suggests `127.0.0.1` or `::1`. No name resolution is done (see Assumptions).
- **Other loopback forms** (`127.0.0.2`, any `127.0.0.0/8` address, IPv4-mapped `::ffff:127.0.0.1`): Plan decides whether they are accepted. Whatever is accepted must be a loopback address and the rule must be documented.
- **Malformed value** (missing port, port out of range, empty value set via the environment variable): startup error naming the setting. It is never silently treated as "off".
- **Port already in use**: startup fails with a clear error. The service does not fall back to another port, and it does not run with only the socket while the user believes TCP is on.
- **Token file exists with looser permissions than owner-only**: either refused at startup or tightened to owner-only with a logged warning; Plan picks one (FR-010).
- **Token file exists but is empty, unreadable or malformed**: startup fails with an error naming the file, not its contents.
- **Token file path is a symlink, a directory, or a file owned by another user**: refused at startup.
- **Token file's directory does not exist**: handled the same way as the socket's directory today (created, or an error), consistently.
- **Stale endpoint file after a crash**: a client connecting to the recorded port gets connection-refused (or, if another process now owns the port, an authentication failure: that process cannot produce the server proof, and learns nothing about the token; because the proofs are bound to the port, this holds even if it relays the handshake to the daemon restarted on another port). The docs tell clients to treat the endpoint file as a hint and fall back to retrying.
- **A second service instance with the same socket path**: behaves as today for the socket. The TCP listener must not overwrite a live instance's endpoint file or token file while the socket bind is refused.
- **A second authentication message after a successful one**: Plan defines this (e.g. accepted as a harmless no-op, or rejected with an error that leaves the connection open). It must never de-authenticate or crash.
- **The authentication message sent over the Unix socket**: Plan defines this. It must not be required, and it must not change what a socket connection can do.
- **A client that authenticates and then idles**: treated like an idle socket connection today. There is no new idle timeout after authentication.
- **Many unauthenticated connections opened at once**: each is bounded in time and size, so they cannot hold resources indefinitely (FR-014).
- **Token rotated while connections are open**: connections already authenticated keep working until they close or the service restarts, as the rotation procedure documents.
- **Windows**: see FR-004 and Assumptions.

## Requirements *(mandatory)*

### Functional Requirements

**Listener**

- **FR-001**: The service MUST accept an opt-in setting, `--listen-tcp <addr:port>` with the environment equivalent `LCG_LISTEN_TCP`, that enables a TCP listener. The flag MUST win over the environment variable, matching existing flag/env precedence. Unset means no listener.
- **FR-002**: The listener MUST bind only to a loopback IP address (at minimum `127.0.0.1` and `::1`). Any non-loopback address, wildcard address, hostname or malformed value MUST fail startup with an error naming the setting and the offending value, before anything is bound.
- **FR-003**: Port `0` MUST bind a free port chosen by the operating system. The actual bound address and port MUST be logged at startup and recorded in the endpoint file (FR-016).
- **FR-004**: On platforms where this feature is not supported (Windows, per Assumptions), setting the listener MUST fail startup with an error stating that it is unsupported on this platform. It MUST NOT be silently ignored.
- **FR-005**: The listener MUST serve the same newline-delimited JSON-RPC 2.0 protocol as the Unix socket, alongside it. The Unix socket's behaviour, path and access MUST be unchanged.
- **FR-006**: A failure to bind the TCP listener (e.g. the port is in use) MUST fail startup with a clear error. The service MUST NOT run with only the socket while TCP was requested.
- **FR-007**: The TCP listener MUST have the same readiness semantics as the socket: it is reachable for authentication, `health_check` and the recovery methods whenever the socket is, including while the service is degraded.

**Token authentication**

- **FR-008**: When the listener is enabled, the service MUST use a token file. If the file is absent, the service MUST create it with a newly generated, cryptographically random token and owner-only permissions (0600). If the file exists, the service MUST read the token from it. The default location is beside the socket (e.g. `.lcg/service.token`), and it MUST be configurable by both a flag and an environment variable.
- **FR-009** *(amended during Validate, PR #1049)*: The token file MUST be created with owner-only permissions from its first byte, so no window exists in which another user could read it, and creation MUST never replace an existing file. Where the filesystem supports hard links, creation MUST also be atomic, so no reader sees a partial file. On a filesystem without hard links the file is created in place instead; that is not atomic, so an instance starting at the same moment may see the file empty and fail to start as malformed. This is documented.
- **FR-010**: An existing token file whose permissions are looser than owner-only MUST either be refused at startup (with an error naming the file and its mode) or be tightened to owner-only with a logged warning. Plan picks one and documents it. A token file that is a symlink, a directory, owned by another user, empty or malformed MUST fail startup with an error naming the file, never its contents.
- **FR-011** *(amended twice by the maintainer during Validate, PR #1049)*: Every TCP connection MUST authenticate with a mutual challenge-response in which the token never crosses the connection. On accept the server sends a greeting with a fresh random server nonce. The client's first line MUST be an authentication request carrying its own fresh client nonce and `HMAC-SHA256(token, "lcg-tcp-client" || port || server_nonce || client_nonce)`. The server MUST verify it in constant time and reply with `HMAC-SHA256(token, "lcg-tcp-server" || port || client_nonce || server_nonce)`. A client MUST verify the server's proof in constant time before sending any request. `port` is the TCP port as a 2-byte big-endian `u16`: the client MUST use the port it dialled, and the server MUST use its own bound local port, never the peer's, so a process relaying the handshake from one port to the daemon on another fails both checks. The original form of this requirement, a first line carrying the token itself, let any process that took over the port while the daemon was down capture the token.
- **FR-012**: If the first line is not a valid authentication request, the service MUST answer (where a response can be written) with a documented "authentication required" error, close the connection, and not run any method. That covers another method, invalid JSON, or a non-JSON line. If the token is wrong, empty or missing, it MUST answer with a documented "authentication failed" error and close the connection. Both errors MUST be distinct from every existing error code or reason, and MUST be documented in the IPC reference.
- **FR-013**: After a successful authentication the service MUST answer with a success response. From then on the connection MUST behave exactly like a socket connection.
- **FR-014**: Before authentication, a TCP connection MUST be bounded in both time and the size of its first line. A connection that sends nothing within the time bound, or a first line beyond the size bound, MUST be closed. The bounds MUST be documented. Plan chooses their values; the size bound needs to be far smaller than `LCG_REQUEST_MAX_BYTES`.
- **FR-015**: The token MUST never appear in any log line, error message, response, telemetry event or the endpoint file. That covers both the expected token and any token a client presents. Each refused TCP connection MUST be logged with its reason (e.g. "auth required", "auth failed", "auth timeout") and without the token.
- **FR-016**: Connections over the Unix socket (and the Windows named pipe) MUST NOT require authentication, as today.

**Discovery**

- **FR-017**: When the listener is enabled, the service MUST write an endpoint file beside the socket after binding. The file MUST record the bound address, the port and the absolute path of the token file, and MUST NOT contain the token. Its format MUST be machine-readable and documented. Its name and contents MUST NOT be confusable with the Windows `.lcg/service.endpoint` pipe-name file: a client reading a discovery file must be able to tell which transport it describes.
- **FR-018**: On graceful shutdown, the service MUST remove the endpoint file, or otherwise mark it as not live. The token file MUST be kept.
- **FR-019**: The documentation MUST give a recommended machine-wide location for a service that serves several clients (for example a fixed `LCG_SOCKET_PATH` under `~/.lcg/`), and state where the socket, endpoint and token files live relative to it.

**MCP attached mode**

- **FR-020**: Plan MUST decide whether `--mcp-stdio --connect` gains a TCP form (a TCP endpoint plus the token file), and record the decision and its reason in the ADR. If adopted, the helper MUST authenticate on every (re)connection using the token file. It MUST report an unreadable token file or failed authentication as a clear error naming the file (never the token), consistent with attached mode's existing error and retry behaviour. It MUST keep its `--scope` restriction exactly as over the socket.
- **FR-021**: If the TCP form of attached mode is not adopted, the integrator guide MUST say how a sandboxed app's helper should reach the service instead.

**Scopes and limits**

- **FR-022**: An authenticated TCP connection MUST have exactly the method surface of a Unix-socket connection. The socket has no scopes, so neither does a TCP connection. Every service-wide policy MUST apply to TCP clients identically, including the per-group write allow-list (`--writable-groups` / `LCG_WRITABLE_GROUPS`), the refusal of `knowledge_query_cypher` while that list is set, the request-line size limit (`LCG_REQUEST_MAX_BYTES`), one request at a time per connection, cancel-on-disconnect and deadlines.
- **FR-023**: Scope restriction (`--scope=read`, etc.) MUST remain a property of the MCP process. A client that wants a read-only connection gets it by going through an MCP helper with `--scope=read`, over whichever transport that helper uses. The IPC reference MUST state this for TCP clients. Plan may propose a TCP-level scope only if it records why in the ADR.

**Default unchanged**

- **FR-024**: With the listener not enabled, the service MUST behave exactly as before: no TCP socket bound, and no token file or endpoint file created, read or modified.

**Capabilities, docs, changelog, ADR**

- **FR-025**: `knowledge_capabilities` MUST advertise a new feature string (e.g. `tcp_listener`) on builds that support the listener, whether or not it is enabled. This follows the rule that feature strings report build support, not run-time configuration. The string MUST be added to the IPC reference's feature-string table.
- **FR-026**: `docs/configuration.md` MUST document the listener setting, the token-file setting, their environment equivalents, defaults, validation rules and the files created.
- **FR-027**: `docs/operations.md` MUST document the threat model, covering at least these points:
  - any local process that can read the token file can connect, with the full method surface;
  - the socket's filesystem-permission check does not apply to TCP clients;
  - there is no TLS, because traffic never leaves loopback;
  - how browser-originated requests are refused;
  - the token-rotation procedure.
- **FR-028**: The integrator guide MUST replace the `socat` recipe with the sandboxed-app path, covering:
  - enabling the listener;
  - the network-client entitlement;
  - how a sandboxed app obtains read access to the endpoint and token files (e.g. a user-granted security-scoped bookmark, or a token/endpoint location inside an App Group container);
  - authenticating;
  - the MCP helper path (FR-020/FR-021).
- **FR-029**: A changelog fragment MUST be added under `changelog.d/` per the repo convention. No `CHANGELOG.md` edit.
- **FR-030**: An ADR numbered from this issue (`docs/adr/1042-<slug>.md`) MUST record the threat model and the decisions left to Plan (FR-010, FR-014, FR-020, FR-023, and the second-auth and socket-auth edge cases). It MUST close the TCP part of #581 and state whether `--extra-socket` (#834's alternative: a second socket inside an App Group container) is rejected, deferred or included, with the reason.
- **FR-031**: The token file's location MUST be configurable independently of the socket path, so an operator can place it where a sandboxed client may read it.

### Key Entities *(if applicable)*

- **TCP listener**: An optional, loopback-only network endpoint serving the existing JSON-RPC protocol beside the Unix socket.
- **Token file**: An owner-only file holding a random secret, created or reused at startup. Being able to read it is what entitles a TCP client to connect.
- **Endpoint file**: A discovery file, written when the listener is bound, recording the bound address, port and token-file path, never the token.
- **Authentication message**: The mandatory first request on every TCP connection, answering the server's challenge with a proof made from the token (never the token itself). It has documented success and refusal responses; the success response carries the server's own proof.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: With the listener on `127.0.0.1` port `0`, a client that reads the endpoint file and the token file can authenticate and call every method a socket client can call, with the same results. An automated test covers a read, a write, a streaming call and a degraded-mode call.
- **SC-002**: In automated tests, 100% of TCP connections with no token, a wrong token, a non-auth first line, a non-JSON first line, an oversized first line, or no first line within the time bound are refused and closed, and no method runs.
- **SC-003**: Every non-loopback, wildcard, hostname or malformed listener value fails startup in automated tests, and nothing is bound.
- **SC-004**: A newly created token file has owner-only (0600) permissions. A looser pre-existing file is handled per the chosen policy. Both cases have automated tests.
- **SC-005**: Across all tests of this feature, the token string never appears in captured logs, error responses or the endpoint file (asserted by searching for it).
- **SC-006**: Automated tests show that `--writable-groups` refuses the same writes, and the cypher refusal applies, over TCP exactly as over the socket.
- **SC-007**: With the listener not enabled, an automated test shows that no TCP port is bound and no token or endpoint file is created.
- **SC-008**: A sandboxed-app integrator can replace a `socat` bridge using only the integrator guide. Verifying it from a real sandboxed app is a manual check recorded in the PR; if that is not feasible, the PR says it is unverified.
- **SC-009**: The full test suite and the e2e jobs pass in CI.

## Assumptions

- **Platforms: macOS and Linux only.** The motivating case is the macOS sandbox. Windows already has a named pipe limited to the service's user, and Windows has no 0600 file-mode semantics. Enabling the listener on Windows is therefore a startup error (FR-004), and Windows TCP support is a possible follow-up. The `tcp_listener` feature string is absent on Windows builds.
- **IP literals only.** The listener address must be an IP literal; `localhost` and other hostnames are refused rather than resolved. This avoids depending on name resolution for a security boundary. It is reversible if users ask for `localhost`.
- **The token is persistent.** It is read once at startup and reused across restarts until rotated. Rotation means replacing (or deleting) the token file and restarting the service; already-open connections are not re-checked. Bitcoin Core's per-start cookie model was considered; a persistent token is what the issue asks for, and it lets a sandboxed app keep a single file grant.
- **One token per service.** There is no per-client identity, consistent with `--writable-groups` being one policy per service.
- **No TCP scopes.** Socket connections have no scopes, so an authenticated TCP connection gets the full method surface. Read-only access is obtained through an MCP helper's `--scope`.
- **Stale endpoint files are possible.** After a crash an endpoint file may be stale. Clients treat it as a hint, and a stale port yields connection-refused or an authentication failure, never access.
- **Process supervision is out of scope.** Starting the service (e.g. a LaunchAgent) is left to the operator; the docs may give an example.
- **Constraints carried from the issue:**
  - there is no storage, WAL or migration change;
  - there is no TLS, because traffic never leaves loopback;
  - the default (listener off) creates no new files and binds nothing.

**Decisions delegated to Plan** (by the issue author; to be recorded in the ADR, not blocking this spec):
- whether a too-loose token file is refused or tightened;
- the pre-authentication time and size bounds;
- the exact shape of the authentication message and its error codes or reasons;
- how a second authentication, or authentication over the Unix socket, behaves;
- which loopback forms beyond `127.0.0.1` and `::1` are accepted;
- the endpoint file's name and format;
- whether attached MCP mode gains a TCP form;
- the `--extra-socket` decision.

## Out of Scope *(optional)*

- Remote (non-loopback) access, TLS, and multi-user or per-client authentication or authorization.
- Changes to the Windows named-pipe transport, and the TCP listener on Windows (a possible follow-up).
- A TCP-level scope system (unless Plan records a reason to include it; FR-023).
- An HTTP or WebSocket transport. The listener speaks the existing newline-delimited JSON-RPC only.
- Automatic token rotation, token expiry, or re-checking open connections after rotation.
- Process supervision or installers (LaunchAgent, systemd units), beyond documentation examples.
- `--extra-socket` implementation, unless the ADR decides to include it (FR-030).

## Source References *(optional)*

- #834 — community request (WebBrain, sandboxed macOS app); the `socat` workaround.
- #581 — Windows IPC spike, which originally covered loopback TCP; Windows shipped on a named pipe.
- `docs/ipc-mcp-reference.md` — "Windows: named pipe" (the endpoint file); "Connections, concurrency and timeouts"; "Scopes" (the IPC socket has no scopes); "Per-group write allow-list"; `knowledge_capabilities` feature strings (they report build support, not run-time state).
- `docs/configuration.md` — `LCG_SOCKET_PATH`, `--connect`, `--writable-groups`, `LCG_REQUEST_MAX_BYTES`.
- `docs/operations.md` — the socket is bound before the database opens (degraded-mode reachability).
- `docs/integrator-guide.md` — "Socket" ("The protocol has no authentication; anything that can open the socket can use it").
- ADR-0742 (per-group write allow-list), ADR-0914 (declined pipelining on one connection), ADR-0293 (request-line limit).
- Tor control-port specification — cookie authentication (`CookieAuthentication`, `AUTHENTICATE` as the first command).
- Bitcoin Core RPC — the `.cookie` file in the data directory.
- Jupyter — kernel connection files with user-only permissions.
- Apple App Sandbox — the `com.apple.security.network.client` entitlement; file access outside the container via security-scoped bookmarks or App Group containers.
