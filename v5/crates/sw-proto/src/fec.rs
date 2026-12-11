//! Adaptive Striped-XOR Forward Error Correction (FEC) for video frames.
//!
//! Why interleaved striped XOR?
//! - Zero-overhead SIMD-friendly XOR (microseconds per 2K/4K frame on any CPU).
//! - With `P` parity shards (`0 <= P <= min(K, 16)`), parity lane `p` protects
//!   all data shards `i` where `i % P == p`.
//! - Recovers ANY single lost packet (`P >= 1`) AND any consecutive burst drop
//!   of up to `P` adjacent UDP packets in **0ms** without waiting an RTT for NACK!

use crate::{NackPacket, ProtoError, VideoCodec, VideoShardHeader};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub const MAX_PARITY_SHARDS: u16 = 64;
const MAX_FRAME_REASSEMBLY_BYTES: usize = 16 * 1024 * 1024;

/// Fast word-aligned XOR (`dst ^= src`) that LLVM auto-vectorizes cleanly to SSE2/AVX2/NEON.
#[inline]
fn xor_slice_in_place(dst: &mut [u8], src: &[u8]) {
    let n = dst.len().min(src.len());
    let (dst_chunks, dst_rem) = dst[..n].as_chunks_mut::<8>();
    let (src_chunks, src_rem) = src[..n].as_chunks::<8>();
    for (d, s) in dst_chunks.iter_mut().zip(src_chunks.iter()) {
        let dv = u64::from_ne_bytes(*d);
        let sv = u64::from_ne_bytes(*s);
        *d = (dv ^ sv).to_ne_bytes();
    }
    for (d, s) in dst_rem.iter_mut().zip(src_rem.iter()) {
        *d ^= *s;
    }
}

#[derive(Debug, Clone)]
pub struct EncodedShard {
    pub header: VideoShardHeader,
    pub payload: Vec<u8>,
}

/// Computes the adaptive parity shard count `P` from `data_shards` and target
/// `fec_ratio_permille` (e.g. `150` = 15% redundancy).
pub fn choose_parity_count(data_shards: u16, fec_ratio_permille: u16) -> u16 {
    if data_shards == 0 || fec_ratio_permille == 0 {
        return 0;
    }
    let raw = (u32::from(data_shards) * u32::from(fec_ratio_permille)).div_ceil(1000) as u16;
    raw.max(1).min(data_shards).min(MAX_PARITY_SHARDS)
}

/// Packetizes an encoded video frame into `K` equal-length data shards plus
/// `P` interleaved XOR parity shards.
#[allow(clippy::too_many_arguments)]
pub fn encode_frame_shards(
    frame_id: u32,
    codec: VideoCodec,
    frame_flags: u16,
    width: u16,
    height: u16,
    capture_ts_us: u64,
    frame_bytes: &[u8],
    max_shard_payload: usize,
    fec_ratio_permille: u16,
) -> Vec<EncodedShard> {
    let max_payload = max_shard_payload.max(256);
    let data_count = frame_bytes.len().max(1).div_ceil(max_payload) as u16;
    let shard_len = frame_bytes
        .len()
        .max(1)
        .div_ceil(usize::from(data_count))
        .min(max_payload);
    let parity_count = choose_parity_count(data_count, fec_ratio_permille);

    let mut data_payloads: Vec<Vec<u8>> = Vec::with_capacity(usize::from(data_count));
    for i in 0..usize::from(data_count) {
        let start = i * shard_len;
        let end = (start + shard_len).min(frame_bytes.len());
        let mut buf = vec![0u8; shard_len];
        if start < frame_bytes.len() {
            buf[..end - start].copy_from_slice(&frame_bytes[start..end]);
        }
        data_payloads.push(buf);
    }

    let mut parity_payloads: Vec<Vec<u8>> = Vec::with_capacity(usize::from(parity_count));
    if parity_count > 0 {
        let p_usize = usize::from(parity_count);
        for lane in 0..p_usize {
            let mut parity = vec![0u8; shard_len];
            let mut idx = lane;
            while idx < data_payloads.len() {
                xor_slice_in_place(&mut parity, &data_payloads[idx]);
                idx += p_usize;
            }
            parity_payloads.push(parity);
        }
    }

    let mut out = Vec::with_capacity(usize::from(data_count) + usize::from(parity_count));
    for (idx, payload) in data_payloads.into_iter().enumerate() {
        out.push(EncodedShard {
            header: VideoShardHeader {
                frame_id,
                shard_idx: idx as u16,
                data_shards: data_count,
                parity_shards: parity_count,
                codec,
                frame_flags,
                width,
                height,
                original_frame_len: frame_bytes.len() as u32,
                capture_ts_us,
            },
            payload,
        });
    }

    for (lane, parity) in parity_payloads.into_iter().enumerate() {
        out.push(EncodedShard {
            header: VideoShardHeader {
                frame_id,
                shard_idx: data_count + lane as u16,
                data_shards: data_count,
                parity_shards: parity_count,
                codec,
                frame_flags: frame_flags | crate::frame_flags::IS_PARITY_SHARD,
                width,
                height,
                original_frame_len: frame_bytes.len() as u32,
                capture_ts_us,
            },
            payload: parity,
        });
    }

    out
}

