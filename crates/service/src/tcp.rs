//! Opt-in loopback TCP listener: configuration, token file and endpoint file (issue #1042,
//! ADR-1042).
//!
//! The listener itself is accepted in `run_socket_service` and authenticated in
//! [`crate::connection`]; this module owns everything around it that touches configuration or
//! the filesystem:
//!
//! - **Address.** [`parse_listen_addr`] accepts only a loopback IP literal (`127.0.0.0/8` or
//!   `::1`) with a port; anything else — a wildcard, a LAN address, a hostname, an IPv4-mapped
//!   IPv6 address — is refused before anything is bound.
//! - **Token file.** [`load_or_create_token`] creates an owner-only (0600) file holding a random
//!   token, or reads an existing one after checking it is a regular file, owned by this user, and
//!   not readable by anyone else. A file with looser permissions is **refused, never tightened**.
//!   The raw token is kept in memory for the daemon's lifetime ([`ExpectedToken`]), because it
//!   is the HMAC key of the challenge-response handshake ([`crate::tcp_auth`]); it is never
//!   logged or sent, its `Debug` is redacted, and errors name the path, never the contents.
//! - **Endpoint file.** [`EndpointFileGuard`] writes `<socket>.tcp.json` (address, port, absolute
//!   token-file path, pid — never the token) and removes it on drop if it still records this
//!   process.
//!
//! Unix only: Windows already has an owner-only named pipe and no 0600 file mode, so the listener
//! is a startup error there (FR-004).

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub use crate::connection::ExpectedToken;

/// The CLI flag that enables the listener.
pub const LISTEN_FLAG: &str = "--listen-tcp";
/// The environment equivalent of [`LISTEN_FLAG`]; the flag wins.
pub const LISTEN_ENV_VAR: &str = "LCG_LISTEN_TCP";
/// The CLI flag naming the token file (daemon and attached MCP).
pub const TOKEN_FILE_FLAG: &str = "--tcp-token-file";
/// The environment equivalent of [`TOKEN_FILE_FLAG`]; the flag wins.
pub const TOKEN_FILE_ENV_VAR: &str = "LCG_TCP_TOKEN_FILE";

/// Shortest token accepted from a file (a generated one is 64 hex characters).
pub const TOKEN_MIN_LEN: usize = 32;
/// Longest token accepted from a file. Keeps the `auth` line far inside the pre-auth line bound.
pub const TOKEN_MAX_LEN: usize = 256;
/// A token file larger than this is refused without being read in full.
const TOKEN_FILE_MAX_BYTES: u64 = 4096;
/// Random bytes in a generated token (hex-encoded, so 64 characters).
const GENERATED_TOKEN_BYTES: usize = 32;

/// Parses and validates a listener address (`setting` names the flag or variable for errors).
///
/// Accepted: an IP literal in `127.0.0.0/8` or `::1`, with a port (`0` = any free port).
/// Refused: wildcards, any non-loopback address, IPv4-mapped IPv6 (`::ffff:127.0.0.1`, whose
/// dual-stack meaning is platform-dependent), hostnames (no name resolution is done for a
/// security boundary), a missing port and an empty value.
pub fn parse_listen_addr(value: &str, setting: &str) -> Result<SocketAddr, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err(format!(
            "{setting} is empty; give a loopback address and port such as 127.0.0.1:0 or [::1]:0"
        ));
    }
    let addr: SocketAddr = value.parse().map_err(|_| {
        let host = value.rsplit_once(':').map(|(h, _)| h).unwrap_or(value);
        if !host.starts_with('[') && host.chars().any(|c| c.is_ascii_alphabetic()) {
            format!(
                "{setting} '{value}' is not an IP literal: hostnames such as 'localhost' are not \
                 resolved; use 127.0.0.1:<port> or [::1]:<port>"
            )
        } else {
            format!(
                "{setting} '{value}' is not a valid <ip>:<port> address; use a loopback address \
                 and port such as 127.0.0.1:0 or [::1]:0 (port 0 picks a free port)"
            )
        }
    })?;
    let loopback = match addr.ip() {
        IpAddr::V4(ip) => ip.is_loopback(),
        // `Ipv6Addr::is_loopback` is true only for `::1`, never for `::ffff:127.x`.
        IpAddr::V6(ip) => ip.is_loopback(),
    };
    if !loopback {
        return Err(format!(
            "{setting} '{value}' is not a loopback address: the TCP listener binds only to \
             127.0.0.0/8 or ::1 (remote access is not supported)"
        ));
    }
    Ok(addr)
}

