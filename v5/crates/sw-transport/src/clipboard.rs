//! Loop-free bidirectional UTF-8 text & PNG image clipboard synchronization helper.
//!
//! On Windows:
//! - Uses lightweight `GetClipboardSequenceNumber()` polling (~50ns, zero clipboard lock!)
//!   to detect local `Ctrl+C` / screenshot updates.
//! - Converts `CF_UNICODETEXT` <-> UTF-8 and `"PNG"` / `CF_DIBV5` / `CF_DIB` <-> PNG (`<= 4 MiB`).
//! - Never holds the Windows clipboard lock (`OpenClipboard`) during PNG encoding or decoding.
//! - Uses RAII guards (`ClipboardGuard`, `GlobalLockGuard`, `OwnedGlobalMem`) to guarantee 0 handle leaks.
//! - Tracks content hashes (FNV-1a for text, SHA-256 for PNG images) so remote updates NEVER echo back.

use crate::RouteMode;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::io::Cursor;
use std::path::PathBuf;
use std::time::Instant;
use sw_proto::auth::ct_eq_32;
use sw_proto::clipboard_image::{
    split_clipboard_image, ClipboardImageChunk, CLIPBOARD_IMAGE_CHUNK_PAYLOAD,
    CLIPBOARD_IMAGE_MAX_BYTES, PNG_MAGIC,
};
use sw_proto::ClipboardTextPacket;

const MAX_IMAGE_DIM: u32 = 8_192;
const MAX_IMAGE_PIXELS: u64 = 16_777_216; // 16 MP (64 MiB RGBA) safety ceiling against allocation bombs
const MAX_DECODE_MEM_BYTES: usize = 64 * 1024 * 1024;
const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;

