//! RFC 2104 HMAC-SHA256 & constant-time mutual handshake authentication primitives.
//!
//! Pure Rust built solely on `sha2` (zero extra dependencies) so direct LAN, P2P, and
//! relayed handshakes enforce identical pre-shared network secret authentication across
//! Windows, macOS, Linux, Android, and HarmonyOS NEXT.

use sha2::{Digest, Sha256};

/// Length of a handshake HMAC-SHA256 authentication tag in bytes.
pub const HANDSHAKE_AUTH_TAG_LEN: usize = 32;
/// 16-byte domain separator for Client -> Host `HandshakeHello` authentication tags.
pub const DOMAIN_SEP_HELLO: &[u8; 16] = b"SW5-HS-HELLO-v1\0";
/// 16-byte domain separator for Host -> Client `HandshakeAck` mutual-auth tags.
pub const DOMAIN_SEP_ACK: &[u8; 16] = b"SW5-HS-ACK-v1\0\0\0";

/// Standard RFC 2104 HMAC-SHA256 (block size B = 64 bytes).
///
/// Keys longer than 64 bytes are hashed with SHA-256 first; shorter keys are zero-padded to 64 bytes.
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let hashed = Sha256::digest(key);
        k_block[..32].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

/// Constant-time 32-byte equality check hardened against compiler short-circuiting.
#[inline(never)]
pub fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    std::hint::black_box(diff) == 0
}

/// Computes the Client -> Host (`HandshakeHello`) MAC:
/// `HMAC-SHA256(secret.trim().as_bytes(), DOMAIN_SEP_HELLO || client_pubkey(32) || client_nonce(16))`.
pub fn compute_handshake_hello_tag(
    secret: &str,
    client_pubkey: &[u8; 32],
    client_nonce: &[u8; 16],
) -> [u8; 32] {
    let mut msg = [0u8; 16 + 32 + 16];
    msg[0..16].copy_from_slice(DOMAIN_SEP_HELLO);
    msg[16..48].copy_from_slice(client_pubkey);
    msg[48..64].copy_from_slice(client_nonce);
    hmac_sha256(secret.trim().as_bytes(), &msg)
}

/// Verifies a Client -> Host (`HandshakeHello`) authentication tag.
///
/// - When `secret.trim().is_empty()`, returns `true` (open/loopback compatibility mode).
/// - When `!secret.trim().is_empty()`, `tag` MUST be `Some` and match in constant time.
pub fn verify_handshake_hello_tag(
    secret: &str,
    client_pubkey: &[u8; 32],
    client_nonce: &[u8; 16],
    tag: Option<&[u8; 32]>,
) -> bool {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return true;
    }
    let Some(provided) = tag else {
        return false;
    };
    let expected = compute_handshake_hello_tag(trimmed, client_pubkey, client_nonce);
    ct_eq_32(&expected, provided)
}

/// Computes the Host -> Client (`HandshakeAck`) mutual-auth MAC (binding `client_nonce` against replay & MITM):
/// `HMAC-SHA256(secret.trim().as_bytes(), DOMAIN_SEP_ACK || host_pubkey(32) || host_nonce(16) || client_nonce(16))`.
pub fn compute_handshake_ack_tag(
    secret: &str,
    host_pubkey: &[u8; 32],
    host_nonce: &[u8; 16],
    client_nonce: &[u8; 16],
) -> [u8; 32] {
    let mut msg = [0u8; 16 + 32 + 16 + 16];
    msg[0..16].copy_from_slice(DOMAIN_SEP_ACK);
    msg[16..48].copy_from_slice(host_pubkey);
    msg[48..64].copy_from_slice(host_nonce);
    msg[64..80].copy_from_slice(client_nonce);
    hmac_sha256(secret.trim().as_bytes(), &msg)
}