/// Resolves the listener address from the flag and the environment value (the flag wins).
/// `None` means the listener is off. A set-but-empty environment value is an error, never "off".
pub fn resolve_listen(flag: Option<&str>, env: Option<&str>) -> Result<Option<SocketAddr>, String> {
    match (flag, env) {
        (Some(v), _) => parse_listen_addr(v, LISTEN_FLAG).map(Some),
        (None, Some(v)) if v.trim().is_empty() => Err(format!(
            "{LISTEN_ENV_VAR} is set but empty; unset it to disable the TCP listener, or set it \
             to a loopback address such as 127.0.0.1:0"
        )),
        (None, Some(v)) => parse_listen_addr(v, LISTEN_ENV_VAR).map(Some),
        (None, None) => Ok(None),
    }
}

/// Resolves the token-file path (the flag wins over the environment; default: beside the
/// socket) and makes it absolute, so the endpoint file and logs name an unambiguous path.
pub fn resolve_token_file(
    flag: Option<&str>,
    env: Option<&str>,
    socket_path: &str,
) -> Result<PathBuf, String> {
    let path = match (flag, env) {
        (Some(v), _) if v.trim().is_empty() => {
            return Err(format!("{TOKEN_FILE_FLAG} is empty; give a file path"))
        }
        (Some(v), _) => PathBuf::from(v),
        (None, Some(v)) if v.trim().is_empty() => {
            return Err(format!(
                "{TOKEN_FILE_ENV_VAR} is set but empty; unset it to use the default \
                 (beside the socket), or give a file path"
            ))
        }
        (None, Some(v)) => PathBuf::from(v),
        (None, None) => token_file_for(socket_path),
    };
    Ok(std::path::absolute(&path).unwrap_or(path))
}

/// The default token file: the socket path with extension `token` (`.lcg/service.token`).
pub fn token_file_for(socket_path: &str) -> PathBuf {
    Path::new(socket_path).with_extension("token")
}

/// The TCP endpoint file: the socket path with extension `tcp.json` (`.lcg/service.tcp.json`).
/// Distinct from Windows' `service.endpoint`, which holds a pipe name.
pub fn tcp_endpoint_file_for(socket_path: &str) -> PathBuf {
    Path::new(socket_path).with_extension("tcp.json")
}

/// Checks a token's format. The message never includes the token.
fn validate_token(token: &str) -> Result<(), &'static str> {
    if token.is_empty() {
        return Err("it is empty");
    }
    if token.len() < TOKEN_MIN_LEN || token.len() > TOKEN_MAX_LEN {
        return Err("the token must be 32 to 256 characters long");
    }
    if !token
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"._~+/=-".contains(&b))
    {
        return Err("the token may contain only letters, digits and ._~+/=-");
    }
    Ok(())
}

