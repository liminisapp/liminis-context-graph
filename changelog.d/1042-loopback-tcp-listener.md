### Added

- **Opt-in loopback TCP listener with token authentication, for sandboxed clients (#1042,
  implements #834).** The macOS App Sandbox blocks a sandboxed app (and every helper it spawns)
  from opening the Unix socket, which used to need a hand-made `socat` bridge open to every local
  process. `--listen-tcp <ip>:<port>` / `LCG_LISTEN_TCP` now also serves the same JSON-RPC on a
  loopback TCP port, beside the socket. It is **off by default**: without it nothing is bound and
  no file is created, so nothing changes for existing raw-socket clients, the liminis Electron app
  (`graphiti_service.py`) or MCP clients.
  - Only loopback IP literals are accepted (`127.0.0.0/8`, `[::1]`; port `0` picks a free port).
    A wildcard, any other address, an IPv4-mapped address, a hostname, an empty value or a port
    already in use fails startup naming the setting. macOS and Linux only: setting it on Windows
    fails startup.
  - Every TCP connection starts with a **mutual challenge-response handshake**, so the token
    never crosses the connection:
    - the server greets with `auth_challenge` and a fresh 32-byte nonce;
    - the client answers `auth` with its own nonce and an HMAC-SHA256 proof keyed with the token;
    - the server replies with its own proof, which the client checks before sending any request.

    After that the connection behaves exactly like a socket connection: every method, streaming,
    deadlines and `--writable-groups`. Two new error codes close the connection: **`-32008`**
    (`auth_required`: the first line was not an `auth` request) and **`-32009`** (`auth_failed`:
    a wrong, malformed or missing proof). Before authenticating, a connection gets 10 s from
    accept to send one line of at most 4096 bytes, and at most 64 connections may wait at once.
    The wire format is in `docs/ipc-mcp-reference.md`.
  - The token file (default `.lcg/service.token`, beside the socket; `--tcp-token-file` /
    `LCG_TCP_TOKEN_FILE` to move it) is created `0600` with a random token if absent and reused
    across restarts. A file readable by other users, a symlink, a directory, another user's file or
    a malformed one fails startup (never tightened).
  - The endpoint file `.lcg/service.tcp.json` records the bound address, port and the token file's
    absolute path (never the token), and is removed on graceful shutdown.
  - Attached MCP mode reaches the listener too: `--mcp-stdio --connect tcp://127.0.0.1:<port>
    --tcp-token-file <path>`, running the handshake on every dial, forwarding nothing to a peer
    that cannot prove it holds the token, and keeping its `--scope`.
  - `auth` is also answered on the Unix socket and named pipe, as a no-op success (it used to be
    `Method not found`); it is never required there. Not **BREAKING**: no existing method changes.
  - Detect support with the new `tcp_listener` feature string in `knowledge_capabilities`
    (reported on macOS and Linux builds whether or not the listener is enabled).
  - Over TCP there is no half-close: read EOF cancels an in-flight `knowledge_process_chunk` /
    `knowledge_process_document`, so a TCP client must keep its write side open until it has read
    the response. See [ADR-1042](docs/adr/1042-opt-in-loopback-tcp-listener-token-auth.md) and the
    integrator guide's "Sandboxed macOS apps" section.

### Security

- **What enabling `--listen-tcp` changes (#1042).** Any local process that can read the token file
  can connect, with the full method surface; the socket's filesystem-permission check does not
  apply to TCP clients. There is no TLS (loopback only) and one token per service. A browser's
  request to the port (including through DNS rebinding) is refused before anything runs, because
  the first line must be a JSON `auth` request with a proof made from the token. The token never
  crosses the connection: a process that binds the port while the service is down learns nothing
  about the token. Both proofs also cover the service's port (the client's dialled port, the
  service's own bound port), so such a process cannot relay a client's session to the service
  restarted on another port either; the client gets an authentication failure. Proofs are
  compared in constant time, and the token
  is never logged, returned or written to the endpoint file. To rotate it, stop the service, delete
  or replace the token file, and restart. Known limit: any local process can occupy the 64
  pre-authentication slots and lock TCP clients out (the socket is unaffected). Refusals are
  logged at most 10 per 10 s, with the rest counted by reason in a summary line, so a connection
  flood cannot grow the log without bound. See the threat model in `docs/operations.md`.