#[derive(Debug, Clone)]
pub struct ReassembledFrame {
    pub frame_id: u32,
    pub codec: VideoCodec,
    pub frame_flags: u16,
    pub width: u16,
    pub height: u16,
    pub capture_ts_us: u64,
    pub recovered_shards: u16,
    pub bytes: Vec<u8>,
}

struct PartialFrame {
    codec: VideoCodec,
    frame_flags: u16,
    width: u16,
    height: u16,
    original_frame_len: usize,
    capture_ts_us: u64,
    data_shards: u16,
    parity_shards: u16,
    shard_len: usize,
    /// Single contiguous frame buffer (`data_shards * shard_len`) so receiving shards
    /// avoids `K` per-shard heap allocations and `finalize()` is zero-copy!
    data_buf: Vec<u8>,
    data_present: Vec<bool>,
    received_parity: Vec<Option<Vec<u8>>>,
    data_count_present: u16,
    recovered_shards: u16,
    highest_shard_seen: u16,
    first_seen: Instant,
    last_shard_at: Instant,
    first_gap_at: Option<Instant>,
    last_nack_at: Option<Instant>,
    nack_rounds: u8,
}

impl PartialFrame {
    fn new(hdr: &VideoShardHeader, shard_len: usize, now: Instant) -> Result<Self, ProtoError> {
        let k = usize::from(hdr.data_shards);
        let total_bytes = k
            .checked_mul(shard_len)
            .filter(|&n| n <= MAX_FRAME_REASSEMBLY_BYTES)
            .ok_or(ProtoError::Corrupted("frame reassembly buffer exceeds limit"))?;
        Ok(Self {
            codec: hdr.codec,
            frame_flags: hdr.frame_flags & !crate::frame_flags::IS_PARITY_SHARD,
            width: hdr.width,
            height: hdr.height,
            original_frame_len: (hdr.original_frame_len as usize).min(total_bytes),
            capture_ts_us: hdr.capture_ts_us,
            data_shards: hdr.data_shards,
            parity_shards: hdr.parity_shards,
            shard_len,
            data_buf: vec![0u8; total_bytes],
            data_present: vec![false; k],
            received_parity: vec![None; usize::from(hdr.parity_shards)],
            data_count_present: 0,
            recovered_shards: 0,
            highest_shard_seen: hdr.shard_idx,
            first_seen: now,
            last_shard_at: now,
            first_gap_at: None,
            last_nack_at: None,
            nack_rounds: 0,
        })
    }

    fn insert(&mut self, hdr: &VideoShardHeader, payload: &[u8], now: Instant) -> Result<(), ProtoError> {
        if payload.len() != self.shard_len {
            return Err(ProtoError::Corrupted("mismatched shard length within frame"));
        }
        self.last_shard_at = now;
        if hdr.shard_idx > self.highest_shard_seen {
            self.highest_shard_seen = hdr.shard_idx;
        }
        let idx = usize::from(hdr.shard_idx);
        let k = usize::from(self.data_shards);
        if idx < k {
            if !self.data_present[idx] {
                let start = idx * self.shard_len;
                self.data_buf[start..start + self.shard_len].copy_from_slice(payload);
                self.data_present[idx] = true;
                self.data_count_present += 1;
            }
        } else {
            let lane = idx - k;
            if lane >= self.received_parity.len() {
                return Err(ProtoError::Corrupted("parity shard index out of range"));
            }
            if self.received_parity[lane].is_none() {
                self.received_parity[lane] = Some(payload.to_vec());
            }
        }
        self.try_recover();
        let has_gap = usize::from(self.data_count_present)
            < usize::from(self.highest_shard_seen).min(usize::from(self.data_shards));
        if has_gap {
            self.first_gap_at.get_or_insert(now);
        } else {
            self.first_gap_at = None;
        }
        Ok(())
    }