/// Verifies a Host -> Client (`HandshakeAck`) mutual-auth tag.
///
/// - When `secret.trim().is_empty()`, returns `true` (open/loopback compatibility mode).
/// - When `!secret.trim().is_empty()`, `tag` MUST be `Some` and match in constant time.
pub fn verify_handshake_ack_tag(
    secret: &str,
    host_pubkey: &[u8; 32],
    host_nonce: &[u8; 16],
    client_nonce: &[u8; 16],
    tag: Option<&[u8; 32]>,
) -> bool {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return true;
    }
    let Some(provided) = tag else {
        return false;
    };
    let expected = compute_handshake_ack_tag(trimmed, host_pubkey, host_nonce, client_nonce);
    ct_eq_32(&expected, provided)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_to_32(hex: &str) -> [u8; 32] {
        assert_eq!(hex.len(), 64);
        let mut out = [0u8; 32];
        for i in 0..32 {
            out[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
        }
        out
    }

    #[test]
    fn t_auth_01_rfc4231_hmac_sha256_test_vectors() {
        // Test Case 1: 20-byte key 0x0b, data = "Hi There"
        assert_eq!(
            hmac_sha256(&[0x0bu8; 20], b"Hi There"),
            hex_to_32("b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7")
        );

        // Test Case 2: key = "Jefe", data = "what do ya want for nothing?"
        assert_eq!(
            hmac_sha256(b"Jefe", b"what do ya want for nothing?"),
            hex_to_32("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843")
        );

        // Test Case 3: 20-byte key 0xaa, 50-byte data 0xdd
        assert_eq!(
            hmac_sha256(&[0xaau8; 20], &[0xddu8; 50]),
            hex_to_32("773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe")
        );

        // Test Case 6: 131-byte key 0xaa (>64B block size -> hashed first!)
        assert_eq!(
            hmac_sha256(
                &[0xaau8; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            ),
            hex_to_32("60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54")
        );
    }

    #[test]
    fn t_auth_02_ct_eq_domain_separation_and_replay_binding() {
        let base = [0x5Au8; 32];
        assert!(ct_eq_32(&base, &base));
        for byte_idx in 0..32 {
            let mut mutated = base;
            mutated[byte_idx] ^= 0x01;
            assert!(!ct_eq_32(&base, &mutated), "flip at byte {byte_idx} must differ");
        }

        let pk = [0x11u8; 32];
        let nonce_c = [0x22u8; 16];
        let nonce_h = [0x33u8; 16];
        let secret = "  silkwarp-psk-test-vector  ";

        let hello_tag = compute_handshake_hello_tag(secret, &pk, &nonce_c);
        let ack_tag = compute_handshake_ack_tag(secret, &pk, &nonce_h, &nonce_c);

        // Exact match (with trimmed secret equivalence)
        assert!(verify_handshake_hello_tag(
            "silkwarp-psk-test-vector",
            &pk,
            &nonce_c,
            Some(&hello_tag)
        ));
        assert!(verify_handshake_ack_tag(
            "silkwarp-psk-test-vector",
            &pk,
            &nonce_h,
            &nonce_c,
            Some(&ack_tag)
        ));

        // Domain separation: Hello tag cannot be reflected as Ack tag even with identical pubkey/nonce
        let ack_same_nonce = compute_handshake_ack_tag(secret, &pk, &nonce_c, &nonce_c);
        assert_ne!(hello_tag, ack_same_nonce);
        assert!(!verify_handshake_ack_tag(
            secret,
            &pk,
            &nonce_c,
            &nonce_c,
            Some(&hello_tag)
        ));

        // Anti-replay binding: changing client_nonce invalidates Ack tag
        let mut alt_client_nonce = nonce_c;
        alt_client_nonce[0] ^= 0x80;
        assert!(!verify_handshake_ack_tag(
            secret,
            &pk,
            &nonce_h,
            &alt_client_nonce,
            Some(&ack_tag)
        ));

        // Non-empty secret rejects missing tag or wrong secret
        assert!(!verify_handshake_hello_tag(secret, &pk, &nonce_c, None));
        assert!(!verify_handshake_ack_tag(secret, &pk, &nonce_h, &nonce_c, None));
        assert!(!verify_handshake_hello_tag(
            "wrong-secret",
            &pk,
            &nonce_c,
            Some(&hello_tag)
        ));
        assert!(!verify_handshake_ack_tag(
            "wrong-secret",
            &pk,
            &nonce_h,
            &nonce_c,
            Some(&ack_tag)
        ));

        // Open/loopback mode (empty or whitespace secret) allows both None and Some
        assert!(verify_handshake_hello_tag("", &pk, &nonce_c, None));
        assert!(verify_handshake_hello_tag("   ", &pk, &nonce_c, Some(&[0u8; 32])));
        assert!(verify_handshake_ack_tag("", &pk, &nonce_h, &nonce_c, None));
        assert!(verify_handshake_ack_tag(
            "  ",
            &pk,
            &nonce_h,
            &nonce_c,
            Some(&[0xFFu8; 32])
        ));
    }
}
