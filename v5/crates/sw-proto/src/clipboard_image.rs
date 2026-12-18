//! Fragmented, SHA-256-verified bidirectional clipboard image wire protocol (`PacketKind::ClipboardImage = 46`).
//!
//! Security & memory invariants:
//! - Hard 4 MiB PNG ceiling (`CLIPBOARD_IMAGE_MAX_BYTES`) and 1024-byte chunk payload (fits cleanly under 1280B MTU).
//! - Single active reassembly slot (`<= 4 MiB` worst-case memory), immune to multi-ID OOM floods.
//! - 15-second idle garbage collection (`gc_expired`), strict PNG magic check, and constant-time SHA-256 verification.

use crate::auth::ct_eq_32;
use crate::ProtoError;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Hard maximum size for a clipboard PNG image (4 MiB).
pub const CLIPBOARD_IMAGE_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Maximum raw PNG bytes carried per UDP chunk (safe under 1280B Mesh/VPN/Relay MTU).
pub const CLIPBOARD_IMAGE_CHUNK_PAYLOAD: usize = 1024;
/// Maximum chunks for a 4 MiB image (`4_194_304 / 1024 = 4096`).
pub const CLIPBOARD_IMAGE_MAX_CHUNKS: u16 = 4096;
/// In-flight reassembly idle expiration window.
pub const CLIPBOARD_IMAGE_REASSEMBLY_TIMEOUT: Duration = Duration::from_secs(15);
/// Standard 8-byte PNG signature.
pub const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
/// Chunk flag bit 0: indicates the 32-byte SHA-256 digest precedes the chunk payload.
pub const CLIPBOARD_IMAGE_FLAG_HAS_SHA256: u8 = 1 << 0;

const BASE_CHUNK_HEADER_LEN: usize = 19;
const COMPLETED_ID_HISTORY_CAP: usize = 8;

/// Single UDP fragment of a clipboard PNG image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardImageChunk {
    pub image_id: u32,
    pub total_len: u32,
    pub offset: u32,
    pub total_chunks: u16,
    pub chunk_idx: u16,
    pub flags: u8,
    pub sha256: Option<[u8; 32]>,
    pub payload: Vec<u8>,
}

impl ClipboardImageChunk {
    pub fn encode(&self, out: &mut Vec<u8>) {
        let mut flags = self.flags;
        if self.sha256.is_some() {
            flags |= CLIPBOARD_IMAGE_FLAG_HAS_SHA256;
        } else {
            flags &= !CLIPBOARD_IMAGE_FLAG_HAS_SHA256;
        }
        let plen = self.payload.len().min(CLIPBOARD_IMAGE_CHUNK_PAYLOAD) as u16;
        out.extend_from_slice(&self.image_id.to_le_bytes());
        out.extend_from_slice(&self.total_len.to_le_bytes());
        out.extend_from_slice(&self.offset.to_le_bytes());
        out.extend_from_slice(&self.total_chunks.to_le_bytes());
        out.extend_from_slice(&self.chunk_idx.to_le_bytes());
        out.push(flags);
        out.extend_from_slice(&plen.to_le_bytes());
        if let Some(sha) = &self.sha256 {
            out.extend_from_slice(sha);
        }
        out.extend_from_slice(&self.payload[..usize::from(plen)]);
    }

    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        if buf.len() < BASE_CHUNK_HEADER_LEN {
            return Err(ProtoError::TooShort(buf.len()));
        }
        let image_id = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let total_len = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let offset = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
        let total_chunks = u16::from_le_bytes([buf[12], buf[13]]);
        let chunk_idx = u16::from_le_bytes([buf[14], buf[15]]);
        let flags = buf[16];
        let payload_len = u16::from_le_bytes([buf[17], buf[18]]);

        let has_sha256 = (flags & CLIPBOARD_IMAGE_FLAG_HAS_SHA256) != 0;
        validate_chunk_meta(
            image_id,
            total_len,
            offset,
            total_chunks,
            chunk_idx,
            usize::from(payload_len),
            has_sha256,
        )?;

        let hdr_len = if has_sha256 {
            BASE_CHUNK_HEADER_LEN + 32
        } else {
            BASE_CHUNK_HEADER_LEN
        };
        let total_needed = hdr_len + usize::from(payload_len);
        if buf.len() < total_needed {
            return Err(ProtoError::TooShort(buf.len()));
        }

        let sha256 = if has_sha256 {
            let mut sha = [0u8; 32];
            sha.copy_from_slice(&buf[BASE_CHUNK_HEADER_LEN..hdr_len]);
            Some(sha)
        } else {
            None
        };
        let payload = buf[hdr_len..total_needed].to_vec();

        Ok(Self {
            image_id,
            total_len,
            offset,
            total_chunks,
            chunk_idx,
            flags,
            sha256,
            payload,
        })
    }
}