/// Reads at most [`TOKEN_FILE_MAX_BYTES`] + 1 bytes and returns the trimmed token, validated.
fn read_token_from(mut file: impl Read, path: &Path) -> Result<String, String> {
    let mut bytes = Vec::new();
    (&mut file)
        .take(TOKEN_FILE_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read token file {}: {e}", path.display()))?;
    if bytes.len() as u64 > TOKEN_FILE_MAX_BYTES {
        return Err(format!(
            "token file {} is larger than {TOKEN_FILE_MAX_BYTES} bytes; it is not a token file",
            path.display()
        ));
    }
    let text = String::from_utf8(bytes).map_err(|_| {
        format!(
            "token file {} is malformed: it is not valid UTF-8",
            path.display()
        )
    })?;
    // Trailing whitespace is tolerated, so `echo … > file` and `openssl rand … > file` work.
    let token = text.trim_end_matches(|c: char| c.is_ascii_whitespace());
    validate_token(token)
        .map_err(|why| format!("token file {} is malformed: {why}", path.display()))?;
    Ok(token.to_string())
}

/// The token file the daemon loaded, and whether it created it.
pub struct LoadedToken {
    pub expected: ExpectedToken,
    pub created: bool,
}

/// Opens and validates an existing token file without following a symlink, checking the open
/// descriptor (no check-then-open race). `Ok(None)` when the file does not exist.
fn read_existing_token(path: &Path) -> Result<Option<String>, String> {
    let file = match OpenOptions::new()
        .read(true)
        // O_NONBLOCK: never hang on a FIFO planted at the path; harmless for a regular file.
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            return Err(format!(
                "token file {} is a symlink; refusing it (point {TOKEN_FILE_FLAG} at the real \
                 file instead)",
                path.display()
            ))
        }
        Err(e) => return Err(format!("cannot open token file {}: {e}", path.display())),
    };
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot inspect token file {}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "token file {} is not a regular file; refusing it",
            path.display()
        ));
    }
    // SAFETY: geteuid has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(format!(
            "token file {} is owned by uid {}, not by this user (uid {euid}); refusing it",
            path.display(),
            meta.uid()
        ));
    }
    let mode = meta.mode() & 0o7777;
    if mode & 0o077 != 0 {
        return Err(format!(
            "token file {} has mode {mode:04o}, which lets other users read it; refusing it \
             (it is never tightened automatically, since it may already have been read). Run \
             `chmod 600 {}` if nobody else could have read it, or delete it to have a new \
             token generated",
            path.display(),
            path.display()
        ));
    }
    if meta.len() > TOKEN_FILE_MAX_BYTES {
        return Err(format!(
            "token file {} is larger than {TOKEN_FILE_MAX_BYTES} bytes; it is not a token file",
            path.display()
        ));
    }
    read_token_from(file, path).map(Some)
}

fn generate_token() -> Result<String, String> {
    let mut bytes = [0u8; GENERATED_TOKEN_BYTES];
    getrandom::fill(&mut bytes)
        .map_err(|e| format!("cannot generate a random token (OS random source failed: {e})"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// A fresh random nonce for one side of the TCP handshake ([`crate::tcp_auth`]).
pub fn random_nonce() -> Result<crate::tcp_auth::Nonce, String> {
    let mut nonce = [0u8; crate::tcp_auth::NONCE_LEN];
    getrandom::fill(&mut nonce)
        .map_err(|e| format!("cannot generate a nonce (OS random source failed: {e})"))?;
    Ok(nonce)
}

/// Loads the daemon's token, creating the file first if it is absent (FR-008–FR-010).
///
/// Creation is atomic and never clobbers: the token is written to a 0600 temporary file in the
/// same directory, synced, then hard-linked into place. If another process created the file in
/// the meantime the link fails with `EEXIST` and that file is read instead. On a filesystem
/// without hard links the file is created in place instead ([`create_in_place`]).
pub fn load_or_create_token(path: &Path) -> Result<LoadedToken, String> {
    if let Some(token) = read_existing_token(path)? {
        return Ok(LoadedToken {
            expected: ExpectedToken::from_token(&token),
            created: false,
        });
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| {
            format!(
                "cannot create the token file's directory {}: {e}",
                parent.display()
            )
        })?;
    }
    let token = generate_token()?;
    let tmp = {
        let mut name = path.as_os_str().to_owned();
        name.push(format!(".tmp.{}", std::process::id()));
        PathBuf::from(name)
    };
    // A leftover from a crashed process that had our pid; remove_file never follows a symlink.
    let _ = std::fs::remove_file(&tmp);
    let write_tmp = || -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        f.write_all(format!("{token}\n").as_bytes())?;
        f.sync_all()
    };
    if let Err(e) = write_tmp() {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot create token file {}: {e}", path.display()));
    }
    let linked = std::fs::hard_link(&tmp, path);
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => Ok(LoadedToken {
            expected: ExpectedToken::from_token(&token),
            created: true,
        }),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            // Lost a creation race: use the file the other process wrote, after the same checks.
            match read_existing_token(path)? {
                Some(token) => Ok(LoadedToken {
                    expected: ExpectedToken::from_token(&token),
                    created: false,
                }),
                None => Err(format!(
                    "token file {} appeared and disappeared during startup; retry",
                    path.display()
                )),
            }
        }
        Err(link_err) => {
            // Some filesystems (FAT/exFAT, some network, FUSE or container volumes) have no hard
            // links. Fall back to creating the file in place: still owner-only from the first
            // byte and never clobbering (`create_new`), but a concurrent reader may briefly see
            // it empty, which only makes that reader's startup fail as malformed.
            create_in_place(path, &token).map_err(|e| {
                format!(
                    "cannot create token file {}: {e} (hard-linking a temporary file into place \
                     failed first: {link_err})",
                    path.display()
                )
            })?;
            Ok(LoadedToken {
                expected: ExpectedToken::from_token(&token),
                created: true,
            })
        }
    }
}

