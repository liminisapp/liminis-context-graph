//! The loopback TCP listener's mutual challenge-response handshake (issue #1042, ADR-1042).
//!
//! The token never crosses the connection. Each side proves it holds the token with an
//! HMAC-SHA256 over the daemon's TCP port and both connection nonces:
//!
//! 1. **Greeting.** On accept the server sends `auth_challenge` with a fresh 32-byte
//!    `server_nonce`.
//! 2. **Client proof.** The client answers with `auth`, carrying its own fresh 32-byte
//!    `client_nonce` and
//!    `proof = HMAC-SHA256(token, "lcg-tcp-client" || port || server_nonce || client_nonce)`.
//! 3. **Server proof.** The server checks the proof in constant time. On success it replies with
//!    `server_proof = HMAC-SHA256(token, "lcg-tcp-server" || port || client_nonce || server_nonce)`.
//! 4. **Client check.** Before sending any request, the client checks `server_proof` in constant
//!    time.
//!
//! `port` is the TCP port as 2 bytes, big-endian. **The client uses the port it dialled** (the
//! one in the endpoint file); **the server uses its own bound local port**, never the peer's. So
//! a relay that listens on port A and passes the handshake through to the daemon on port B fails
//! both checks: the daemon rejects a client proof made for A, and the client rejects a server
//! proof made for B. Without the port, such a relay (say, on the port of a stale endpoint file
//! after the daemon restarted elsewhere) could sit in the middle of an authenticated session.
//!
//! The labels, the port and both nonces have fixed lengths and the two labels differ, so the
//! concatenation is unambiguous and neither side's proof can be reflected back as the other's. A
//! fresh server nonce per connection means a client proof captured from one connection is
//! useless on the next.
//!
//! Nonces and proofs travel as lower-case hex. The HMAC key is the token's UTF-8 bytes, exactly
//! as read from the token file, minus trailing whitespace.
//!
//! This module only computes and checks proofs. Random nonces come from the Unix-only callers
//! (`tcp::random_nonce`), so the module compiles unchanged on Windows, where nothing calls it.

use sha2::{Digest, Sha256};

/// The method of the server's greeting, a JSON-RPC notification sent first on every TCP
/// connection.
pub const CHALLENGE_METHOD: &str = "auth_challenge";

/// The length of each nonce, in bytes (64 hex characters on the wire).
pub const NONCE_LEN: usize = 32;

/// The domain-separation label for the client's proof.
pub const CLIENT_LABEL: &[u8] = b"lcg-tcp-client";
/// The domain-separation label for the server's proof.
pub const SERVER_LABEL: &[u8] = b"lcg-tcp-server";

pub type Nonce = [u8; NONCE_LEN];
pub type Proof = [u8; 32];

const BLOCK: usize = 64;

/// HMAC-SHA256 (RFC 2104) over the concatenation of `parts`.
pub fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> Proof {
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(k.map(|b| b ^ 0x36));
    for p in parts {
        inner.update(p);
    }
    let mut outer = Sha256::new();
    outer.update(k.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

/// The client's proof: `HMAC(token, CLIENT_LABEL || port_be16 || server_nonce || client_nonce)`.
///
/// `port` is the daemon's TCP port: the one the client dialled, or the server's own bound port.
pub fn client_proof(token: &[u8], port: u16, server_nonce: &Nonce, client_nonce: &Nonce) -> Proof {
    hmac_sha256(
        token,
        &[
            CLIENT_LABEL,
            &port.to_be_bytes(),
            server_nonce,
            client_nonce,
        ],
    )
}

/// The server's proof: `HMAC(token, SERVER_LABEL || port_be16 || client_nonce || server_nonce)`.
///
/// `port` is the daemon's TCP port, as for [`client_proof`].
pub fn server_proof(token: &[u8], port: u16, client_nonce: &Nonce, server_nonce: &Nonce) -> Proof {
    hmac_sha256(
        token,
        &[
            SERVER_LABEL,
            &port.to_be_bytes(),
            client_nonce,
            server_nonce,
        ],
    )
}

/// Constant-time equality of two 32-byte values: no early exit.
pub fn ct_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let diff = a
        .iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y));
    std::hint::black_box(diff) == 0
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Parses exactly 64 hex characters (either case) into 32 bytes.
pub fn from_hex_32(s: &str) -> Option<[u8; 32]> {
    let s = s.as_bytes();
    if s.len() != 64 {
        return None;
    }
    let nibble = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    let mut out = [0u8; 32];
    let (pairs, _) = s.as_chunks::<2>();
    for (o, &[hi, lo]) in out.iter_mut().zip(pairs) {
        *o = (nibble(hi)? << 4) | nibble(lo)?;
    }
    Some(out)
}