    fn is_keyframe(&self) -> bool {
        (self.frame_flags & crate::frame_flags::KEYFRAME) != 0
    }

    /// Collects missing data shard indices eligible for selective 1-RTT NACK retransmission.
    fn missing_data_shards(&self, up_to_end: bool) -> Vec<u16> {
        let limit = if up_to_end {
            usize::from(self.data_shards)
        } else {
            usize::from(self.highest_shard_seen).min(usize::from(self.data_shards))
        };
        let mut missing = Vec::new();
        for (i, &present) in self.data_present.iter().enumerate().take(limit) {
            if !present {
                missing.push(i as u16);
                if missing.len() >= NackPacket::MAX_SHARDS_PER_PACKET {
                    break;
                }
            }
        }
        missing
    }

    fn try_recover(&mut self) {
        let p = usize::from(self.parity_shards);
        if p == 0 || self.data_count_present == self.data_shards {
            return;
        }
        let k = usize::from(self.data_shards);
        let slen = self.shard_len;
        for lane in 0..p {
            let Some(parity_buf) = self.received_parity[lane].as_ref() else {
                continue;
            };
            let mut missing_idx: Option<usize> = None;
            let mut missing_count = 0usize;
            let mut i = lane;
            while i < k {
                if !self.data_present[i] {
                    missing_idx = Some(i);
                    missing_count += 1;
                    if missing_count > 1 {
                        break;
                    }
                }
                i += p;
            }
            if missing_count == 1 {
                let target = missing_idx.unwrap();
                let target_off = target * slen;
                self.data_buf[target_off..target_off + slen].copy_from_slice(parity_buf);
                let mut i = lane;
                while i < k {
                    if i != target && self.data_present[i] {
                        let src_off = i * slen;
                        if src_off < target_off {
                            let (left, right) = self.data_buf.split_at_mut(target_off);
                            xor_slice_in_place(&mut right[..slen], &left[src_off..src_off + slen]);
                        } else {
                            let (left, right) = self.data_buf.split_at_mut(src_off);
                            xor_slice_in_place(&mut left[target_off..target_off + slen], &right[..slen]);
                        }
                    }
                    i += p;
                }
                self.data_present[target] = true;
                self.data_count_present += 1;
                self.recovered_shards += 1;
            }
        }
    }

    fn is_complete(&self) -> bool {
        self.data_count_present == self.data_shards
    }

    fn finalize(mut self, frame_id: u32) -> ReassembledFrame {
        self.data_buf.truncate(self.original_frame_len);
        ReassembledFrame {
            frame_id,
            codec: self.codec,
            frame_flags: self.frame_flags,
            width: self.width,
            height: self.height,
            capture_ts_us: self.capture_ts_us,
            recovered_shards: self.recovered_shards,
            bytes: self.data_buf,
        }
    }
}

/// Bounded in-flight video frame reassembler with adaptive jitter/reorder tolerance,
/// 0ms FEC recovery, and 1-RTT selective NACK retransmission scheduling.
///
/// - On clean ordered links: delivers completed frames in **0ms** with zero buffering delay.
/// - On jittery/lossy links: holds newer frames briefly while an earlier reference frame
///   recovers via out-of-order arrival or NACK, eliminating false drops and IDR storms!
pub struct FecFrameAssembler {
    max_in_flight: usize,
    highest_delivered_frame: u32,
    highest_frame_seen: u32,
    rtt_ms: u32,
    frames: BTreeMap<u32, PartialFrame>,
    ready_frames: BTreeMap<u32, ReassembledFrame>,
    pub dropped_frames: u64,
    pub dropped_keyframes: u64,
    pub total_recovered_shards: u64,
    pub total_nacks_sent: u64,
    pub nack_recovered_frames: u64,
}

impl FecFrameAssembler {
    pub fn new(max_in_flight: usize) -> Self {
        Self {
            max_in_flight: max_in_flight.max(4),
            highest_delivered_frame: 0,
            highest_frame_seen: 0,
            rtt_ms: 20,
            frames: BTreeMap::new(),
            ready_frames: BTreeMap::new(),
            dropped_frames: 0,
            dropped_keyframes: 0,
            total_recovered_shards: 0,
            total_nacks_sent: 0,
            nack_recovered_frames: 0,
        }
    }