/// Creates `path` directly with mode 0600, refusing to follow a symlink or replace a file.
fn create_in_place(path: &Path, token: &str) -> std::io::Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let written = f
        .write_all(format!("{token}\n").as_bytes())
        .and_then(|()| f.sync_all());
    if written.is_err() {
        // Never leave an empty or partial token file behind to fail the next start.
        let _ = std::fs::remove_file(path);
    }
    written
}

/// Reads the token an attached MCP helper keys its handshake proofs with (FR-020); the token
/// itself is never sent. Checks the format only: the daemon owns
/// the mode and owner checks, and the file may live in a location (an App Group container) whose
/// ownership the helper cannot judge. Errors name the path, never the contents.
pub fn read_token_for_client(path: &Path) -> Result<String, String> {
    let file = std::fs::File::open(path)
        .map_err(|e| format!("cannot read token file {}: {e}", path.display()))?;
    read_token_from(file, path)
}

/// The pid of another daemon that the endpoint file at `path` says is serving a TCP listener, if
/// it is still live. "Live" means two things: the recorded pid is a running process other than
/// this one, *and* the recorded loopback address accepts a connection. With both checks, a
/// stale file left by a crash, even one whose pid has since been reused, normally reads as not
/// live. A missing, unreadable or malformed file, or a non-loopback address, also reads as not
/// live.
///
/// The daemon calls this before it binds anything (the spec's second-instance edge case). Then a
/// second instance with the same socket path but a different port, or port 0, fails before it
/// can take over the first instance's socket or overwrite its endpoint file. Two instances
/// starting at the same instant can still both pass this check; that race is accepted.
///
/// The connection test opens a real connection to the live daemon and drops it unauthenticated,
/// so a refused second start briefly holds one of that daemon's pre-auth slots and is logged
/// there once as a refusal (usually `closed_before_auth`). A pid check alone would avoid that, but a reused pid
/// would then block startup after a crash.
pub fn live_endpoint_owner(path: &Path) -> Option<u32> {
    let text = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let pid = u32::try_from(v.get("pid")?.as_u64()?).ok()?;
    // A pid that does not fit a positive pid_t is never probed: kill(2) with 0 or a negative
    // pid targets a process group, not one process.
    let raw = libc::pid_t::try_from(pid).ok().filter(|p| *p > 0)?;
    if pid == std::process::id() {
        // A previous run that had our pid (e.g. pid 1 in a fresh container).
        return None;
    }
    // SAFETY: kill(2) with signal 0 sends nothing; it only checks that the process exists.
    let alive = unsafe { libc::kill(raw, 0) } == 0
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    if !alive {
        return None;
    }
    let ip: IpAddr = v.get("address")?.as_str()?.parse().ok()?;
    if !ip.is_loopback() {
        return None;
    }
    let port = u16::try_from(v.get("port")?.as_u64()?).ok()?;
    std::net::TcpStream::connect_timeout(
        &SocketAddr::new(ip, port),
        std::time::Duration::from_millis(500),
    )
    .ok()?;
    Some(pid)
}