fn validate_chunk_meta(
    image_id: u32,
    total_len: u32,
    offset: u32,
    total_chunks: u16,
    chunk_idx: u16,
    payload_len: usize,
    has_sha256: bool,
) -> Result<(), ProtoError> {
    if image_id == 0 {
        return Err(ProtoError::Corrupted("clipboard image_id must be non-zero"));
    }
    if total_len == 0 || (total_len as usize) > CLIPBOARD_IMAGE_MAX_BYTES {
        return Err(ProtoError::Corrupted(
            "clipboard image total_len out of range",
        ));
    }
    let expected_chunks = total_len.div_ceil(CLIPBOARD_IMAGE_CHUNK_PAYLOAD as u32);
    if total_chunks == 0
        || total_chunks > CLIPBOARD_IMAGE_MAX_CHUNKS
        || u32::from(total_chunks) != expected_chunks
    {
        return Err(ProtoError::Corrupted(
            "invalid clipboard image total_chunks",
        ));
    }
    if chunk_idx >= total_chunks {
        return Err(ProtoError::Corrupted(
            "clipboard image chunk_idx out of bounds",
        ));
    }
    let expected_offset = u32::from(chunk_idx) * (CLIPBOARD_IMAGE_CHUNK_PAYLOAD as u32);
    if offset != expected_offset {
        return Err(ProtoError::Corrupted(
            "unaligned clipboard image chunk offset",
        ));
    }
    if chunk_idx == 0 && !has_sha256 {
        return Err(ProtoError::Corrupted(
            "first clipboard image chunk missing sha256",
        ));
    }
    let expected_len = if chunk_idx + 1 < total_chunks {
        CLIPBOARD_IMAGE_CHUNK_PAYLOAD
    } else {
        (total_len - offset) as usize
    };
    if payload_len == 0
        || payload_len > CLIPBOARD_IMAGE_CHUNK_PAYLOAD
        || payload_len != expected_len
        || offset
            .checked_add(payload_len as u32)
            .is_none_or(|end| end > total_len)
    {
        return Err(ProtoError::Corrupted(
            "invalid clipboard image chunk payload_len",
        ));
    }
    Ok(())
}

/// Splits a validated PNG buffer (`<= 4 MiB`) into MTU-safe `ClipboardImageChunk` fragments.
/// Only chunk `0` embeds the 32-byte SHA-256 digest to save 32 bytes per subsequent packet.
pub fn split_clipboard_image(
    image_id: u32,
    png_bytes: &[u8],
) -> Result<Vec<ClipboardImageChunk>, ProtoError> {
    if image_id == 0 {
        return Err(ProtoError::Corrupted("clipboard image_id must be non-zero"));
    }
    if png_bytes.len() < PNG_MAGIC.len() || png_bytes.len() > CLIPBOARD_IMAGE_MAX_BYTES {
        return Err(ProtoError::Corrupted(
            "clipboard image size exceeds 4 MiB limit or is empty",
        ));
    }
    if png_bytes[..PNG_MAGIC.len()] != PNG_MAGIC {
        return Err(ProtoError::Corrupted(
            "clipboard image payload does not start with PNG signature",
        ));
    }
    let sha256: [u8; 32] = Sha256::digest(png_bytes).into();
    let total_len = png_bytes.len() as u32;
    let total_chunks = total_len.div_ceil(CLIPBOARD_IMAGE_CHUNK_PAYLOAD as u32) as u16;
    let mut chunks = Vec::with_capacity(usize::from(total_chunks));
    for (idx, slice) in png_bytes.chunks(CLIPBOARD_IMAGE_CHUNK_PAYLOAD).enumerate() {
        let chunk_idx = idx as u16;
        let offset = (idx * CLIPBOARD_IMAGE_CHUNK_PAYLOAD) as u32;
        let is_first = chunk_idx == 0;
        chunks.push(ClipboardImageChunk {
            image_id,
            total_len,
            offset,
            total_chunks,
            chunk_idx,
            flags: if is_first {
                CLIPBOARD_IMAGE_FLAG_HAS_SHA256
            } else {
                0
            },
            sha256: if is_first { Some(sha256) } else { None },
            payload: slice.to_vec(),
        });
    }
    Ok(chunks)
}

/// Fully reassembled, SHA-256-verified clipboard PNG image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReassembledClipboardImage {
    pub image_id: u32,
    pub png_bytes: Vec<u8>,
    pub sha256: [u8; 32],
}

struct InFlightClipboardImage {
    image_id: u32,
    total_len: u32,
    total_chunks: u16,
    expected_sha256: Option<[u8; 32]>,
    buf: Vec<u8>,
    received: Vec<bool>,
    received_count: u16,
    last_chunk_at: Instant,
}