    /// Updates smoothed RTT (in milliseconds) to scale reorder grace window & NACK cadence dynamically.
    pub fn set_rtt_ms(&mut self, rtt_ms: u32) {
        self.rtt_ms = rtt_ms.clamp(4, 1000);
    }

    fn reorder_grace(&self, is_keyframe: bool) -> Duration {
        let clamped = if is_keyframe {
            (u64::from(self.rtt_ms) * 2 + 80).clamp(100, 900)
        } else {
            (u64::from(self.rtt_ms) + 50).clamp(50, 450)
        };
        Duration::from_millis(clamped)
    }

    fn nack_interval(&self) -> Duration {
        // Never fire duplicate NACK rounds before 1 full RTT has elapsed for the previous reply!
        Duration::from_millis(u64::from(self.rtt_ms.saturating_add(25)).clamp(25, 350))
    }

    fn effective_max_in_flight(&self) -> usize {
        // Scale in-flight frame budget with RTT (~65 fps * 1.5 RTT) so high-RTT links (e.g. 270ms)
        // never overflow and prematurely evict an IDR keyframe waiting for its 1-RTT NACK reply!
        let rtt_budget = ((self.rtt_ms as usize) * 100 / 1000).clamp(12, 56);
        self.max_in_flight.max(rtt_budget)
    }

    fn evict_older_than(&mut self, cutoff_fid: u32, include_keyframes: bool, count_as_drop: bool) {
        let stale: Vec<u32> = self
            .frames
            .iter()
            .filter(|(&fid, pf)| fid < cutoff_fid && (include_keyframes || !pf.is_keyframe()))
            .map(|(&fid, _)| fid)
            .collect();
        for fid in stale {
            if let Some(pf) = self.frames.remove(&fid) {
                if count_as_drop {
                    self.dropped_frames += 1;
                    if pf.is_keyframe() {
                        self.dropped_keyframes += 1;
                    }
                }
            }
        }
        let stale_ready: Vec<u32> = self
            .ready_frames
            .keys()
            .copied()
            .filter(|&fid| fid < cutoff_fid)
            .collect();
        for fid in stale_ready {
            self.ready_frames.remove(&fid);
        }
    }

    pub fn push_shard(
        &mut self,
        hdr: &VideoShardHeader,
        payload: &[u8],
    ) -> Result<Option<ReassembledFrame>, ProtoError> {
        self.push_shard_at(hdr, payload, Instant::now())
    }

    pub fn push_shard_at(
        &mut self,
        hdr: &VideoShardHeader,
        payload: &[u8],
        now: Instant,
    ) -> Result<Option<ReassembledFrame>, ProtoError> {
        if (hdr.frame_id <= self.highest_delivered_frame && self.highest_delivered_frame > 0)
            || self.ready_frames.contains_key(&hdr.frame_id)
        {
            return Ok(None);
        }
        if hdr.frame_id > self.highest_frame_seen {
            self.highest_frame_seen = hdr.frame_id;
        }
        let entry = match self.frames.entry(hdr.frame_id) {
            std::collections::btree_map::Entry::Occupied(o) => o.into_mut(),
            std::collections::btree_map::Entry::Vacant(v) => {
                let pf = PartialFrame::new(hdr, payload.len(), now)?;
                v.insert(pf)
            }
        };
        entry.insert(hdr, payload, now)?;

        if entry.is_complete() {
            let pf = self.frames.remove(&hdr.frame_id).unwrap();
            let used_nack = pf.nack_rounds > 0;
            let completed = pf.finalize(hdr.frame_id);
            self.total_recovered_shards += u64::from(completed.recovered_shards);
            if used_nack {
                self.nack_recovered_frames += 1;
            }
            let completed_is_kf = (completed.frame_flags & crate::frame_flags::KEYFRAME) != 0;

            // Keyframes are self-contained: deliver immediately in 0ms and sweep obsolete older partials
            // without falsely incrementing dropped_frames (prevents spurious back-to-back PLI cascades!).
            if completed_is_kf {
                self.evict_older_than(hdr.frame_id, true, false);
                self.highest_delivered_frame = hdr.frame_id;
                return Ok(Some(completed));
            }

            // Fast 0ms path: if NO earlier incomplete frame is waiting, deliver immediately!
            let has_older_incomplete = self.frames.keys().next().is_some_and(|&min_fid| min_fid < hdr.frame_id);
            if !has_older_incomplete && self.ready_frames.is_empty() {
                self.highest_delivered_frame = hdr.frame_id;
                return Ok(Some(completed));
            }

            // Reorder/NACK protection: hold this completed P-frame briefly so an earlier reference frame
            // arriving 5–60ms late (or recovering via 1-RTT NACK) isn't prematurely slaughtered!
            self.ready_frames.insert(hdr.frame_id, completed);
            self.enforce_max_in_flight();
            return Ok(self.pop_next_in_order());
        }

        self.enforce_max_in_flight();
        Ok(self.pop_next_in_order())
    }

