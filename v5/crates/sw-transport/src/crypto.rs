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
use std::sync::Mutex;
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
    #[error("replayed or stale packet sequence rejected")]
    ReplayedPacket,
}

/// 1024-packet sliding-window anti-replay filter (checked strictly AFTER AEAD authentication).
/// Wide enough to absorb multi-hundred-shard 4K IDR bursts traversing high-RTT/reordered tunnels
/// without ever falsely dropping legitimate delayed shards, while blocking all exact replays.
const REPLAY_WINDOW_WORDS: usize = 16;
const REPLAY_WINDOW_BITS: u32 = (REPLAY_WINDOW_WORDS * 64) as u32;

struct ReplayWindow {
    initialized: bool,
    max_seq: u32,
    /// Bit `back` (`0..1024`) represents `max_seq.wrapping_sub(back)`.
    words: [u64; REPLAY_WINDOW_WORDS],
}

impl ReplayWindow {
    const fn new() -> Self {
        Self {
            initialized: false,
            max_seq: 0,
            words: [0u64; REPLAY_WINDOW_WORDS],
        }
    }

    fn shift_left(&mut self, shift: u32) {
        if shift >= REPLAY_WINDOW_BITS {
            self.words = [0u64; REPLAY_WINDOW_WORDS];
            return;
        }
        let word_shift = (shift / 64) as usize;
        let bit_shift = shift % 64;
        if word_shift > 0 {
            for i in (word_shift..REPLAY_WINDOW_WORDS).rev() {
                self.words[i] = self.words[i - word_shift];
            }
            for w in self.words.iter_mut().take(word_shift) {
                *w = 0;
            }
        }
        if bit_shift > 0 {
            for i in (1..REPLAY_WINDOW_WORDS).rev() {
                self.words[i] =
                    (self.words[i] << bit_shift) | (self.words[i - 1] >> (64 - bit_shift));
            }
            self.words[0] <<= bit_shift;
        }
    }

    fn check_and_accept(&mut self, seq: u32) -> bool {
        if !self.initialized {
            self.initialized = true;
            self.max_seq = seq;
            self.words = [0u64; REPLAY_WINDOW_WORDS];
            self.words[0] = 1;
            return true;
        }
        let diff = seq.wrapping_sub(self.max_seq) as i32;
        if diff > 0 {
            self.shift_left(diff as u32);
            self.words[0] |= 1;
            self.max_seq = seq;
            true
        } else {
            let back = diff.unsigned_abs();
            if back >= REPLAY_WINDOW_BITS {
                return false;
            }
            let word_idx = (back / 64) as usize;
            let bit_mask = 1u64 << (back % 64);
            if (self.words[word_idx] & bit_mask) != 0 {
                return false;
            }
            self.words[word_idx] |= bit_mask;
            true
        }
    }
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
            replay: Mutex::new(ReplayWindow::new()),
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
    replay: Mutex<ReplayWindow>,
}

impl SessionCipher {
    /// Seals `(prefix, header, plaintext)` into caller-owned `out` with **zero extra heap allocations**:
    /// `[prefix][20-byte header][ciphertext][16-byte tag]`.
    pub fn seal_into(
        &self,
        prefix: &[u8],
        header: &WireHeader,
        plaintext: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<(), CryptoError> {
        out.clear();
        out.reserve(prefix.len() + WIRE_HEADER_LEN + plaintext.len() + AEAD_TAG_LEN);
        out.extend_from_slice(prefix);
        let hdr_start = out.len();
        header.encode(out);
        let body_start = out.len();
        out.extend_from_slice(plaintext);
        let kf = (u32::from(header.kind as u8) << 16) | u32::from(header.flags);
        let nonce = build_nonce(self.tx_dir, header.seq, kf);
        let (head, body) = out.split_at_mut(body_start);
        let aad = &head[hdr_start..body_start];
        let tag = self
            .tx
            .encrypt_in_place_detached(&nonce, aad, body)
            .map_err(|_| CryptoError::AuthFailed)?;
        out.extend_from_slice(tag.as_slice());
        Ok(())
    }

    /// Seals `(header, plaintext)` into `[20-byte header][ciphertext][16-byte tag]`.
    pub fn seal(&self, header: &WireHeader, plaintext: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let mut out = Vec::with_capacity(WIRE_HEADER_LEN + plaintext.len() + AEAD_TAG_LEN);
        self.seal_into(&[], header, plaintext, &mut out)?;
        Ok(out)
    }

    /// Authenticates, enforces anti-replay protection, and opens a sealed datagram into `(header, plaintext)`.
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
        if let Ok(mut win) = self.replay.lock() {
            if !win.check_and_accept(header.seq) {
                return Err(CryptoError::ReplayedPacket);
            }
        }
        Ok((header, body))
    }
}


