//! X25519 ephemeral key exchange + ChaCha20-Poly1305 AEAD packet encryption.
//!
//! The 20-byte `WireHeader` is bound as AEAD Associated Data (AAD) and never
//! leaves the wire unauthenticated, while packet payloads (video shards, cursor
//! bitmaps, keyboard/mouse inputs, control messages) are fully encrypted.

use chacha20poly1305::{
    aead::{AeadInPlace, KeyInit},
    ChaCha20Poly1305, Nonce, Tag,
};
use rand_core::OsRng;
use sha2::{Digest, Sha256};
use sw_proto::{ProtoError, WireHeader, WIRE_HEADER_LEN};
use thiserror::Error;
use x25519_dalek::{PublicKey, StaticSecret};

pub const AEAD_TAG_LEN: usize = 16;

#[derive(Debug, Error)]
pub enum CryptoError {
    #[error("protocol error: {0}")]
    Proto(#[from] ProtoError),
    #[error("packet too short for AEAD tag")]
    TruncatedTag,
    #[error("AEAD authentication failed")]
    AuthFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Host,
    Client,
}

pub struct EphemeralKeypair {
    secret: StaticSecret,
    pub public: [u8; 32],
}

impl EphemeralKeypair {
    pub fn generate() -> Self {
        let secret = StaticSecret::random_from_rng(OsRng);
        let public = PublicKey::from(&secret).to_bytes();
        Self { secret, public }
    }

    pub fn derive_cipher(
        &self,
        role: Role,
        peer_public: [u8; 32],
        client_nonce: [u8; 16],
        host_nonce: [u8; 16],
    ) -> SessionCipher {
        let shared = self.secret.diffie_hellman(&PublicKey::from(peer_public));
        let h2c_key = derive_directional_key(shared.as_bytes(), &client_nonce, &host_nonce, b"sw5-h2c");
        let c2h_key = derive_directional_key(shared.as_bytes(), &client_nonce, &host_nonce, b"sw5-c2h");

        let (tx_key, rx_key, tx_dir, rx_dir) = match role {
            Role::Host => (h2c_key, c2h_key, 0x4832_4301u32, 0x4332_4802u32),
            Role::Client => (c2h_key, h2c_key, 0x4332_4802u32, 0x4832_4301u32),
        };

        SessionCipher {
            tx: ChaCha20Poly1305::new(&tx_key.into()),
            rx: ChaCha20Poly1305::new(&rx_key.into()),
            tx_dir,
            rx_dir,
        }
    }
}

fn derive_directional_key(
    shared_secret: &[u8; 32],
    client_nonce: &[u8; 16],
    host_nonce: &[u8; 16],
    label: &[u8],
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(label);
    hasher.update(shared_secret);
    hasher.update(client_nonce);
    hasher.update(host_nonce);
    hasher.finalize().into()
}

fn build_nonce(dir_tag: u32, seq: u32, kind_and_flags: u32) -> Nonce {
    let mut raw = [0u8; 12];
    raw[0..4].copy_from_slice(&dir_tag.to_le_bytes());
    raw[4..8].copy_from_slice(&seq.to_le_bytes());
    raw[8..12].copy_from_slice(&kind_and_flags.to_le_bytes());
    *Nonce::from_slice(&raw)
}

pub struct SessionCipher {
    tx: ChaCha20Poly1305,
    rx: ChaCha20Poly1305,
    tx_dir: u32,
    rx_dir: u32,
}

impl SessionCipher {
    /// Seals `(header, plaintext)` into `[20-byte header][ciphertext][16-byte tag]`.
    pub fn seal(&self, header: &WireHeader, plaintext: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let mut out = Vec::with_capacity(WIRE_HEADER_LEN + plaintext.len() + AEAD_TAG_LEN);
        header.encode(&mut out);
        let aad = &out[..WIRE_HEADER_LEN];
        let mut body = plaintext.to_vec();
        let kf = (u32::from(header.kind as u8) << 16) | u32::from(header.flags);
        let nonce = build_nonce(self.tx_dir, header.seq, kf);
        let tag = self
            .tx
            .encrypt_in_place_detached(&nonce, aad, &mut body)
            .map_err(|_| CryptoError::AuthFailed)?;
        out.extend_from_slice(&body);
        out.extend_from_slice(tag.as_slice());
        Ok(out)
    }

    /// Authenticates and opens a sealed datagram into `(header, plaintext)`.
    pub fn open(&self, datagram: &[u8]) -> Result<(WireHeader, Vec<u8>), CryptoError> {
        let (header, rest) = WireHeader::decode(datagram)?;
        if rest.len() < AEAD_TAG_LEN {
            return Err(CryptoError::TruncatedTag);
        }
        let aad = &datagram[..WIRE_HEADER_LEN];
        let split = rest.len() - AEAD_TAG_LEN;
        let mut body = rest[..split].to_vec();
        let tag = Tag::from_slice(&rest[split..]);
        let kf = (u32::from(header.kind as u8) << 16) | u32::from(header.flags);
        let nonce = build_nonce(self.rx_dir, header.seq, kf);
        self.rx
            .decrypt_in_place_detached(&nonce, aad, &mut body, tag)
            .map_err(|_| CryptoError::AuthFailed)?;
        Ok((header, body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sw_proto::{PacketKind, PROTOCOL_VERSION};

    #[test]
    fn x25519_aead_round_trips_and_rejects_tampering() {
        let host_kp = EphemeralKeypair::generate();
        let client_kp = EphemeralKeypair::generate();
        let c_nonce = [1u8; 16];
        let h_nonce = [2u8; 16];

        let host_cipher = host_kp.derive_cipher(Role::Host, client_kp.public, c_nonce, h_nonce);
        let client_cipher = client_kp.derive_cipher(Role::Client, host_kp.public, c_nonce, h_nonce);

        let hdr = WireHeader {
            version: PROTOCOL_VERSION,
            kind: PacketKind::CursorState,
            flags: 0,
            seq: 9,
            timestamp_us: 99_000,
        };
        let mut sealed = host_cipher.seal(&hdr, b"cursor-payload").unwrap();
        let (dec_hdr, plain) = client_cipher.open(&sealed).unwrap();
        assert_eq!(dec_hdr, hdr);
        assert_eq!(plain, b"cursor-payload");

        // Flip 1 bit in header (AAD) -> must fail auth
        sealed[10] ^= 0x01;
        assert!(matches!(client_cipher.open(&sealed), Err(CryptoError::AuthFailed)));
    }
}