/// Single-slot OOM-proof reassembler for incoming `PacketKind::ClipboardImage` chunks.
pub struct ClipboardImageAssembler {
    active: Option<InFlightClipboardImage>,
    completed_ids: VecDeque<u32>,
}

impl Default for ClipboardImageAssembler {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardImageAssembler {
    pub fn new() -> Self {
        Self {
            active: None,
            completed_ids: VecDeque::with_capacity(COMPLETED_ID_HISTORY_CAP),
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    pub fn active_image_id(&self) -> Option<u32> {
        self.active.as_ref().map(|a| a.image_id)
    }

    /// Reclaims any unfinished reassembly buffer that has been idle for `>= 15s`.
    pub fn gc_expired(&mut self, now: Instant) {
        if self.active.as_ref().is_some_and(|a| {
            now.saturating_duration_since(a.last_chunk_at) >= CLIPBOARD_IMAGE_REASSEMBLY_TIMEOUT
        }) {
            self.active = None;
        }
    }

    pub fn push_chunk(
        &mut self,
        chunk: &ClipboardImageChunk,
    ) -> Result<Option<ReassembledClipboardImage>, ProtoError> {
        self.push_chunk_at(chunk, Instant::now())
    }

    pub fn push_chunk_at(
        &mut self,
        chunk: &ClipboardImageChunk,
        now: Instant,
    ) -> Result<Option<ReassembledClipboardImage>, ProtoError> {
        self.gc_expired(now);
        validate_chunk_meta(
            chunk.image_id,
            chunk.total_len,
            chunk.offset,
            chunk.total_chunks,
            chunk.chunk_idx,
            chunk.payload.len(),
            chunk.sha256.is_some(),
        )?;

        if self.completed_ids.contains(&chunk.image_id) {
            return Ok(None);
        }

        // Single-slot design: a newer `image_id` immediately releases any unfinished older buffer
        // so memory usage is strictly bounded to <= 4 MiB regardless of spoofed multi-ID floods.
        if self
            .active
            .as_ref()
            .is_some_and(|cur| cur.image_id != chunk.image_id)
        {
            self.active = None;
        }

        let cur = self.active.get_or_insert_with(|| InFlightClipboardImage {
            image_id: chunk.image_id,
            total_len: chunk.total_len,
            total_chunks: chunk.total_chunks,
            expected_sha256: None,
            buf: vec![0u8; chunk.total_len as usize],
            received: vec![false; usize::from(chunk.total_chunks)],
            received_count: 0,
            last_chunk_at: now,
        });

        // Reject inconsistent metadata within the same image_id without crashing.
        if cur.total_len != chunk.total_len || cur.total_chunks != chunk.total_chunks {
            return Ok(None);
        }
        if let Some(sha) = chunk.sha256 {
            if let Some(existing) = cur.expected_sha256 {
                if !ct_eq_32(&existing, &sha) {
                    return Ok(None);
                }
            } else {
                cur.expected_sha256 = Some(sha);
            }
        }

        cur.last_chunk_at = now;
        let idx = usize::from(chunk.chunk_idx);
        if !cur.received[idx] {
            let start = chunk.offset as usize;
            let end = start + chunk.payload.len();
            cur.buf[start..end].copy_from_slice(&chunk.payload);
            cur.received[idx] = true;
            cur.received_count = cur.received_count.saturating_add(1);
        }

        if cur.received_count < cur.total_chunks {
            return Ok(None);
        }

        let finished = self.active.take().unwrap();
        let Some(expected_sha) = finished.expected_sha256 else {
            return Err(ProtoError::Corrupted(
                "clipboard image completed without sha256",
            ));
        };
        if finished.buf.len() < PNG_MAGIC.len() || finished.buf[..PNG_MAGIC.len()] != PNG_MAGIC {
            return Err(ProtoError::Corrupted(
                "reassembled clipboard image is not a valid PNG",
            ));
        }
        let actual_sha: [u8; 32] = Sha256::digest(&finished.buf).into();
        if !ct_eq_32(&actual_sha, &expected_sha) {
            return Err(ProtoError::Corrupted(
                "clipboard image sha256 verification failed",
            ));
        }

        if self.completed_ids.len() >= COMPLETED_ID_HISTORY_CAP {
            self.completed_ids.pop_front();
        }
        self.completed_ids.push_back(finished.image_id);

        Ok(Some(ReassembledClipboardImage {
            image_id: finished.image_id,
            png_bytes: finished.buf,
            sha256: actual_sha,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_png(size: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(size.max(8));
        out.extend_from_slice(&PNG_MAGIC);
        for i in 8..size {
            out.push(((i * 31 + 17) & 0xFF) as u8);
        }
        out
    }

    #[test]
    fn t_clip_01_chunk_encode_decode_ooo_reassembly_and_security_guards() {
        // 1. Round-trip encode/decode + out-of-order reassembly (chunk 0 arrives LAST!)
        let png = synthetic_png(3500); // 4 chunks (1024, 1024, 1024, 428)
        let chunks = split_clipboard_image(42, &png).expect("split valid png");
        assert_eq!(chunks.len(), 4);
        assert!(chunks[0].sha256.is_some());
        assert_eq!(chunks[0].flags & CLIPBOARD_IMAGE_FLAG_HAS_SHA256, 1);
        for c in &chunks[1..] {
            assert!(c.sha256.is_none());
            assert_eq!(c.flags & CLIPBOARD_IMAGE_FLAG_HAS_SHA256, 0);
        }

        let mut asm = ClipboardImageAssembler::new();
        let t0 = Instant::now();
        let mut wire = Vec::new();
        // Push out of order: 3, 1, 2, duplicate 2, then 0
        for &idx in &[3usize, 1, 2, 2, 0] {
            wire.clear();
            chunks[idx].encode(&mut wire);
            let dec = ClipboardImageChunk::decode(&wire).expect("decode chunk");
            assert_eq!(dec, chunks[idx]);
            let res = asm.push_chunk_at(&dec, t0).expect("push chunk");
            if idx == 0 {
                let done = res.expect("final chunk completes image");
                assert_eq!(done.image_id, 42);
                assert_eq!(done.png_bytes, png);
                assert_eq!(done.sha256, chunks[0].sha256.unwrap());
            } else {
                assert!(res.is_none());
            }
        }
        assert!(!asm.is_active());

        // Late duplicate chunk of completed image_id=42 is silently ignored
        assert_eq!(asm.push_chunk_at(&chunks[0], t0).unwrap(), None);
        assert!(!asm.is_active());

        // 2. Reject > 4 MiB image
        let oversized = synthetic_png(CLIPBOARD_IMAGE_MAX_BYTES + 1);
        assert!(split_clipboard_image(43, &oversized).is_err());

        // 3. Reject non-PNG magic on split AND on reassembly
        let not_png = vec![0xFFu8; 1500];
        assert!(split_clipboard_image(44, &not_png).is_err());
        let bad_magic_sha: [u8; 32] = Sha256::digest(&not_png).into();
        let c0 = ClipboardImageChunk {
            image_id: 45,
            total_len: not_png.len() as u32,
            offset: 0,
            total_chunks: 2,
            chunk_idx: 0,
            flags: CLIPBOARD_IMAGE_FLAG_HAS_SHA256,
            sha256: Some(bad_magic_sha),
            payload: not_png[..1024].to_vec(),
        };
        let c1 = ClipboardImageChunk {
            image_id: 45,
            total_len: not_png.len() as u32,
            offset: 1024,
            total_chunks: 2,
            chunk_idx: 1,
            flags: 0,
            sha256: None,
            payload: not_png[1024..].to_vec(),
        };
        assert_eq!(asm.push_chunk_at(&c0, t0).unwrap(), None);
        assert!(asm.push_chunk_at(&c1, t0).is_err());
        assert!(!asm.is_active());

        // 4. Reject corrupted SHA-256 on reassembly
        let mut corrupt_chunks = split_clipboard_image(46, &png).unwrap();
        corrupt_chunks[2].payload[10] ^= 0xFF;
        for (i, c) in corrupt_chunks.iter().enumerate() {
            let res = asm.push_chunk_at(c, t0);
            if i + 1 == corrupt_chunks.len() {
                assert!(res.is_err(), "corrupted payload must fail SHA-256");
            } else {
                assert_eq!(res.unwrap(), None);
            }
        }
        assert!(!asm.is_active());

        // 5. 15s gc_expired releases incomplete buffer
        let partial = split_clipboard_image(47, &png).unwrap();
        assert_eq!(asm.push_chunk_at(&partial[0], t0).unwrap(), None);
        assert_eq!(asm.active_image_id(), Some(47));
        asm.gc_expired(t0 + Duration::from_secs(14));
        assert!(asm.is_active());
        asm.gc_expired(t0 + CLIPBOARD_IMAGE_REASSEMBLY_TIMEOUT);
        assert!(!asm.is_active());

        // 6. Single-slot OOM defense: new image_id immediately evicts unfinished old slot
        let img_a = split_clipboard_image(48, &png).unwrap();
        let img_b = split_clipboard_image(49, &synthetic_png(1200)).unwrap();
        assert_eq!(asm.push_chunk_at(&img_a[0], t0).unwrap(), None);
        assert_eq!(asm.active_image_id(), Some(48));
        assert_eq!(asm.push_chunk_at(&img_b[0], t0).unwrap(), None);
        assert_eq!(asm.active_image_id(), Some(49));
        let done_b = asm.push_chunk_at(&img_b[1], t0).unwrap().expect("img_b completes");
        assert_eq!(done_b.image_id, 49);
        assert!(!asm.is_active());
    }
}