/// 29-byte stateless PSK-authenticated direct-upgrade probe (`"SW5U"`).
/// Layout: `magic[4] | op[1] | nonce_le[8] | hmac_tag_16[16]` = 29 bytes.
pub(crate) const DIRECT_UPGRADE_MAGIC: [u8; 4] = *b"SW5U";
pub(crate) const DIRECT_UPGRADE_QUERY: u8 = 1;
pub(crate) const DIRECT_UPGRADE_REPLY: u8 = 2;
pub(crate) const DIRECT_UPGRADE_PKT_LEN: usize = 29;
pub(crate) const UPGRADE_PROBE_DOMAIN: &[u8] = b"SW5-UPG-PROBE-v1";
pub(crate) const UPGRADE_REPLY_DOMAIN: &[u8] = b"SW5-UPG-REPLY-v1";

pub(crate) fn compute_direct_probe_tag(domain: &[u8], nonce: u64, secret: &str) -> [u8; 16] {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return [0u8; 16];
    }
    let mut msg = Vec::with_capacity(domain.len() + 8);
    msg.extend_from_slice(domain);
    msg.extend_from_slice(&nonce.to_le_bytes());
    let full = sw_proto::auth::hmac_sha256(trimmed.as_bytes(), &msg);
    let mut out = [0u8; 16];
    out.copy_from_slice(&full[..16]);
    out
}

pub(crate) fn encode_direct_probe_query(nonce: u64, secret: &str) -> [u8; DIRECT_UPGRADE_PKT_LEN] {
    let mut buf = [0u8; DIRECT_UPGRADE_PKT_LEN];
    buf[0..4].copy_from_slice(&DIRECT_UPGRADE_MAGIC);
    buf[4] = DIRECT_UPGRADE_QUERY;
    buf[5..13].copy_from_slice(&nonce.to_le_bytes());
    let tag = compute_direct_probe_tag(UPGRADE_PROBE_DOMAIN, nonce, secret);
    buf[13..29].copy_from_slice(&tag);
    buf
}

pub(crate) fn encode_direct_probe_reply(nonce: u64, secret: &str) -> [u8; DIRECT_UPGRADE_PKT_LEN] {
    let mut buf = [0u8; DIRECT_UPGRADE_PKT_LEN];
    buf[0..4].copy_from_slice(&DIRECT_UPGRADE_MAGIC);
    buf[4] = DIRECT_UPGRADE_REPLY;
    buf[5..13].copy_from_slice(&nonce.to_le_bytes());
    let tag = compute_direct_probe_tag(UPGRADE_REPLY_DOMAIN, nonce, secret);
    buf[13..29].copy_from_slice(&tag);
    buf
}