/// Fast non-cryptographic 64-bit FNV-1a hash for clipboard text deduplication.
pub fn hash_clipboard_text(text: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in text.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Unified clipboard change payload emitted by `ClipboardSync::poll_local_payload`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardPayload {
    Text(ClipboardTextPacket),
    Image {
        image_id: u32,
        png_bytes: Vec<u8>,
        sha256: [u8; 32],
    },
}

/// Non-blocking route- & congestion-aware token-bucket outbound queue for `PacketKind::ClipboardImage` chunks.
///
/// Matches the v5.0.0-beta.24 architecture contract:
/// - `RouteMode::DirectLan` (healthy): 4.0 MB/s, max 16 chunks/tick (~0.38s for a 1.5 MiB screenshot).
/// - `PublicP2P` / `PublicRelay` (healthy): 1.2 MB/s, max 6 chunks/tick.
/// - Video congested: 400 KB/s, max 2 chunks/tick (yields bandwidth to video & 0ms mouse/keyboard input).
/// - Max burst bucket: 16 KiB.
pub struct ClipboardImageTxQueue {
    queue: VecDeque<ClipboardImageChunk>,
    tokens_bytes: f64,
    last_refill_at: Option<Instant>,
}

impl Default for ClipboardImageTxQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardImageTxQueue {
    pub const MAX_BURST_BYTES: f64 = 16.0 * 1024.0;
    pub const LAN_RATE_BPS: f64 = 4.0 * 1024.0 * 1024.0;
    pub const WAN_RATE_BPS: f64 = 1.2 * 1024.0 * 1024.0;
    pub const CONGESTED_RATE_BPS: f64 = 400.0 * 1024.0;

    pub fn new() -> Self {
        Self {
            queue: VecDeque::new(),
            tokens_bytes: Self::MAX_BURST_BYTES,
            last_refill_at: None,
        }
    }

    /// Replaces any pending older image with the newly captured PNG image's chunks.
    pub fn enqueue(&mut self, image_id: u32, png_bytes: &[u8]) -> usize {
        self.queue.clear();
        self.tokens_bytes = Self::MAX_BURST_BYTES;
        self.last_refill_at = None;
        match split_clipboard_image(image_id, png_bytes) {
            Ok(chunks) => {
                let n = chunks.len();
                self.queue.extend(chunks);
                n
            }
            Err(_) => 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub fn pending_chunks(&self) -> usize {
        self.queue.len()
    }

    pub fn clear(&mut self) {
        self.queue.clear();
        self.tokens_bytes = Self::MAX_BURST_BYTES;
        self.last_refill_at = None;
    }

    /// Pops the next paced batch of chunks governed by `route_mode` and `video_congested`.
    pub fn drain_paced_for_route(
        &mut self,
        now: Instant,
        route_mode: RouteMode,
        video_congested: bool,
    ) -> Vec<ClipboardImageChunk> {
        if self.queue.is_empty() {
            return Vec::new();
        }
        let (rate_bps, max_chunks_per_tick): (f64, usize) = if video_congested {
            (Self::CONGESTED_RATE_BPS, 2)
        } else {
            match route_mode {
                RouteMode::DirectLan => (Self::LAN_RATE_BPS, 16),
                RouteMode::PublicP2P | RouteMode::PublicRelay => (Self::WAN_RATE_BPS, 6),
            }
        };

        if let Some(prev) = self.last_refill_at {
            let dt = now.saturating_duration_since(prev).as_secs_f64();
            self.tokens_bytes = (self.tokens_bytes + dt * rate_bps).min(Self::MAX_BURST_BYTES);
        } else {
            // Seed initial burst up to one tick's budget so first batch launches immediately.
            let initial = (max_chunks_per_tick * CLIPBOARD_IMAGE_CHUNK_PAYLOAD) as f64;
            self.tokens_bytes = self.tokens_bytes.min(initial);
        }
        self.last_refill_at = Some(now);

        let mut batch = Vec::with_capacity(self.queue.len().min(max_chunks_per_tick));
        while batch.len() < max_chunks_per_tick {
            let Some(front) = self.queue.front() else {
                break;
            };
            let cost = (front.payload.len() + 64) as f64;
            if self.tokens_bytes < cost {
                break;
            }
            self.tokens_bytes -= cost;
            if let Some(c) = self.queue.pop_front() {
                batch.push(c);
            }
        }
        batch
    }

    /// Convenience wrapper defaulting to conservative WAN pacing.
    pub fn drain_paced(&mut self, now: Instant) -> Vec<ClipboardImageChunk> {
        self.drain_paced_for_route(now, RouteMode::PublicP2P, false)
    }
}

/// Stateful, loop-free text + image clipboard synchronizer shared by both `sw-host` and `sw-client`.
pub struct ClipboardSync {
    last_seq: u32,
    last_hash: u64,
    last_image_sha256: Option<[u8; 32]>,
    tx_seq: u32,
    next_image_id: u32,
}

impl Default for ClipboardSync {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardSync {
    pub fn new() -> Self {
        let initial_seq = platform::clipboard_seq_number();
        let initial_hash = platform::read_clipboard_utf8()
            .map(|s| hash_clipboard_text(&s))
            .unwrap_or(0);
        Self {
            last_seq: initial_seq,
            last_hash: initial_hash,
            last_image_sha256: None,
            tx_seq: 1,
            next_image_id: 1,
        }
    }

    fn alloc_image_id(&mut self) -> u32 {
        let id = self.next_image_id;
        let next = self.next_image_id.wrapping_add(1);
        self.next_image_id = if next == 0 { 1 } else { next };
        id
    }

    /// Checks whether the local OS clipboard changed since the last poll/apply (text-only legacy API).
    /// Returns `Some(ClipboardTextPacket)` only for genuine new local text (bounded to 48 KiB).
    pub fn poll_local_change(&mut self) -> Option<ClipboardTextPacket> {
        let seq = platform::clipboard_seq_number();
        if seq == self.last_seq {
            return None;
        }
        self.last_seq = seq;
        let text = platform::read_clipboard_utf8()?;
        if text.is_empty() {
            return None;
        }
        let truncated = truncate_utf8_bytes(&text, ClipboardTextPacket::MAX_BYTES);
        let h = hash_clipboard_text(truncated);
        if h == self.last_hash {
            return None;
        }
        self.last_hash = h;
        self.last_image_sha256 = None;
        let pkt = ClipboardTextPacket {
            seq: self.tx_seq,
            text: truncated.to_string(),
        };
        self.tx_seq = self.tx_seq.wrapping_add(1);
        Some(pkt)
    }

    /// Unified local clipboard change detector supporting UTF-8 text and PNG images (`<= 4 MiB`).
    ///
    /// Priority:
    /// 1. `CF_HDROP` files present -> returns `None` (handled by explicit file transfer channel).
    /// 2. Non-empty UTF-8 text (`CF_UNICODETEXT`) -> returns `ClipboardPayload::Text`.
    /// 3. Image (`"PNG"` / `CF_DIBV5` / `CF_DIB`) -> returns `ClipboardPayload::Image`.
    pub fn poll_local_payload(&mut self) -> Option<ClipboardPayload> {
        let seq = platform::clipboard_seq_number();
        if seq == self.last_seq {
            return None;
        }
        self.last_seq = seq;

        if platform::has_clipboard_files() {
            return None;
        }

        if let Some(text) = platform::read_clipboard_utf8() {
            if !text.is_empty() {
                let truncated = truncate_utf8_bytes(&text, ClipboardTextPacket::MAX_BYTES);
                let h = hash_clipboard_text(truncated);
                if h == self.last_hash {
                    return None;
                }
                self.last_hash = h;
                self.last_image_sha256 = None;
                let pkt = ClipboardTextPacket {
                    seq: self.tx_seq,
                    text: truncated.to_string(),
                };
                self.tx_seq = self.tx_seq.wrapping_add(1);
                return Some(ClipboardPayload::Text(pkt));
            }
        }

        let png_bytes = platform::read_clipboard_image_png()?;
        if png_bytes.len() < PNG_MAGIC.len()
            || png_bytes.len() > CLIPBOARD_IMAGE_MAX_BYTES
            || png_bytes[..PNG_MAGIC.len()] != PNG_MAGIC
        {
            return None;
        }
        let sha256: [u8; 32] = Sha256::digest(&png_bytes).into();
        if self
            .last_image_sha256
            .is_some_and(|prev| ct_eq_32(&prev, &sha256))
        {
            return None;
        }
        self.last_image_sha256 = Some(sha256);
        self.last_hash = 0;
        let image_id = self.alloc_image_id();
        Some(ClipboardPayload::Image {
            image_id,
            png_bytes,
            sha256,
        })
    }

    /// Reads the current local clipboard text immediately (legacy API).
    pub fn capture_current_now(&mut self) -> Option<ClipboardTextPacket> {
        let text = platform::read_clipboard_utf8()?;
        if text.is_empty() {
            return None;
        }
        let truncated = truncate_utf8_bytes(&text, ClipboardTextPacket::MAX_BYTES);
        self.last_hash = hash_clipboard_text(truncated);
        self.last_image_sha256 = None;
        self.last_seq = platform::clipboard_seq_number();
        let pkt = ClipboardTextPacket {
            seq: self.tx_seq,
            text: truncated.to_string(),
        };
        self.tx_seq = self.tx_seq.wrapping_add(1);
        Some(pkt)
    }

    /// Reads the current local clipboard text OR image immediately (for explicit 1-click "Send Clipboard").
    pub fn capture_current_payload_now(&mut self) -> Option<ClipboardPayload> {
        if let Some(pkt) = self.capture_current_now() {
            return Some(ClipboardPayload::Text(pkt));
        }
        let png_bytes = platform::read_clipboard_image_png()?;
        if png_bytes.len() < PNG_MAGIC.len()
            || png_bytes.len() > CLIPBOARD_IMAGE_MAX_BYTES
            || png_bytes[..PNG_MAGIC.len()] != PNG_MAGIC
        {
            return None;
        }
        let sha256: [u8; 32] = Sha256::digest(&png_bytes).into();
        self.last_image_sha256 = Some(sha256);
        self.last_hash = 0;
        self.last_seq = platform::clipboard_seq_number();
        let image_id = self.alloc_image_id();
        Some(ClipboardPayload::Image {
            image_id,
            png_bytes,
            sha256,
        })
    }

    /// Applies incoming remote clipboard text without triggering a local echo loop.
    /// Returns `true` if the OS clipboard was updated.
    pub fn apply_remote(&mut self, text: &str) -> bool {
        if text.is_empty() {
            return false;
        }
        let truncated = truncate_utf8_bytes(text, ClipboardTextPacket::MAX_BYTES);
        let h = hash_clipboard_text(truncated);
        if h == self.last_hash {
            return false;
        }
        if platform::write_clipboard_utf8(truncated) {
            self.last_hash = h;
            self.last_image_sha256 = None;
            self.last_seq = platform::clipboard_seq_number();
            true
        } else {
            false
        }
    }

    /// Applies an incoming verified remote clipboard PNG image (`<= 4 MiB`) without triggering an echo loop.
    /// Returns `true` if the OS clipboard was updated.
    pub fn apply_remote_image(&mut self, png_bytes: &[u8]) -> bool {
        if png_bytes.len() < PNG_MAGIC.len()
            || png_bytes.len() > CLIPBOARD_IMAGE_MAX_BYTES
            || png_bytes[..PNG_MAGIC.len()] != PNG_MAGIC
        {
            return false;
        }
        let sha256: [u8; 32] = Sha256::digest(png_bytes).into();
        if self
            .last_image_sha256
            .is_some_and(|prev| ct_eq_32(&prev, &sha256))
        {
            return false;
        }
        if platform::write_clipboard_image_png(png_bytes) {
            self.last_image_sha256 = Some(sha256);
            self.last_hash = 0;
            self.last_seq = platform::clipboard_seq_number();
            true
        } else {
            false
        }
    }

    /// Records an image SHA-256 as already synchronized (used by deterministic anti-echo tests).
    #[cfg(test)]
    fn is_duplicate_image_hash(&self, sha256: &[u8; 32]) -> bool {
        self.last_image_sha256
            .is_some_and(|prev| ct_eq_32(&prev, sha256))
    }
}

/// Reads file/folder paths currently stored on the OS clipboard (`CF_HDROP` on Windows).
///
/// Returns an empty `Vec` if the clipboard holds no files or on unsupported platforms.
pub fn read_clipboard_files() -> Vec<PathBuf> {
    platform::read_clipboard_files()
}

/// Pure-Rust Windows `CF_DIB` / `CF_DIBV5` (`BITMAPINFOHEADER` / `BITMAPV5HEADER`) -> PNG encoder.
///
/// Supports 24-bit `BI_RGB`, 32-bit `BI_RGB`, and 32-bit `BI_BITFIELDS` (both bottom-up and top-down),
/// handles the classic Windows opaque-32bpp all-zero-alpha convention, and enforces the 4 MiB output ceiling.
pub fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.len() < 40 {
        return None;
    }
    let bi_size = u32::from_le_bytes(dib[0..4].try_into().ok()?) as usize;
    if bi_size < 40 || bi_size > dib.len() {
        return None;
    }
    let bi_width = i32::from_le_bytes(dib[4..8].try_into().ok()?);
    let bi_height = i32::from_le_bytes(dib[8..12].try_into().ok()?);
    let bi_planes = u16::from_le_bytes(dib[12..14].try_into().ok()?);
    let bi_bit_count = u16::from_le_bytes(dib[14..16].try_into().ok()?);
    let bi_compression = u32::from_le_bytes(dib[16..20].try_into().ok()?);
    let bi_clr_used = u32::from_le_bytes(dib[32..36].try_into().ok()?) as usize;

    if bi_planes != 1 || bi_width <= 0 || bi_height == 0 {
        return None;
    }
    let width = bi_width as u32;
    let top_down = bi_height < 0;
    let height = bi_height.unsigned_abs();
    if width > MAX_IMAGE_DIM || height > MAX_IMAGE_DIM {
        return None;
    }
    let total_pixels = u64::from(width).checked_mul(u64::from(height))?;
    if total_pixels == 0 || total_pixels > MAX_IMAGE_PIXELS {
        return None;
    }

    let palette_bytes = bi_clr_used.checked_mul(4)?;
    let (pixel_offset, masks): (usize, Option<(u32, u32, u32, u32)>) = match bi_compression {
        BI_RGB => (bi_size.checked_add(palette_bytes)?, None),
        BI_BITFIELDS if bi_bit_count == 32 => {
            if bi_size == 40 {
                if dib.len() < 52 {
                    return None;
                }
                let rm = u32::from_le_bytes(dib[40..44].try_into().ok()?);
                let gm = u32::from_le_bytes(dib[44..48].try_into().ok()?);
                let bm = u32::from_le_bytes(dib[48..52].try_into().ok()?);
                (52usize.checked_add(palette_bytes)?, Some((rm, gm, bm, 0)))
            } else if bi_size >= 52 {
                let rm = u32::from_le_bytes(dib[40..44].try_into().ok()?);
                let gm = u32::from_le_bytes(dib[44..48].try_into().ok()?);
                let bm = u32::from_le_bytes(dib[48..52].try_into().ok()?);
                let am = if bi_size >= 56 {
                    u32::from_le_bytes(dib[52..56].try_into().ok()?)
                } else {
                    0
                };
                (bi_size.checked_add(palette_bytes)?, Some((rm, gm, bm, am)))
            } else {
                return None;
            }
        }
        _ => return None,
    };

    let w = width as usize;
    let h = height as usize;
    let src_stride = match bi_bit_count {
        24 => (w.checked_mul(3)?.checked_add(3)?) & !3,
        32 => w.checked_mul(4)?,
        _ => return None,
    };
    let needed = pixel_offset.checked_add(src_stride.checked_mul(h)?)?;
    if needed > dib.len() {
        return None;
    }
    let pixels = &dib[pixel_offset..needed];

    match bi_bit_count {
        24 => {
            let mut rgb = vec![0u8; w * h * 3];
            for y in 0..h {
                let src_y = if top_down { y } else { h - 1 - y };
                let src_row = &pixels[src_y * src_stride..src_y * src_stride + w * 3];
                let dst_row = &mut rgb[y * w * 3..(y + 1) * w * 3];
                for x in 0..w {
                    dst_row[x * 3] = src_row[x * 3 + 2];
                    dst_row[x * 3 + 1] = src_row[x * 3 + 1];
                    dst_row[x * 3 + 2] = src_row[x * 3];
                }
            }
            encode_png_bounded(width, height, png::ColorType::Rgb, &rgb)
        }
        32 => {
            let mut rgba = vec![0u8; w * h * 4];
            let mut any_non_zero_alpha = false;
            for y in 0..h {
                let src_y = if top_down { y } else { h - 1 - y };
                let src_row = &pixels[src_y * src_stride..src_y * src_stride + w * 4];
                let dst_row = &mut rgba[y * w * 4..(y + 1) * w * 4];
                if let Some((rm, gm, bm, am)) = masks {
                    for x in 0..w {
                        let px = u32::from_le_bytes([
                            src_row[x * 4],
                            src_row[x * 4 + 1],
                            src_row[x * 4 + 2],
                            src_row[x * 4 + 3],
                        ]);
                        let a = if am != 0 {
                            extract_mask_u8(px, am)
                        } else {
                            255
                        };
                        if am != 0 && a != 0 {
                            any_non_zero_alpha = true;
                        }
                        dst_row[x * 4] = extract_mask_u8(px, rm);
                        dst_row[x * 4 + 1] = extract_mask_u8(px, gm);
                        dst_row[x * 4 + 2] = extract_mask_u8(px, bm);
                        dst_row[x * 4 + 3] = a;
                    }
                } else {
                    for x in 0..w {
                        let a = src_row[x * 4 + 3];
                        if a != 0 {
                            any_non_zero_alpha = true;
                        }
                        dst_row[x * 4] = src_row[x * 4 + 2];
                        dst_row[x * 4 + 1] = src_row[x * 4 + 1];
                        dst_row[x * 4 + 2] = src_row[x * 4];
                        dst_row[x * 4 + 3] = a;
                    }
                }
            }

            // Windows GDI screenshots often populate 32-bit DIBs with A = 0 for every opaque pixel.
            // Strip fake zero alpha to compact 24-bit RGB PNG so images stay opaque and ~25% smaller!
            let has_explicit_alpha = match masks {
                Some((_, _, _, am)) => am != 0 && any_non_zero_alpha,
                None => any_non_zero_alpha,
            };
            if !has_explicit_alpha {
                let mut rgb = Vec::with_capacity(w * h * 3);
                for px in rgba.as_chunks::<4>().0 {
                    rgb.extend_from_slice(&px[..3]);
                }
                encode_png_bounded(width, height, png::ColorType::Rgb, &rgb)
            } else {
                encode_png_bounded(width, height, png::ColorType::Rgba, &rgba)
            }
        }
        _ => None,
    }
}

fn extract_mask_u8(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max_val = mask >> shift;
    let raw = (pixel & mask) >> shift;
    if max_val == 0 || max_val == 255 {
        raw as u8
    } else {
        ((u64::from(raw) * 255 + u64::from(max_val) / 2) / u64::from(max_val)) as u8
    }
}

fn encode_png_bounded(
    width: u32,
    height: u32,
    color_type: png::ColorType,
    data: &[u8],
) -> Option<Vec<u8>> {
    let fast = encode_png_with_level(width, height, color_type, data, png::Compression::Fast)?;
    if fast.len() <= CLIPBOARD_IMAGE_MAX_BYTES {
        return Some(fast);
    }
    // Retry once with stronger deflate if Fast slightly overshoots 4 MiB.
    let best = encode_png_with_level(width, height, color_type, data, png::Compression::High)?;
    if best.len() <= CLIPBOARD_IMAGE_MAX_BYTES {
        Some(best)
    } else {
        None
    }
}

fn encode_png_with_level(
    width: u32,
    height: u32,
    color_type: png::ColorType,
    data: &[u8],
    compression: png::Compression,
) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity((data.len() / 4).clamp(4096, 512 * 1024));
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(color_type);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(compression);
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(data).ok()?;
    }
    Some(out)
}

/// Pure-Rust PNG -> Windows `CF_DIBV5` (`BITMAPV5HEADER`, 124B header + bottom-up 32bpp BGRA) decoder.
///
/// Enforces strict 4 MiB input cap, 64 MiB decoder memory ceiling, and 32 MP pixel limit.
pub fn png_to_dib_v5(png_bytes: &[u8]) -> Option<Vec<u8>> {
    if png_bytes.len() < PNG_MAGIC.len()
        || png_bytes.len() > CLIPBOARD_IMAGE_MAX_BYTES
        || png_bytes[..PNG_MAGIC.len()] != PNG_MAGIC
    {
        return None;
    }

    let limits = png::Limits {
        bytes: MAX_DECODE_MEM_BYTES,
    };
    let mut decoder = png::Decoder::new_with_limits(Cursor::new(png_bytes), limits);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let info = reader.info();
    let width = info.width;
    let height = info.height;
    if width == 0 || height == 0 || width > MAX_IMAGE_DIM || height > MAX_IMAGE_DIM {
        return None;
    }
    let total_pixels = u64::from(width).checked_mul(u64::from(height))?;
    if total_pixels > MAX_IMAGE_PIXELS {
        return None;
    }

    let out_buf_size = reader.output_buffer_size()?;
    if out_buf_size > MAX_DECODE_MEM_BYTES {
        return None;
    }
    let mut decoded = vec![0u8; out_buf_size];
    let frame = reader.next_frame(&mut decoded).ok()?;
    let src = &decoded[..frame.buffer_size()];

    let w = width as usize;
    let h = height as usize;
    let image_bytes = w.checked_mul(h)?.checked_mul(4)?;
    let header_len: usize = 124; // sizeof(BITMAPV5HEADER)
    let mut dib = vec![0u8; header_len + image_bytes];

    // BITMAPV5HEADER (124 bytes, little-endian)
    dib[0..4].copy_from_slice(&(header_len as u32).to_le_bytes()); // bV5Size
    dib[4..8].copy_from_slice(&(width as i32).to_le_bytes()); // bV5Width
    dib[8..12].copy_from_slice(&(height as i32).to_le_bytes()); // bV5Height (>0 = bottom-up)
    dib[12..14].copy_from_slice(&1u16.to_le_bytes()); // bV5Planes
    dib[14..16].copy_from_slice(&32u16.to_le_bytes()); // bV5BitCount
    dib[16..20].copy_from_slice(&BI_BITFIELDS.to_le_bytes()); // bV5Compression
    dib[20..24].copy_from_slice(&(image_bytes as u32).to_le_bytes()); // bV5SizeImage
    dib[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes()); // bV5RedMask
    dib[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes()); // bV5GreenMask
    dib[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes()); // bV5BlueMask
    dib[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes()); // bV5AlphaMask
    dib[56..60].copy_from_slice(&0x7352_4742u32.to_le_bytes()); // bV5CSType = LCS_sRGB ("sRGB")
    dib[108..112].copy_from_slice(&4u32.to_le_bytes()); // bV5Intent = LCS_GM_IMAGES

    let dst_pixels = &mut dib[header_len..];
    for y in 0..h {
        let dst_y = h - 1 - y; // bottom-up DIB
        let dst_row = &mut dst_pixels[dst_y * w * 4..(dst_y + 1) * w * 4];
        match frame.color_type {
            png::ColorType::Rgba => {
                let src_row = &src[y * w * 4..(y + 1) * w * 4];
                for x in 0..w {
                    dst_row[x * 4] = src_row[x * 4 + 2]; // B
                    dst_row[x * 4 + 1] = src_row[x * 4 + 1]; // G
                    dst_row[x * 4 + 2] = src_row[x * 4]; // R
                    dst_row[x * 4 + 3] = src_row[x * 4 + 3]; // A
                }
            }
            png::ColorType::Rgb => {
                let src_row = &src[y * w * 3..(y + 1) * w * 3];
                for x in 0..w {
                    dst_row[x * 4] = src_row[x * 3 + 2]; // B
                    dst_row[x * 4 + 1] = src_row[x * 3 + 1]; // G
                    dst_row[x * 4 + 2] = src_row[x * 3]; // R
                    dst_row[x * 4 + 3] = 255; // A
                }
            }
            png::ColorType::GrayscaleAlpha => {
                let src_row = &src[y * w * 2..(y + 1) * w * 2];
                for x in 0..w {
                    let g = src_row[x * 2];
                    dst_row[x * 4] = g;
                    dst_row[x * 4 + 1] = g;
                    dst_row[x * 4 + 2] = g;
                    dst_row[x * 4 + 3] = src_row[x * 2 + 1];
                }
            }
            png::ColorType::Grayscale => {
                let src_row = &src[y * w..(y + 1) * w];
                for x in 0..w {
                    let g = src_row[x];
                    dst_row[x * 4] = g;
                    dst_row[x * 4 + 1] = g;
                    dst_row[x * 4 + 2] = g;
                    dst_row[x * 4 + 3] = 255;
                }
            }
            _ => return None,
        }
    }

    Some(dib)
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(windows)]
mod platform {
    use super::{dib_to_png, png_to_dib_v5, CLIPBOARD_IMAGE_MAX_BYTES, PNG_MAGIC};
    use core::ffi::c_void;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;
    use std::sync::OnceLock;
    use std::time::Duration;

    const CF_DIB: u32 = 8;
    const CF_UNICODETEXT: u32 = 13;
    const CF_HDROP: u32 = 15;
    const CF_DIBV5: u32 = 17;
    const GMEM_MOVEABLE: u32 = 0x0002;
    const MAX_CLIPBOARD_FILES: u32 = 64;
    const MAX_CLIPBOARD_PATH_CHARS: u32 = 4096;
    const MAX_RAW_DIB_BYTES: usize = 64 * 1024 * 1024;

    #[link(name = "user32")]
    extern "system" {
        fn GetClipboardSequenceNumber() -> u32;
        fn IsClipboardFormatAvailable(format: u32) -> i32;
        fn RegisterClipboardFormatW(lpsz_format: *const u16) -> u32;
        fn OpenClipboard(hwnd_new_owner: *mut c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn GetClipboardData(format: u32) -> *mut c_void;
        fn SetClipboardData(format: u32, mem: *mut c_void) -> *mut c_void;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalAlloc(flags: u32, bytes: usize) -> *mut c_void;
        fn GlobalFree(mem: *mut c_void) -> *mut c_void;
        fn GlobalLock(mem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(mem: *mut c_void) -> i32;
        fn GlobalSize(mem: *mut c_void) -> usize;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn DragQueryFileW(
            hdrop: *mut c_void,
            i_file: u32,
            lpsz_file: *mut u16,
            cch: u32,
        ) -> u32;
    }

    fn cf_png_format() -> u32 {
        static CF_PNG: OnceLock<u32> = OnceLock::new();
        *CF_PNG.get_or_init(|| {
            const PNG_WIDE: [u16; 4] = [b'P' as u16, b'N' as u16, b'G' as u16, 0];
            unsafe { RegisterClipboardFormatW(PNG_WIDE.as_ptr()) }
        })
    }

    /// RAII guard guaranteeing `CloseClipboard()` is ALWAYS invoked even on early return or panic.
    struct ClipboardGuard;

    impl ClipboardGuard {
        fn open_with_retry(attempts: usize, delay: Duration) -> Option<Self> {
            for attempt in 0..attempts.max(1) {
                if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
                    return Some(Self);
                }
                if attempt + 1 < attempts {
                    std::thread::sleep(delay);
                }
            }
            None
        }
    }

    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    /// RAII guard guaranteeing `GlobalUnlock()` is ALWAYS paired with `GlobalLock()`.
    struct GlobalLockGuard {
        handle: *mut c_void,
        ptr: *mut u8,
    }

    impl GlobalLockGuard {
        unsafe fn lock(handle: *mut c_void) -> Option<Self> {
            let ptr = GlobalLock(handle) as *mut u8;
            if ptr.is_null() {
                None
            } else {
                Some(Self { handle, ptr })
            }
        }
    }

    impl Drop for GlobalLockGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = GlobalUnlock(self.handle);
            }
        }
    }

    /// RAII guard for freshly allocated `HGLOBAL` buffers: frees via `GlobalFree` unless
    /// ownership is explicitly transferred to Windows via `SetClipboardData` succeeding.
    struct OwnedGlobalMem {
        handle: *mut c_void,
    }

    impl OwnedGlobalMem {
        fn from_bytes(bytes: &[u8]) -> Option<Self> {
            if bytes.is_empty() {
                return None;
            }
            unsafe {
                let handle = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
                if handle.is_null() {
                    return None;
                }
                let owned = Self { handle };
                {
                    let lock = GlobalLockGuard::lock(owned.handle)?;
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), lock.ptr, bytes.len());
                }
                Some(owned)
            }
        }

        /// Transfers ownership to Windows clipboard on success; frees via `Drop` on failure!
        unsafe fn set_as_clipboard_data(self, format: u32) -> bool {
            let h = self.handle;
            if !SetClipboardData(format, h).is_null() {
                // Windows clipboard manager now owns `h`; do NOT call GlobalFree.
                std::mem::forget(self);
                true
            } else {
                // `self` drops here and invokes `GlobalFree(h)`.
                false
            }
        }
    }

    impl Drop for OwnedGlobalMem {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    let _ = GlobalFree(self.handle);
                }
            }
        }
    }

    unsafe fn copy_clipboard_format_bytes(format: u32, max_bytes: usize) -> Option<Vec<u8>> {
        if format == 0 {
            return None;
        }
        let handle = GetClipboardData(format);
        if handle.is_null() {
            return None;
        }
        let size = GlobalSize(handle);
        if size == 0 || size > max_bytes {
            return None;
        }
        let lock = GlobalLockGuard::lock(handle)?;
        let slice = std::slice::from_raw_parts(lock.ptr, size);
        Some(slice.to_vec())
    }

    pub fn clipboard_seq_number() -> u32 {
        unsafe { GetClipboardSequenceNumber() }
    }

    pub fn has_clipboard_files() -> bool {
        unsafe { IsClipboardFormatAvailable(CF_HDROP) != 0 }
    }

    pub fn read_clipboard_utf8() -> Option<String> {
        let _guard = ClipboardGuard::open_with_retry(1, Duration::ZERO)?;
        unsafe {
            let handle = GetClipboardData(CF_UNICODETEXT);
            if handle.is_null() {
                return None;
            }
            let bytes = GlobalSize(handle);
            if bytes < 2 {
                return None;
            }
            let lock = GlobalLockGuard::lock(handle)?;
            let max_u16 = (bytes / 2).min(64 * 1024);
            let slice = std::slice::from_raw_parts(lock.ptr as *const u16, max_u16);
            let nul = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            Some(String::from_utf16_lossy(&slice[..nul]))
        }
    }

    pub fn write_clipboard_utf8(text: &str) -> bool {
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        wide.push(0);
        let raw_bytes = unsafe {
            std::slice::from_raw_parts(
                wide.as_ptr() as *const u8,
                wide.len() * std::mem::size_of::<u16>(),
            )
        };
        let Some(mem) = OwnedGlobalMem::from_bytes(raw_bytes) else {
            return false;
        };
        let Some(_guard) = ClipboardGuard::open_with_retry(2, Duration::from_millis(10)) else {
            return false;
        };
        unsafe {
            if EmptyClipboard() == 0 {
                return false;
            }
            mem.set_as_clipboard_data(CF_UNICODETEXT)
        }
    }

    /// Reads the current Windows clipboard image as PNG bytes (`<= 4 MiB`).
    ///
    /// Fast-paths native `"PNG"` format directly, otherwise copies `CF_DIBV5`/`CF_DIB` raw bytes,
    /// releases the Windows clipboard lock immediately, and runs pure-Rust PNG encoding OUTSIDE the lock.
    pub fn read_clipboard_image_png() -> Option<Vec<u8>> {
        let cf_png = cf_png_format();
        let has_image = unsafe {
            (cf_png != 0 && IsClipboardFormatAvailable(cf_png) != 0)
                || IsClipboardFormatAvailable(CF_DIBV5) != 0
                || IsClipboardFormatAvailable(CF_DIB) != 0
        };
        if !has_image {
            return None;
        }

        enum RawClipboardImg {
            Png(Vec<u8>),
            Dib(Vec<u8>),
        }

        let raw_img = {
            let _guard = ClipboardGuard::open_with_retry(2, Duration::from_millis(10))?;
            unsafe {
                if let Some(png) = copy_clipboard_format_bytes(cf_png, CLIPBOARD_IMAGE_MAX_BYTES)
                    .filter(|p| p.len() >= PNG_MAGIC.len() && p[..PNG_MAGIC.len()] == PNG_MAGIC)
                {
                    Some(RawClipboardImg::Png(png))
                } else if let Some(dib5) = copy_clipboard_format_bytes(CF_DIBV5, MAX_RAW_DIB_BYTES)
                {
                    Some(RawClipboardImg::Dib(dib5))
                } else {
                    copy_clipboard_format_bytes(CF_DIB, MAX_RAW_DIB_BYTES)
                        .map(RawClipboardImg::Dib)
                }
            }
        }; // ClipboardGuard drops & closes OS clipboard BEFORE any CPU PNG encoding!

        match raw_img? {
            RawClipboardImg::Png(png) => Some(png),
            RawClipboardImg::Dib(dib) => dib_to_png(&dib),
        }
    }

    /// Writes a verified PNG image to the Windows clipboard in dual format (`"PNG"` + `CF_DIBV5`)
    /// so browsers, chat apps, Paint, Office, and Photoshop all paste seamlessly with alpha intact.
    pub fn write_clipboard_image_png(png_bytes: &[u8]) -> bool {
        // Perform CPU PNG->DIBV5 validation & decoding strictly OUTSIDE the Windows clipboard lock!
        // Reject corrupted or oversized/bomb PNGs BEFORE calling EmptyClipboard so we NEVER wipe
        // the user's existing clipboard on malformed data!
        let Some(dib_v5) = png_to_dib_v5(png_bytes) else {
            return false;
        };
        let cf_png = cf_png_format();
        let png_mem = if cf_png != 0 {
            OwnedGlobalMem::from_bytes(png_bytes)
        } else {
            None
        };
        let dib_mem = OwnedGlobalMem::from_bytes(&dib_v5);
        if png_mem.is_none() && dib_mem.is_none() {
            return false;
        }

        let Some(_guard) = ClipboardGuard::open_with_retry(3, Duration::from_millis(10)) else {
            return false;
        };
        unsafe {
            if EmptyClipboard() == 0 {
                return false;
            }
            let png_ok = match png_mem {
                Some(m) => m.set_as_clipboard_data(cf_png),
                None => false,
            };
            let dib_ok = match dib_mem {
                Some(m) => m.set_as_clipboard_data(CF_DIBV5),
                None => false,
            };
            png_ok || dib_ok
        }
    }

    /// Reads file/folder paths from the Windows `CF_HDROP` clipboard format.
    ///
    /// SAFETY: The handle returned by `GetClipboardData(CF_HDROP)` is owned by the Windows
    /// clipboard manager — we MUST NOT call `DragFinish()` on it (doing so corrupts clipboard memory).
    pub fn read_clipboard_files() -> Vec<PathBuf> {
        let Some(_guard) = ClipboardGuard::open_with_retry(3, Duration::from_millis(15)) else {
            return Vec::new();
        };
        unsafe {
            let hdrop = GetClipboardData(CF_HDROP);
            if hdrop.is_null() {
                return Vec::new();
            }
            let count = DragQueryFileW(hdrop, u32::MAX, std::ptr::null_mut(), 0)
                .min(MAX_CLIPBOARD_FILES);
            let mut paths = Vec::with_capacity(count as usize);
            for idx in 0..count {
                let needed = DragQueryFileW(hdrop, idx, std::ptr::null_mut(), 0);
                if needed == 0 || needed > MAX_CLIPBOARD_PATH_CHARS {
                    continue;
                }
                let mut buf = vec![0u16; (needed as usize) + 1];
                let copied = DragQueryFileW(hdrop, idx, buf.as_mut_ptr(), buf.len() as u32);
                if copied > 0 {
                    let len = (copied as usize).min(buf.len());
                    let os = OsString::from_wide(&buf[..len]);
                    paths.push(PathBuf::from(os));
                }
            }
            paths
        }
    }
}