    fn enforce_max_in_flight(&mut self) {
        // Enforce bounded memory without letting subsequent P-frames evict a keyframe
        // that is still actively waiting for its 1-RTT NACK recovery!
        let max_in_flight = self.effective_max_in_flight();
        while self.frames.len() + self.ready_frames.len() > max_in_flight {
            let oldest_is_kf = self
                .frames
                .iter()
                .next()
                .is_some_and(|(_, pf)| pf.is_keyframe());
            if oldest_is_kf {
                // Evict the oldest non-keyframe partial first (or oldest queued ready P-frame)
                // so a 270ms-RTT IDR keyframe is never murdered by 15 subsequent P-frames!
                if let Some((&non_kf_id, _)) = self.frames.iter().find(|(_, pf)| !pf.is_keyframe()) {
                    self.frames.remove(&non_kf_id);
                    self.dropped_frames += 1;
                    continue;
                }
                if let Some((&oldest_ready_id, _)) = self.ready_frames.iter().next() {
                    self.ready_frames.remove(&oldest_ready_id);
                    self.dropped_frames += 1;
                    continue;
                }
            }
            if let Some((&oldest_id, _)) = self.frames.iter().next() {
                if let Some(pf) = self.frames.remove(&oldest_id) {
                    self.dropped_frames += 1;
                    if pf.is_keyframe() {
                        self.dropped_keyframes += 1;
                    }
                }
            } else if let Some((&oldest_ready_id, _)) = self.ready_frames.iter().next() {
                self.ready_frames.remove(&oldest_ready_id);
                self.dropped_frames += 1;
            } else {
                break;
            }
        }
    }

    fn pop_next_in_order(&mut self) -> Option<ReassembledFrame> {
        let oldest_incomplete = self.frames.keys().next().copied();
        let next_ready = self.ready_frames.keys().next().copied()?;
        if oldest_incomplete.is_none_or(|inc| next_ready < inc) {
            let frame = self.ready_frames.remove(&next_ready)?;
            self.highest_delivered_frame = self.highest_delivered_frame.max(frame.frame_id);
            Some(frame)
        } else {
            None
        }
    }

    /// Evicts any incomplete partial frames whose reorder/NACK grace window expired and
    /// drains all newly unblocked complete frames in strict `frame_id` order.
    pub fn drain_ready(&mut self, now: Instant) -> Vec<ReassembledFrame> {
        let expired: Vec<u32> = self
            .frames
            .iter()
            .filter(|(_, pf)| {
                let age = now.saturating_duration_since(pf.first_seen);
                let idle = now.saturating_duration_since(pf.last_shard_at);
                let hard_cap = if pf.is_keyframe() {
                    Duration::from_millis((u64::from(self.rtt_ms) * 3 + 120).clamp(300, 1200))
                } else {
                    Duration::from_millis((u64::from(self.rtt_ms) * 2 + 80).clamp(180, 650))
                };
                age >= hard_cap
                    || (age >= self.reorder_grace(pf.is_keyframe()) && idle >= Duration::from_millis(20))
            })
            .map(|(&fid, _)| fid)
            .collect();
        for fid in expired {
            if let Some(pf) = self.frames.remove(&fid) {
                self.dropped_frames += 1;
                if pf.is_keyframe() {
                    self.dropped_keyframes += 1;
                }
            }
        }
        let mut out = Vec::new();
        while let Some(frame) = self.pop_next_in_order() {
            out.push(frame);
        }
        out
    }