/// The server's greeting line (without the trailing newline).
pub fn challenge(server_nonce: &Nonce) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": CHALLENGE_METHOD,
        "params": {"server_nonce": to_hex(server_nonce)},
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_matches_rfc_4231_test_vectors() {
        // Test case 1: a 20-byte key.
        assert_eq!(
            to_hex(&hmac_sha256(&[0x0b; 20], &[b"Hi There"])),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        // Test case 2: a short key, and the message split across parts.
        assert_eq!(
            to_hex(&hmac_sha256(
                b"Jefe",
                &[b"what do ya want ", b"for nothing?"]
            )),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // Test case 6: a key longer than the block size is hashed first.
        assert_eq!(
            to_hex(&hmac_sha256(
                &[0xaa; 131],
                &[b"Test Using Larger Than Block-Size Key - Hash Key First"]
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn the_two_proofs_differ_and_bind_both_nonces() {
        let (t, a, b) = (b"token-token-token-token-token-token", [1u8; 32], [2u8; 32]);
        let c = client_proof(t, P, &a, &b);
        assert_ne!(
            c,
            server_proof(t, P, &b, &a),
            "labels separate the directions"
        );
        assert_ne!(c, client_proof(t, P, &b, &a), "nonce order matters");
        assert_ne!(c, client_proof(t, P, &a, &[3u8; 32]));
        assert_ne!(
            c,
            client_proof(b"other-token-other-token-other-tok", P, &a, &b)
        );
        assert!(ct_eq(&c, &client_proof(t, P, &a, &b)));
    }

    const P: u16 = 44100;

    /// A relay listening on one port and dialling the daemon on another fails both checks.
    #[test]
    fn a_proof_for_one_port_is_rejected_for_another_in_both_directions() {
        let (t, sn, cn) = (b"token-token-token-token-token-token", [1u8; 32], [2u8; 32]);
        let (relay, daemon) = (44100u16, 44101u16);
        // Client -> server: the client proves for the port it dialled (the relay's); the daemon
        // checks against its own bound port.
        let sent = client_proof(t, relay, &sn, &cn);
        assert!(!ct_eq(&sent, &client_proof(t, daemon, &sn, &cn)));
        assert!(ct_eq(&sent, &client_proof(t, relay, &sn, &cn)));
        // Server -> client: the daemon proves for its own port; the client checks against the
        // port it dialled.
        let returned = server_proof(t, daemon, &cn, &sn);
        assert!(!ct_eq(&returned, &server_proof(t, relay, &cn, &sn)));
        assert!(ct_eq(&returned, &server_proof(t, daemon, &cn, &sn)));
        // The port is 2 bytes, big-endian, right after the label.
        assert_ne!(
            client_proof(t, 0x1234, &sn, &cn),
            client_proof(t, 0x3412, &sn, &cn)
        );
        assert_eq!(
            client_proof(t, 0x1234, &sn, &cn),
            hmac_sha256(t, &[CLIENT_LABEL, &[0x12, 0x34], &sn, &cn])
        );
        assert_eq!(
            server_proof(t, 0x1234, &cn, &sn),
            hmac_sha256(t, &[SERVER_LABEL, &[0x12, 0x34], &cn, &sn])
        );
    }

    #[test]
    fn hex_round_trips_and_rejects_bad_input() {
        let n = [0xabu8; 32];
        assert_eq!(from_hex_32(&to_hex(&n)), Some(n));
        assert_eq!(from_hex_32(&to_hex(&n).to_uppercase()), Some(n));
        assert_eq!(from_hex_32(""), None);
        assert_eq!(from_hex_32(&"a".repeat(63)), None);
        assert_eq!(from_hex_32(&"a".repeat(66)), None);
        assert_eq!(from_hex_32(&"g".repeat(64)), None);
    }
}
