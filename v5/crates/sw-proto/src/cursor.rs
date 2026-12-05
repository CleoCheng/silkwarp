//! Independent Zero-Latency Cursor Channel protocol.
#![allow(
    unknown_lints,
    clippy::chunks_exact_to_as_chunks,
    clippy::manual_is_multiple_of
)]
//!
//! Instead of baking the remote cursor into the video stream (which forces a
//! painful trade-off between network lag and double-cursor ghosting), SilkWarp v5
//! extracts the cursor bitmap & hotspot from DXGI Desktop Duplication separately,
//! deduplicates by 64-bit hash, RLE-compresses the BGRA bitmap to fit in one UDP
//! datagram, and renders it locally via native OS hardware `HCURSOR`.

use crate::ProtoError;
use std::collections::VecDeque;

pub const MAX_CURSOR_DIM: u16 = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawCursorFormat {
    /// DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME: height is 2x logical height
    /// (top half = 1-bpp AND mask, bottom half = 1-bpp XOR mask).
    Monochrome,
    /// DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR: 32-bit BGRA straight alpha.
    ColorBgra,
    /// DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR: alpha == 0x00 -> opaque color,
    /// alpha == 0xFF -> XOR mask pixel.
    MaskedColorBgra,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorShape {
    pub shape_id: u64,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    /// Straight 32-bit BGRA pixels (`width * height * 4` bytes).
    pub bgra: Vec<u8>,
}

/// Deterministic 64-bit FNV-1a hash used to deduplicate cursor shapes across
/// arrow / I-beam / resize / hand switches without resending bitmaps.
pub fn hash_cursor_shape(
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    bgra: &[u8],
) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= u64::from(b);
            *h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    mix(&mut hash, &width.to_le_bytes());
    mix(&mut hash, &height.to_le_bytes());
    mix(&mut hash, &hotspot_x.to_le_bytes());
    mix(&mut hash, &hotspot_y.to_le_bytes());
    mix(&mut hash, bgra);
    if hash == 0 {
        1
    } else {
        hash
    }
}

/// Converts any Windows DXGI `GetFramePointerShape` buffer into a normalized
/// straight 32-bit BGRA `CursorShape`.
pub fn normalize_dxgi_cursor(
    format: RawCursorFormat,
    width: u16,
    raw_height: u16,
    pitch: usize,
    hotspot_x: u16,
    hotspot_y: u16,
    raw: &[u8],
) -> Result<CursorShape, ProtoError> {
    if width == 0 || width > MAX_CURSOR_DIM {
        return Err(ProtoError::Corrupted("invalid cursor width"));
    }
    let w = usize::from(width);

    match format {
        RawCursorFormat::Monochrome => {
            if raw_height < 2 || raw_height % 2 != 0 {
                return Err(ProtoError::Corrupted("monochrome cursor height must be even"));
            }
            let logical_h = raw_height / 2;
            if logical_h == 0 || logical_h > MAX_CURSOR_DIM {
                return Err(ProtoError::Corrupted("invalid monochrome cursor height"));
            }
            let h = usize::from(logical_h);
            let min_row_bytes = w.div_ceil(8);
            if pitch < min_row_bytes || raw.len() < pitch * h * 2 {
                return Err(ProtoError::Corrupted("monochrome cursor buffer too short"));
            }
            let mut bgra = vec![0u8; w * h * 4];
            for y in 0..h {
                let and_row = &raw[y * pitch..(y + 1) * pitch];
                let xor_row = &raw[(y + h) * pitch..(y + h + 1) * pitch];
                for x in 0..w {
                    let mask = 0x80u8 >> (x & 7);
                    let and_bit = (and_row[x >> 3] & mask) != 0;
                    let xor_bit = (xor_row[x >> 3] & mask) != 0;
                    let dst = (y * w + x) * 4;
                    match (and_bit, xor_bit) {
                        // Transparent background
                        (true, false) => {
                            bgra[dst..dst + 4].copy_from_slice(&[0, 0, 0, 0]);
                        }
                        // Solid black pixel (e.g. cursor outline)
                        (false, false) => {
                            bgra[dst..dst + 4].copy_from_slice(&[0, 0, 0, 255]);
                        }
                        // Solid white pixel
                        (false, true) => {
                            bgra[dst..dst + 4].copy_from_slice(&[255, 255, 255, 255]);
                        }
                        // Inverted pixel (I-beam caret): render crisp high-contrast dark-outlined silver
                        (true, true) => {
                            bgra[dst..dst + 4].copy_from_slice(&[235, 235, 235, 255]);
                        }
                    }
                }
            }
            let hx = hotspot_x.min(width - 1);
            let hy = hotspot_y.min(logical_h - 1);
            let shape_id = hash_cursor_shape(width, logical_h, hx, hy, &bgra);
            Ok(CursorShape {
                shape_id,
                width,
                height: logical_h,
                hotspot_x: hx,
                hotspot_y: hy,
                bgra,
            })
        }
        RawCursorFormat::ColorBgra | RawCursorFormat::MaskedColorBgra => {
            if raw_height == 0 || raw_height > MAX_CURSOR_DIM {
                return Err(ProtoError::Corrupted("invalid color cursor height"));
            }
            let h = usize::from(raw_height);
            let row_bytes = w * 4;
            if pitch < row_bytes || raw.len() < pitch * h {
                return Err(ProtoError::Corrupted("color cursor buffer too short"));
            }
            let mut bgra = vec![0u8; w * h * 4];
            for y in 0..h {
                let src = &raw[y * pitch..y * pitch + row_bytes];
                let dst = &mut bgra[y * row_bytes..(y + 1) * row_bytes];
                dst.copy_from_slice(src);
                if format == RawCursorFormat::MaskedColorBgra {
                    for px in dst.chunks_exact_mut(4) {
                        if px[3] == 0 {
                            px[3] = 255;
                        } else if px[0] == 0 && px[1] == 0 && px[2] == 0 {
                            px[3] = 0;
                        } else {
                            px[3] = 255;
                        }
                    }
                }
            }
            let hx = hotspot_x.min(width - 1);
            let hy = hotspot_y.min(raw_height - 1);
            let shape_id = hash_cursor_shape(width, raw_height, hx, hy, &bgra);
            Ok(CursorShape {
                shape_id,
                width,
                height: raw_height,
                hotspot_x: hx,
                hotspot_y: hy,
                bgra,
            })
        }
    }
}