    /// Generates targeted 1-RTT `NackPacket` retransmission requests for genuinely missing shards
    /// without falsely firing while a large frame is still actively being paced across the wire!
    pub fn poll_nacks(&mut self, now: Instant) -> Vec<NackPacket> {
        let interval = self.nack_interval();
        let highest_seen = self.highest_frame_seen;
        let mut nacks = Vec::new();
        for (&fid, pf) in &mut self.frames {
            if pf.nack_rounds >= 3 {
                continue;
            }
            if let Some(last) = pf.last_nack_at {
                if now.saturating_duration_since(last) < interval {
                    continue;
                }
            }
            let idle = now.saturating_duration_since(pf.last_shard_at);
            let newer_frame_arrived = highest_seen > fid;
            let gap_confirmed = pf
                .first_gap_at
                .is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_millis(10));
            let next_frame_gap = newer_frame_arrived && idle >= Duration::from_millis(8);
            let tail_stalled = idle >= Duration::from_millis(32);

            if !gap_confirmed && !next_frame_gap && !tail_stalled {
                continue;
            }
            // Only request tail shards beyond `highest_shard_seen` if host moved on to a newer frame
            // OR the current frame went completely silent for >= 32ms (zero spurious NACKs during pacing!).
            let up_to_end = next_frame_gap || tail_stalled;
            let missing = pf.missing_data_shards(up_to_end);
            if !missing.is_empty() {
                pf.last_nack_at = Some(now);
                pf.nack_rounds = pf.nack_rounds.saturating_add(1);
                self.total_nacks_sent += 1;
                nacks.push(NackPacket {
                    frame_id: fid,
                    missing_shards: missing,
                });
            }
        }
        nacks
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame_flags;

    #[test]
    fn striped_fec_recovers_consecutive_burst_packet_loss() {
        let frame_data: Vec<u8> = (0..11_500u32).map(|i| ((i * 31 + 7) & 0xff) as u8).collect();
        // ~11 data shards, 30% parity -> 4 parity shards -> recovers ANY burst of 4 adjacent dropped packets!
        let shards = encode_frame_shards(
            7,
            VideoCodec::Hevc,
            frame_flags::KEYFRAME | frame_flags::CURSOR_SEPARATED,
            2560,
            1440,
            123_456,
            &frame_data,
            1024,
            300,
        );
        let k = shards[0].header.data_shards;
        let p = shards[0].header.parity_shards;
        assert!(k >= 10 && p >= 3, "expected >=10 data and >=3 parity shards, got k={k} p={p}");

        let mut asm = FecFrameAssembler::new(4);
        let mut recovered = None;
        // Drop 3 consecutive adjacent data shards (indices 3, 4, 5) — simulating a real Wi-Fi burst!
        for shard in shards {
            if matches!(shard.header.shard_idx, 3..=5) {
                continue;
            }
            if let Some(frame) = asm.push_shard(&shard.header, &shard.payload).unwrap() {
                recovered = Some(frame);
                break;
            }
        }
        let frame = recovered.expect("FEC must reconstruct frame despite 3 consecutive dropped packets");
        assert_eq!(frame.bytes, frame_data);
        assert_eq!(frame.recovered_shards, 3);
        assert_eq!(frame.width, 2560);
        assert_eq!(frame.height, 1440);
        assert_ne!(frame.frame_flags & frame_flags::CURSOR_SEPARATED, 0);
    }