#[inline(never)]
pub(crate) fn ct_eq_16(a: &[u8], b: &[u8; 16]) -> bool {
    if a.len() != 16 {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..16 {
        diff |= a[i] ^ b[i];
    }
    std::hint::black_box(diff) == 0
}

pub(crate) fn verify_direct_probe_query(raw: &[u8], secret: &str) -> Option<u64> {
    if raw.len() != DIRECT_UPGRADE_PKT_LEN
        || raw[0..4] != DIRECT_UPGRADE_MAGIC
        || raw[4] != DIRECT_UPGRADE_QUERY
    {
        return None;
    }
    let nonce = u64::from_le_bytes(raw[5..13].try_into().ok()?);
    let trimmed = secret.trim();
    if !trimmed.is_empty() {
        let expected = compute_direct_probe_tag(UPGRADE_PROBE_DOMAIN, nonce, trimmed);
        if !ct_eq_16(&raw[13..29], &expected) {
            return None;
        }
    }
    Some(nonce)
}

pub(crate) fn verify_direct_probe_reply(raw: &[u8], expected_nonce: u64, secret: &str) -> bool {
    if raw.len() != DIRECT_UPGRADE_PKT_LEN
        || raw[0..4] != DIRECT_UPGRADE_MAGIC
        || raw[4] != DIRECT_UPGRADE_REPLY
    {
        return false;
    }
    let Ok(nonce_bytes) = raw[5..13].try_into() else {
        return false;
    };
    if u64::from_le_bytes(nonce_bytes) != expected_nonce {
        return false;
    }
    let trimmed = secret.trim();
    if !trimmed.is_empty() {
        let expected = compute_direct_probe_tag(UPGRADE_REPLY_DOMAIN, expected_nonce, trimmed);
        if !ct_eq_16(&raw[13..29], &expected) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use sw_proto::{PacketKind, PROTOCOL_VERSION};

    #[test]
    fn x25519_aead_round_trips_and_rejects_tampering_and_replays() {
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

        // Exact replay of an authenticated packet must be rejected
        assert!(matches!(
            client_cipher.open(&sealed),
            Err(CryptoError::ReplayedPacket)
        ));

        // Slightly out-of-order prior packet within the 128-packet window must still be accepted
        let hdr_earlier = WireHeader { seq: 7, ..hdr };
        let sealed_earlier = host_cipher.seal(&hdr_earlier, b"ooo-ok").unwrap();
        let (dec_earlier, plain_earlier) = client_cipher.open(&sealed_earlier).unwrap();
        assert_eq!(dec_earlier.seq, 7);
        assert_eq!(plain_earlier, b"ooo-ok");

        // Flip 1 bit in header (AAD) -> must fail auth
        sealed[10] ^= 0x01;
        assert!(matches!(
            client_cipher.open(&sealed),
            Err(CryptoError::AuthFailed)
        ));
    }

    #[test]
    fn replay_window_accepts_large_4k_burst_reordering_up_to_1024_and_rejects_dups() {
        let host_kp = EphemeralKeypair::generate();
        let client_kp = EphemeralKeypair::generate();
        let c_nonce = [3u8; 16];
        let h_nonce = [4u8; 16];
        let host_cipher = host_kp.derive_cipher(Role::Host, client_kp.public, c_nonce, h_nonce);
        let client_cipher = client_kp.derive_cipher(Role::Client, host_kp.public, c_nonce, h_nonce);

        let seal_seq = |seq: u32| {
            let hdr = WireHeader {
                version: PROTOCOL_VERSION,
                kind: PacketKind::VideoShard,
                flags: 0,
                seq,
                timestamp_us: u64::from(seq) * 100,
            };
            host_cipher.seal(&hdr, b"shard").unwrap()
        };

        // 4K IDR burst reaches seq=260 while an earlier shard seq=50 arrives 210 packets late.
        let p260 = seal_seq(260);
        let p50 = seal_seq(50);
        assert!(client_cipher.open(&p260).is_ok());
        assert!(
            client_cipher.open(&p50).is_ok(),
            "delayed shard 210 packets behind head in 4K burst must be accepted"
        );
        // Exact duplicate of seq=50 must still be rejected as replay!
        assert!(matches!(
            client_cipher.open(&p50),
            Err(CryptoError::ReplayedPacket)
        ));
        // Packet >1024 behind head must be rejected as stale/replayed!
        let p1500 = seal_seq(1500);
        let p400 = seal_seq(400);
        assert!(client_cipher.open(&p1500).is_ok());
        assert!(matches!(
            client_cipher.open(&p400),
            Err(CryptoError::ReplayedPacket)
        ));
    }

    #[test]
    fn replay_window_handles_shift_boundaries_and_u32_wraparound() {
        let mut w = ReplayWindow::new();
        assert!(w.check_and_accept(0));
        assert!(!w.check_and_accept(0)); // shift == 0 dup
        assert!(w.check_and_accept(63)); // bit_shift == 63
        assert!(w.check_and_accept(127)); // word_shift == 1, bit_shift == 0
        assert!(w.check_and_accept(127 + 1023)); // exact 1023 edge: seq 127 still in window
        assert!(!w.check_and_accept(127)); // already seen
        assert!(w.check_and_accept(128)); // unseen at back == 1022
        assert!(!w.check_and_accept(126)); // back == 1024 -> rejected

        // Wraparound across u32::MAX -> 0 and extreme i32::MIN distance without overflow
        let mut wrap = ReplayWindow::new();
        assert!(wrap.check_and_accept(u32::MAX - 5));
        assert!(wrap.check_and_accept(10));
        assert!(wrap.check_and_accept(u32::MAX - 2));
        assert!(!wrap.check_and_accept(u32::MAX - 2));
        assert!(!wrap.check_and_accept(10u32.wrapping_add(0x8000_0000))); // diff == i32::MIN
    }
}