/// Owns the endpoint file for the life of the daemon (FR-017/FR-018). Written atomically (a
/// temporary file renamed into place); removed on drop — a graceful shutdown, `knowledge_close`,
/// a startup-signal exit or an error return — but only while it still records this process's
/// pid, so a later instance's file is never deleted. A crash leaves a stale file; clients treat
/// it as a hint.
#[derive(Debug)]
pub struct EndpointFileGuard {
    path: PathBuf,
    pid: u32,
}

impl EndpointFileGuard {
    pub fn write(path: &Path, addr: SocketAddr, token_file: &Path) -> Result<Self, String> {
        let pid = std::process::id();
        let body = serde_json::json!({
            "transport": "tcp",
            "address": addr.ip().to_string(),
            "port": addr.port(),
            "token_file": token_file.to_string_lossy(),
            "pid": pid,
            "version": env!("CARGO_PKG_VERSION"),
        });
        let tmp = {
            let mut name = path.as_os_str().to_owned();
            name.push(format!(".tmp.{pid}"));
            PathBuf::from(name)
        };
        let _ = std::fs::remove_file(&tmp);
        let result = (|| -> std::io::Result<()> {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o644)
                .open(&tmp)?;
            f.write_all(format!("{body}\n").as_bytes())?;
            f.sync_all()?;
            std::fs::rename(&tmp, path)
        })();
        if let Err(e) = result {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!(
                "cannot write TCP endpoint file {}: {e}",
                path.display()
            ));
        }
        Ok(Self {
            path: path.to_path_buf(),
            pid,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for EndpointFileGuard {
    fn drop(&mut self) {
        let recorded = std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .and_then(|v| v.get("pid").and_then(serde_json::Value::as_u64));
        if recorded == Some(u64::from(self.pid)) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode_of(p: &Path) -> u32 {
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    fn write_mode(p: &Path, contents: &str, mode: u32) {
        std::fs::write(p, contents).unwrap();
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    const GOOD: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn loopback_literals_are_accepted() {
        for v in ["127.0.0.1:0", "127.0.0.2:5", "[::1]:0", " 127.0.0.1:44100 "] {
            let a = parse_listen_addr(v, LISTEN_FLAG).unwrap_or_else(|e| panic!("{v}: {e}"));
            assert!(a.ip().is_loopback(), "{v}");
        }
        assert_eq!(
            parse_listen_addr("127.0.0.1:44100", LISTEN_FLAG)
                .unwrap()
                .port(),
            44100
        );
    }

    #[test]
    fn non_loopback_and_malformed_values_are_refused_naming_the_setting() {
        for v in [
            "0.0.0.0:1",
            "[::]:1",
            "192.168.1.1:1",
            "8.8.8.8:53",
            "[::ffff:127.0.0.1]:1",
            "localhost:0",
            "127.0.0.1",
            "127.0.0.1:70000",
            "",
            "   ",
            "[::1]",
        ] {
            let e = parse_listen_addr(v, LISTEN_ENV_VAR).unwrap_err();
            assert!(e.contains(LISTEN_ENV_VAR), "{v:?}: {e}");
        }
        let e = parse_listen_addr("localhost:0", LISTEN_FLAG).unwrap_err();
        assert!(e.contains("127.0.0.1") && e.contains("[::1]"), "{e}");
        let e = parse_listen_addr("0.0.0.0:1", LISTEN_FLAG).unwrap_err();
        assert!(e.contains("not a loopback"), "{e}");
    }

    #[test]
    fn resolve_listen_flag_wins_and_empty_env_is_an_error() {
        assert_eq!(resolve_listen(None, None).unwrap(), None);
        let a = resolve_listen(Some("127.0.0.1:1"), Some("bogus")).unwrap();
        assert_eq!(a.unwrap().port(), 1);
        let a = resolve_listen(None, Some("[::1]:2")).unwrap();
        assert_eq!(a.unwrap().port(), 2);
        let e = resolve_listen(None, Some("")).unwrap_err();
        assert!(e.contains(LISTEN_ENV_VAR) && e.contains("empty"), "{e}");
        let e = resolve_listen(Some("0.0.0.0:1"), None).unwrap_err();
        assert!(e.contains(LISTEN_FLAG), "{e}");
    }

    #[test]
    fn token_file_resolution() {
        let p = resolve_token_file(None, None, ".lcg/service.sock").unwrap();
        assert!(p.is_absolute());
        assert!(p.ends_with(".lcg/service.token"), "{}", p.display());
        let p = resolve_token_file(Some("/x/flag.token"), Some("/y/env.token"), "s.sock").unwrap();
        assert_eq!(p, PathBuf::from("/x/flag.token"));
        let p = resolve_token_file(None, Some("/y/env.token"), "s.sock").unwrap();
        assert_eq!(p, PathBuf::from("/y/env.token"));
        assert!(resolve_token_file(None, Some(""), "s.sock")
            .unwrap_err()
            .contains(TOKEN_FILE_ENV_VAR));
        assert!(resolve_token_file(Some(""), None, "s.sock")
            .unwrap_err()
            .contains(TOKEN_FILE_FLAG));
    }

    #[test]
    fn default_paths_sit_beside_the_socket() {
        assert_eq!(
            token_file_for(".lcg/service.sock"),
            PathBuf::from(".lcg/service.token")
        );
        assert_eq!(
            tcp_endpoint_file_for(".lcg/service.sock"),
            PathBuf::from(".lcg/service.tcp.json")
        );
    }

    #[test]
    fn a_new_token_file_is_0600_hex_and_reused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/service.token");
        let first = load_or_create_token(&path).unwrap();
        assert!(first.created);
        assert_eq!(mode_of(&path), 0o600);
        let text = std::fs::read_to_string(&path).unwrap();
        let token = text.trim_end();
        assert_eq!(token.len(), 64);
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit()), "{token}");
        assert!(first.expected.matches(token));
        // No temporary file is left behind.
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");

        let second = load_or_create_token(&path).unwrap();
        assert!(!second.created);
        assert!(second.expected.matches(token));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn in_place_creation_is_0600_and_never_clobbers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("service.token");
        create_in_place(&path, GOOD).unwrap();
        assert_eq!(mode_of(&path), 0o600);
        assert!(load_or_create_token(&path).unwrap().expected.matches(GOOD));
        let e = create_in_place(&path, "other").unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{GOOD}\n"));
    }

    #[test]
    fn looser_modes_are_refused_with_the_mode_and_a_remedy() {
        let dir = tempfile::tempdir().unwrap();
        for mode in [0o644, 0o640, 0o604, 0o660] {
            let path = dir.path().join(format!("t{mode:o}"));
            write_mode(&path, GOOD, mode);
            let e = load_or_create_token(&path).err().expect("refused");
            assert!(e.contains(&format!("{mode:04o}")), "{e}");
            assert!(e.contains("chmod 600"), "{e}");
            assert!(!e.contains(GOOD), "token leaked: {e}");
            assert_eq!(mode_of(&path), mode, "never tightened");
        }
        // Owner-only read-only is fine.
        let path = dir.path().join("ro");
        write_mode(&path, GOOD, 0o400);
        assert!(load_or_create_token(&path).unwrap().expected.matches(GOOD));
    }

    #[test]
    fn symlinks_directories_and_malformed_files_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        write_mode(&real, GOOD, 0o600);
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let e = load_or_create_token(&link).err().unwrap();
        assert!(e.contains("symlink"), "{e}");

        let sub = dir.path().join("adir");
        std::fs::create_dir(&sub).unwrap();
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o700)).unwrap();
        let e = load_or_create_token(&sub).err().unwrap();
        assert!(e.contains("not a regular file"), "{e}");

        let secret_ish = "s3cr3t-but-too-short";
        for (name, contents) in [
            ("empty", String::new()),
            ("blank", "\n\n".to_string()),
            ("short", format!("{secret_ish}\n")),
            ("spaces", format!("{GOOD} {GOOD}\n")),
            ("long", "a".repeat(300)),
            ("huge", "a".repeat(5000)),
        ] {
            let path = dir.path().join(name);
            write_mode(&path, &contents, 0o600);
            let e = load_or_create_token(&path).err().expect(name);
            assert!(
                e.contains("malformed") || e.contains("larger than"),
                "{name}: {e}"
            );
            assert!(e.contains(&path.display().to_string()), "{name}: {e}");
            assert!(!e.contains(secret_ish) && !e.contains(GOOD), "{name}: {e}");
        }
        let path = dir.path().join("nonutf8");
        std::fs::write(&path, [0xffu8; 40]).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(load_or_create_token(&path)
            .err()
            .unwrap()
            .contains("malformed"));
    }

    #[test]
    fn trailing_newlines_are_trimmed_and_base64_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        for (name, contents) in [("lf", format!("{GOOD}\n")), ("crlf", format!("{GOOD}\r\n"))] {
            let path = dir.path().join(name);
            write_mode(&path, &contents, 0o600);
            let t = load_or_create_token(&path).unwrap();
            assert!(t.expected.matches(GOOD), "{name}");
            assert!(!t.expected.matches(&contents), "{name}");
        }
        let b64 = "q83vEjRWeJCrze8SNFZ4kKvN7xI0VniQq83vEjRWeJA=";
        let path = dir.path().join("b64");
        write_mode(&path, &format!("{b64}\n"), 0o600);
        assert!(load_or_create_token(&path).unwrap().expected.matches(b64));
    }

    #[test]
    fn client_read_checks_format_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t");
        write_mode(&path, &format!("{GOOD}\n"), 0o644);
        assert_eq!(read_token_for_client(&path).unwrap(), GOOD);
        let missing = dir.path().join("missing");
        let e = read_token_for_client(&missing).unwrap_err();
        assert!(e.contains(&missing.display().to_string()), "{e}");
        write_mode(&path, "short", 0o600);
        let e = read_token_for_client(&path).unwrap_err();
        assert!(e.contains("malformed") && !e.contains("short\""), "{e}");
    }

    #[test]
    fn endpoint_file_is_written_atomically_and_removed_only_while_ours() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("service.tcp.json");
        let token_file = dir.path().join("service.token");
        let addr: SocketAddr = "127.0.0.1:4321".parse().unwrap();
        let guard = EndpointFileGuard::write(&path, addr, &token_file).unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["transport"], "tcp");
        assert_eq!(v["address"], "127.0.0.1");
        assert_eq!(v["port"], 4321);
        assert_eq!(v["token_file"], token_file.to_string_lossy().as_ref());
        assert_eq!(v["pid"], std::process::id());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        drop(guard);
        assert!(!path.exists(), "removed on drop");

        // A file rewritten by another instance is left alone.
        let guard = EndpointFileGuard::write(&path, addr, &token_file).unwrap();
        std::fs::write(&path, r#"{"transport":"tcp","pid":1}"#).unwrap();
        drop(guard);
        assert!(path.exists(), "another instance's file must survive");
    }

    #[test]
    fn an_endpoint_file_is_live_only_while_its_pid_runs_and_its_port_answers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("service.tcp.json");
        let write = |pid: u64, addr: &str, port: u16| {
            let body = serde_json::json!({"transport":"tcp","address":addr,"port":port,"pid":pid});
            std::fs::write(&path, body.to_string()).unwrap();
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // The test runner's parent: alive, and not this process.
        let other = u64::from(std::os::unix::process::parent_id());

        assert_eq!(live_endpoint_owner(&path), None, "missing file");
        write(other, "127.0.0.1", port);
        assert_eq!(live_endpoint_owner(&path), Some(other as u32));
        write(u64::from(std::process::id()), "127.0.0.1", port);
        assert_eq!(
            live_endpoint_owner(&path),
            None,
            "our own pid is a stale file"
        );
        write(0, "127.0.0.1", port);
        assert_eq!(live_endpoint_owner(&path), None, "pid 0 is never probed");
        write(u64::from(u32::MAX), "127.0.0.1", port);
        assert_eq!(
            live_endpoint_owner(&path),
            None,
            "a pid past pid_t is never probed"
        );
        write(other, "192.0.2.1", port);
        assert_eq!(live_endpoint_owner(&path), None, "a non-loopback address");
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(live_endpoint_owner(&path), None, "a malformed file");

        // A live pid but nothing listening on the recorded port: a stale file.
        drop(listener);
        write(other, "127.0.0.1", port);
        assert_eq!(live_endpoint_owner(&path), None, "port no longer answers");
    }
}