/// Lossless 32-bit pixel RLE compressor for cursor BGRA bitmaps.
///
/// Format: sequence of `(count: u8 [1..=255], B, G, R, A)` 5-byte runs.
/// Typical 32×32 Windows cursors compress from 4096 bytes down to ~220–450 bytes,
/// fitting cleanly inside a single unfragmented UDP packet.
pub fn compress_bgra_rle(bgra: &[u8]) -> Vec<u8> {
    if bgra.len() < 4 || bgra.len() % 4 != 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(bgra.len() / 4);
    let mut chunks = bgra.chunks_exact(4);
    if let Some(first) = chunks.next() {
        let mut cur = [first[0], first[1], first[2], first[3]];
        let mut count: u8 = 1;
        for px in chunks {
            if px == cur && count < u8::MAX {
                count += 1;
            } else {
                out.push(count);
                out.extend_from_slice(&cur);
                cur = [px[0], px[1], px[2], px[3]];
                count = 1;
            }
        }
        out.push(count);
        out.extend_from_slice(&cur);
    }
    out
}

pub fn decompress_bgra_rle(compressed: &[u8], expected_pixels: usize) -> Result<Vec<u8>, ProtoError> {
    if compressed.len() % 5 != 0 {
        return Err(ProtoError::Corrupted("invalid cursor RLE length"));
    }
    let expected_bytes = expected_pixels
        .checked_mul(4)
        .ok_or(ProtoError::Corrupted("cursor pixel overflow"))?;
    let mut out = Vec::with_capacity(expected_bytes);
    for run in compressed.chunks_exact(5) {
        let count = usize::from(run[0]);
        if count == 0 || out.len() + count * 4 > expected_bytes {
            return Err(ProtoError::Corrupted("cursor RLE bounds exceeded"));
        }
        let px = &run[1..5];
        for _ in 0..count {
            out.extend_from_slice(px);
        }
    }
    if out.len() != expected_bytes {
        return Err(ProtoError::Corrupted("cursor RLE pixel count mismatch"));
    }
    Ok(out)
}

impl CursorShape {
    pub fn encode(&self, out: &mut Vec<u8>) {
        let rle = compress_bgra_rle(&self.bgra);
        out.extend_from_slice(&self.shape_id.to_le_bytes());
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        out.extend_from_slice(&self.hotspot_x.to_le_bytes());
        out.extend_from_slice(&self.hotspot_y.to_le_bytes());
        out.extend_from_slice(&(rle.len() as u32).to_le_bytes());
        out.extend_from_slice(&rle);
    }

    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        if buf.len() < 20 {
            return Err(ProtoError::TooShort(buf.len()));
        }
        let shape_id = u64::from_le_bytes([
            buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
        ]);
        let width = u16::from_le_bytes([buf[8], buf[9]]);
        let height = u16::from_le_bytes([buf[10], buf[11]]);
        let hotspot_x = u16::from_le_bytes([buf[12], buf[13]]);
        let hotspot_y = u16::from_le_bytes([buf[14], buf[15]]);
        let rle_len = u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]) as usize;
        if width == 0 || height == 0 || width > MAX_CURSOR_DIM || height > MAX_CURSOR_DIM {
            return Err(ProtoError::Corrupted("cursor dimensions out of range"));
        }
        if buf.len() < 20 + rle_len {
            return Err(ProtoError::TooShort(buf.len()));
        }
        let bgra = decompress_bgra_rle(&buf[20..20 + rle_len], usize::from(width) * usize::from(height))?;
        Ok(Self {
            shape_id,
            width,
            height,
            hotspot_x: hotspot_x.min(width - 1),
            hotspot_y: hotspot_y.min(height - 1),
            bgra,
        })
    }
}