    #[test]
    fn reorder_and_nack_recovers_heavy_burst_loss_with_zero_dropped_frames() {
        let f1_data: Vec<u8> = (0..12_288u32).map(|i| ((i * 17 + 3) & 0xff) as u8).collect();
        let f2_data: Vec<u8> = (0..4_096u32).map(|i| ((i * 29 + 11) & 0xff) as u8).collect();
        // Frame #1 has 12 data shards + 2 parity shards (150 permille -> burst > 2 exceeds FEC!)
        let shards1 = encode_frame_shards(1, VideoCodec::Hevc, frame_flags::CURSOR_SEPARATED, 1920, 1080, 1000, &f1_data, 1024, 150);
        let shards2 = encode_frame_shards(2, VideoCodec::Hevc, frame_flags::CURSOR_SEPARATED, 1920, 1080, 2000, &f2_data, 1024, 150);

        let mut asm = FecFrameAssembler::new(12);
        asm.set_rtt_ms(25);
        let t0 = Instant::now();

        // Simulate severe fluctuation: drop 5 shards from frame #1 (indices 2..=6) AND frame #2 arrives FIRST!
        let mut dropped_shards = Vec::new();
        for s in &shards1 {
            if matches!(s.header.shard_idx, 2..=6) {
                dropped_shards.push(s.clone());
                continue;
            }
            let _ = asm.push_shard_at(&s.header, &s.payload, t0).unwrap();
        }
        for s in &shards2 {
            let res = asm.push_shard_at(&s.header, &s.payload, t0 + Duration::from_millis(5)).unwrap();
            // Frame #2 MUST be held briefly (not prematurely slaughtering frame #1!)
            assert!(res.is_none(), "frame #2 must wait within reorder grace for frame #1");
        }
        assert_eq!(asm.dropped_frames, 0, "frame #1 must NOT be prematurely dropped on slight reorder");

        // 12ms later, poll_nacks MUST emit a targeted NACK for frame #1's missing shards
        let nacks = asm.poll_nacks(t0 + Duration::from_millis(12));
        assert_eq!(nacks.len(), 1);
        assert_eq!(nacks[0].frame_id, 1);
        assert!(nacks[0].missing_shards.len() >= 3);

        // Retransmit the NACK'd shards 20ms later -> BOTH frame #1 and frame #2 deliver in strict order with 0 drops!
        let mut delivered = Vec::new();
        for s in dropped_shards {
            if let Some(f) = asm.push_shard_at(&s.header, &s.payload, t0 + Duration::from_millis(32)).unwrap() {
                delivered.push(f);
            }
        }
        delivered.extend(asm.drain_ready(t0 + Duration::from_millis(33)));
        assert_eq!(delivered.len(), 2, "both frame #1 and queued frame #2 must deliver in order");
        assert_eq!(delivered[0].frame_id, 1);
        assert_eq!(delivered[0].bytes, f1_data);
        assert_eq!(delivered[1].frame_id, 2);
        assert_eq!(delivered[1].bytes, f2_data);
        assert_eq!(asm.dropped_frames, 0);
        assert_eq!(asm.nack_recovered_frames, 1);
    }

    #[test]
    fn paced_large_frame_without_loss_emits_zero_spurious_nacks() {
        let frame_data: Vec<u8> = (0..45_000u32).map(|i| ((i * 19 + 5) & 0xff) as u8).collect();
        let shards = encode_frame_shards(
            1,
            VideoCodec::Hevc,
            frame_flags::KEYFRAME,
            2560,
            1440,
            1000,
            &frame_data,
            1024,
            120,
        );
        let mut asm = FecFrameAssembler::new(12);
        let t0 = Instant::now();
        let mut delivered = None;

        // Deliver all ~50 shards smoothly over 50ms (1ms per shard) with zero loss!
        for (idx, s) in shards.iter().enumerate() {
            let now = t0 + Duration::from_millis(idx as u64);
            if let Some(f) = asm.push_shard_at(&s.header, &s.payload, now).unwrap() {
                delivered = Some(f);
            }
            let nacks = asm.poll_nacks(now);
            assert!(
                nacks.is_empty(),
                "actively paced lossless frame must emit 0 spurious NACKs (fired at shard {idx})"
            );
        }
        let f = delivered.expect("frame must complete cleanly");
        assert_eq!(f.bytes, frame_data);
        assert_eq!(asm.total_nacks_sent, 0);
        assert_eq!(asm.nack_recovered_frames, 0);
        assert_eq!(asm.dropped_frames, 0);
    }