#[cfg(not(windows))]
mod platform {
    use std::path::PathBuf;

    pub fn clipboard_seq_number() -> u32 {
        0
    }
    pub fn has_clipboard_files() -> bool {
        false
    }
    pub fn read_clipboard_utf8() -> Option<String> {
        None
    }
    pub fn write_clipboard_utf8(_text: &str) -> bool {
        false
    }
    pub fn read_clipboard_image_png() -> Option<Vec<u8>> {
        None
    }
    pub fn write_clipboard_image_png(_png_bytes: &[u8]) -> bool {
        false
    }
    pub fn read_clipboard_files() -> Vec<PathBuf> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn utf8_truncation_preserves_multibyte_chinese_boundaries() {
        let s = "丝滑远控SilkWarp中文剪贴板测试";
        for cap in 1..=s.len() {
            let cut = truncate_utf8_bytes(s, cap);
            assert!(cut.len() <= cap);
            assert!(s.starts_with(cut));
        }
    }

    #[test]
    fn clipboard_hash_deduplicates_identical_text() {
        let a = hash_clipboard_text("hello SilkWarp v5");
        let b = hash_clipboard_text("hello SilkWarp v5");
        let c = hash_clipboard_text("hello SilkWarp v5!");
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn t_clip_02_dib_png_roundtrip_anti_echo_and_pacing() {
        // 1. Build a 3x2 24bpp bottom-up CF_DIB (tests 4-byte row padding since 3*3=9 -> stride=12!)
        let mut dib24 = vec![0u8; 40 + 12 * 2];
        dib24[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib24[4..8].copy_from_slice(&3i32.to_le_bytes());
        dib24[8..12].copy_from_slice(&2i32.to_le_bytes()); // bottom-up
        dib24[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib24[14..16].copy_from_slice(&24u16.to_le_bytes());
        dib24[16..20].copy_from_slice(&BI_RGB.to_le_bytes());
        // Bottom row (y=1): BGR pixels
        dib24[40..49].copy_from_slice(&[10, 20, 30, 40, 50, 60, 70, 80, 90]);
        // Top row (y=0): BGR pixels
        dib24[52..61].copy_from_slice(&[100, 110, 120, 130, 140, 150, 160, 170, 180]);

        let png24 = dib_to_png(&dib24).expect("24bpp DIB -> PNG must succeed");
        assert_eq!(&png24[..8], &PNG_MAGIC);

        let dibv5 = png_to_dib_v5(&png24).expect("PNG -> CF_DIBV5 must succeed");
        assert_eq!(u32::from_le_bytes(dibv5[0..4].try_into().unwrap()), 124);
        assert_eq!(i32::from_le_bytes(dibv5[4..8].try_into().unwrap()), 3);
        assert_eq!(i32::from_le_bytes(dibv5[8..12].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(dibv5[14..16].try_into().unwrap()), 32);
        // Verify bottom row first pixel BGR+A = [10, 20, 30, 255]
        assert_eq!(&dibv5[124..128], &[10, 20, 30, 255]);
        // Verify top row first pixel BGR+A = [100, 110, 120, 255]
        assert_eq!(&dibv5[124 + 12..124 + 16], &[100, 110, 120, 255]);

        // Round-trip CF_DIBV5 -> PNG -> CF_DIBV5 must be pixel-identical!
        let png_rt = dib_to_png(&dibv5).expect("CF_DIBV5 -> PNG must succeed");
        let dibv5_rt = png_to_dib_v5(&png_rt).expect("PNG -> CF_DIBV5 second pass");
        assert_eq!(dibv5, dibv5_rt);

        // 2. 32bpp opaque DIB with all-zero alpha bytes (Windows GDI screenshot convention)
        let mut dib32_zero_alpha = vec![0u8; 40 + 2 * 2 * 4];
        dib32_zero_alpha[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib32_zero_alpha[4..8].copy_from_slice(&2i32.to_le_bytes());
        dib32_zero_alpha[8..12].copy_from_slice(&(-2i32).to_le_bytes()); // top-down
        dib32_zero_alpha[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib32_zero_alpha[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib32_zero_alpha[40..44].copy_from_slice(&[11, 22, 33, 0]);
        let png_opaque = dib_to_png(&dib32_zero_alpha).expect("32bpp zero-alpha DIB -> PNG");
        let dib_opaque_rt = png_to_dib_v5(&png_opaque).expect("opaque PNG -> DIBV5");
        // Top row in bottom-up 2x2 DIBV5 is row index 1 (offset 124 + 8)
        assert_eq!(&dib_opaque_rt[124 + 8..124 + 12], &[11, 22, 33, 255]);

        // 3. Malformed / truncated / oversized (>8192 dimension bomb) inputs safely return None
        assert!(dib_to_png(&[]).is_none());
        assert!(dib_to_png(&dib24[..39]).is_none());
        let mut bomb_dib = vec![0u8; 40];
        bomb_dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        bomb_dib[4..8].copy_from_slice(&8193i32.to_le_bytes()); // > 8192 max dim
        bomb_dib[8..12].copy_from_slice(&2i32.to_le_bytes());
        bomb_dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        bomb_dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        assert!(dib_to_png(&bomb_dib).is_none());
        assert!(png_to_dib_v5(b"not a png").is_none());

        // 4. Anti-echo SHA-256 deduplication check
        let mut sync = ClipboardSync {
            last_seq: 0,
            last_hash: 0,
            last_image_sha256: None,
            tx_seq: 1,
            next_image_id: 1,
        };
        let sha: [u8; 32] = Sha256::digest(&png24).into();
        assert!(!sync.is_duplicate_image_hash(&sha));
        sync.last_image_sha256 = Some(sha);
        assert!(sync.is_duplicate_image_hash(&sha));
        // apply_remote_image must immediately short-circuit on duplicate hash without touching OS clipboard
        assert!(!sync.apply_remote_image(&png24));

        // 5. ClipboardImageTxQueue route- & congestion-aware token-bucket pacing
        let mut big_png = Vec::with_capacity(20_000);
        big_png.extend_from_slice(&PNG_MAGIC);
        big_png.resize(20_000, 0xAB); // 20 chunks
        let mut txq = ClipboardImageTxQueue::new();
        assert_eq!(txq.enqueue(1, &big_png), 20);
        let t0 = Instant::now();
        // Congested mode yields bandwidth to video/input (<= 2 chunks/tick)
        let b_cong = txq.drain_paced_for_route(t0, RouteMode::DirectLan, true);
        assert!(
            !b_cong.is_empty() && b_cong.len() <= 2,
            "congested tick must cap <= 2 chunks, got {}",
            b_cong.len()
        );
        // Healthy WAN caps <= 6 chunks/tick
        let b_wan = txq.drain_paced_for_route(
            t0 + Duration::from_millis(50),
            RouteMode::PublicP2P,
            false,
        );
        assert!(
            !b_wan.is_empty() && b_wan.len() <= 6,
            "WAN tick must cap <= 6 chunks, got {}",
            b_wan.len()
        );
        // Healthy DirectLan drains fast up to 16 chunks/tick (16 KiB burst cap)
        let mut drained = b_cong.len() + b_wan.len();
        let mut t = t0 + Duration::from_millis(100);
        for _ in 0..10 {
            let b = txq.drain_paced_for_route(t, RouteMode::DirectLan, false);
            assert!(b.len() <= 16);
            drained += b.len();
            if txq.is_empty() {
                break;
            }
            t += Duration::from_millis(10);
        }
        assert_eq!(drained, 20);
        assert!(txq.is_empty());
    }
}