/// Ultra-compact 13-byte cursor state update (sent without bitmap when cached).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorState {
    pub shape_id: u64,
    pub x: i16,
    pub y: i16,
    pub visible: bool,
}

impl CursorState {
    pub const ENCODED_LEN: usize = 13;

    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.shape_id.to_le_bytes());
        out.extend_from_slice(&self.x.to_le_bytes());
        out.extend_from_slice(&self.y.to_le_bytes());
        out.push(u8::from(self.visible));
    }

    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        if buf.len() < Self::ENCODED_LEN {
            return Err(ProtoError::TooShort(buf.len()));
        }
        Ok(Self {
            shape_id: u64::from_le_bytes([
                buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
            ]),
            x: i16::from_le_bytes([buf[8], buf[9]]),
            y: i16::from_le_bytes([buf[10], buf[11]]),
            visible: buf[12] != 0,
        })
    }
}

/// Bounded LRU cursor shape cache shared by host (to skip resending bitmaps)
/// and client (to reuse already-created OS `HCURSOR` bitmaps).
#[derive(Debug)]
pub struct CursorShapeCache {
    capacity: usize,
    entries: VecDeque<CursorShape>,
}

impl CursorShapeCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(4),
            entries: VecDeque::with_capacity(capacity.max(4)),
        }
    }

    pub fn contains(&self, shape_id: u64) -> bool {
        self.entries.iter().any(|s| s.shape_id == shape_id)
    }

    pub fn get(&mut self, shape_id: u64) -> Option<&CursorShape> {
        let pos = self.entries.iter().position(|s| s.shape_id == shape_id)?;
        if pos + 1 != self.entries.len() {
            if let Some(item) = self.entries.remove(pos) {
                self.entries.push_back(item);
            }
        }
        self.entries.back()
    }

    /// Inserts or promotes a shape; returns `true` if this shape was newly seen.
    pub fn insert(&mut self, shape: CursorShape) -> bool {
        if let Some(pos) = self.entries.iter().position(|s| s.shape_id == shape.shape_id) {
            if let Some(existing) = self.entries.remove(pos) {
                self.entries.push_back(existing);
            }
            return false;
        }
        if self.entries.len() >= self.capacity {
            self.entries.pop_front();
        }
        self.entries.push_back(shape);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monochrome_cursor_converts_compresses_and_round_trips() {
        // 8x2 logical monochrome cursor (raw_height = 4):
        // Row 0: pixel 0 solid black (AND=0,XOR=0), pixel 1 solid white (AND=0,XOR=1), rest transparent (AND=1,XOR=0)
        // Row 1: pixel 0 inverted (AND=1,XOR=1), rest transparent (AND=1,XOR=0)
        let raw = [
            0b0011_1111, // AND row 0
            0b1111_1111, // AND row 1
            0b0100_0000, // XOR row 0
            0b1000_0000, // XOR row 1
        ];
        let shape = normalize_dxgi_cursor(RawCursorFormat::Monochrome, 8, 4, 1, 1, 0, &raw)
            .expect("monochrome conversion");
        assert_eq!(shape.width, 8);
        assert_eq!(shape.height, 2);
        assert_eq!(&shape.bgra[0..4], &[0, 0, 0, 255]); // black
        assert_eq!(&shape.bgra[4..8], &[255, 255, 255, 255]); // white
        assert_eq!(&shape.bgra[8..12], &[0, 0, 0, 0]); // transparent
        assert_eq!(shape.bgra[8 * 4 + 3], 255); // inverted caret visible

        let mut wire = Vec::new();
        shape.encode(&mut wire);
        assert!(wire.len() < shape.bgra.len(), "RLE should shrink sparse cursor");
        let decoded = CursorShape::decode(&wire).expect("decode cursor shape");
        assert_eq!(decoded, shape);
    }

    #[test]
    fn cursor_cache_deduplicates_and_evicts_oldest() {
        let mut cache = CursorShapeCache::new(4);
        for i in 1..=5u64 {
            let mut bgra = vec![0u8; 16];
            bgra[0] = i as u8;
            let shape = CursorShape {
                shape_id: i,
                width: 2,
                height: 2,
                hotspot_x: 0,
                hotspot_y: 0,
                bgra,
            };
            assert!(cache.insert(shape.clone()));
            assert!(!cache.insert(shape), "duplicate must report false");
        }
        assert!(!cache.contains(1), "oldest entry should be evicted");
        assert!(cache.contains(5));
    }
}