    #[test]
    fn high_rtt_270ms_keyframe_nack_recovers_without_premature_drop() {
        // Reproduces real 270ms RTT Mesh/WAN link: a 2560x1440 IDR keyframe loses a burst of
        // shards exceeding FEC. A 1-RTT NACK emitted at t+15ms cannot return until t+310ms.
        // FecFrameAssembler MUST NOT evict the keyframe before the 1-RTT NACK reply arrives!
        let kf_data: Vec<u8> = (0..45_000u32).map(|i| ((i * 53 + 19) & 0xff) as u8).collect();
        let shards = encode_frame_shards(
            1,
            VideoCodec::Hevc,
            frame_flags::KEYFRAME | frame_flags::CURSOR_SEPARATED,
            2560,
            1440,
            10_000,
            &kf_data,
            1140,
            180,
        );
        let mut asm = FecFrameAssembler::new(12);
        asm.set_rtt_ms(270);
        let t0 = Instant::now();

        let mut lost = Vec::new();
        for s in &shards {
            // Drop 10 consecutive data shards (indices 5..=14) so FEC alone cannot recover.
            if matches!(s.header.shard_idx, 5..=14) {
                lost.push(s.clone());
                continue;
            }
            let _ = asm
                .push_shard_at(&s.header, &s.payload, t0 + Duration::from_millis(2))
                .unwrap();
        }
        // First NACK fires once the gap is confirmed (~15ms)
        let nacks1 = asm.poll_nacks(t0 + Duration::from_millis(15));
        assert_eq!(nacks1.len(), 1, "must emit initial 1-RTT NACK for missing keyframe shards");

        // Must NOT spam a 2nd NACK before 1 full 270ms RTT has elapsed!
        assert!(
            asm.poll_nacks(t0 + Duration::from_millis(120)).is_empty(),
            "must not spam duplicate NACKs inside a single 270ms RTT"
        );

        // At t+230ms and t+290ms (while 270ms NACK reply is still in flight), keyframe MUST survive!
        let _ = asm.drain_ready(t0 + Duration::from_millis(230));
        let _ = asm.drain_ready(t0 + Duration::from_millis(290));
        assert_eq!(
            asm.dropped_keyframes, 0,
            "keyframe must not be evicted before 270ms NACK reply returns"
        );

        // NACK retransmission arrives at t+310ms (~1 RTT after NACK) -> frame completes cleanly!
        let mut recovered = None;
        for s in &lost {
            if let Some(f) = asm
                .push_shard_at(&s.header, &s.payload, t0 + Duration::from_millis(310))
                .unwrap()
            {
                recovered = Some(f);
            }
        }
        let frame = recovered.expect("270ms RTT keyframe must complete upon NACK arrival");
        assert_eq!(frame.bytes, kf_data);
        assert_eq!(asm.dropped_keyframes, 0);
        assert_eq!(asm.nack_recovered_frames, 1);
    }

    #[test]
    fn high_rtt_270ms_keyframe_survives_20_subsequent_pframes_during_nack() {
        // Real 60fps @ 270ms RTT: while Frame #1 (IDR) waits 300ms for its NACK reply,
        // ~18-20 subsequent P-frames arrive. FecFrameAssembler::new(12) MUST NOT let those
        // P-frames evict Frame #1 before its NACK reply returns!
        let kf_data: Vec<u8> = (0..45_000u32).map(|i| ((i * 37 + 13) & 0xff) as u8).collect();
        let pf_data: Vec<u8> = (0..4_000u32).map(|i| ((i * 11 + 5) & 0xff) as u8).collect();
        let kf_shards = encode_frame_shards(
            1,
            VideoCodec::Hevc,
            frame_flags::KEYFRAME | frame_flags::CURSOR_SEPARATED,
            2560,
            1440,
            1000,
            &kf_data,
            1024,
            200,
        );
        let mut asm = FecFrameAssembler::new(12);
        asm.set_rtt_ms(270);
        let t0 = Instant::now();

        let mut lost = Vec::new();
        for s in &kf_shards {
            if matches!(s.header.shard_idx, 4..=15) {
                lost.push(s.clone());
                continue;
            }
            let _ = asm.push_shard_at(&s.header, &s.payload, t0).unwrap();
        }
        assert_eq!(asm.poll_nacks(t0 + Duration::from_millis(16)).len(), 1);

        // Stream 20 subsequent complete P-frames over the next 300ms (15ms each)
        for fid in 2..=21u32 {
            let p_shards = encode_frame_shards(
                fid,
                VideoCodec::Hevc,
                frame_flags::CURSOR_SEPARATED,
                2560,
                1440,
                1000 + u64::from(fid) * 16_000,
                &pf_data,
                1024,
                100,
            );
            let ts = t0 + Duration::from_millis(u64::from(fid - 1) * 15);
            for s in &p_shards {
                let _ = asm.push_shard_at(&s.header, &s.payload, ts).unwrap();
            }
            let _ = asm.drain_ready(ts);
        }

        // At t0+310ms, NACK reply for Frame #1 arrives -> Frame #1 MUST still be alive and assemble!
        let mut delivered = None;
        for s in &lost {
            if let Some(f) = asm
                .push_shard_at(&s.header, &s.payload, t0 + Duration::from_millis(310))
                .unwrap()
            {
                delivered = Some(f);
            }
        }
        let kf = delivered.expect("IDR keyframe must survive 20 P-frames during 270ms RTT NACK");
        assert_eq!(kf.frame_id, 1);
        assert_eq!(kf.bytes, kf_data);
        assert_eq!(asm.dropped_keyframes, 0);
    }
}
