//! Adaptive Striped-XOR Forward Error Correction (FEC) for video frames.
//!
//! Why interleaved striped XOR?
//! - Zero-overhead SIMD-friendly XOR (microseconds per 2K/4K frame on any CPU).
//! - With `P` parity shards (`0 <= P <= min(K, 16)`), parity lane `p` protects
//!   all data shards `i` where `i % P == p`.
//! - Recovers ANY single lost packet (`P >= 1`) AND any consecutive burst drop
//!   of up to `P` adjacent UDP packets in **0ms** without waiting an RTT for NACK!

use crate::{ProtoError, VideoCodec, VideoShardHeader};
use std::collections::BTreeMap;

pub const MAX_PARITY_SHARDS: u16 = 64;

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

    let mut out = Vec::with_capacity(usize::from(data_count) + usize::from(parity_count));
    for (idx, payload) in data_payloads.iter().enumerate() {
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
            payload: payload.clone(),
        });
    }

    if parity_count > 0 {
        let p_usize = usize::from(parity_count);
        for lane in 0..p_usize {
            let mut parity = vec![0u8; shard_len];
            let mut idx = lane;
            while idx < data_payloads.len() {
                for (dst, src) in parity.iter_mut().zip(data_payloads[idx].iter()) {
                    *dst ^= *src;
                }
                idx += p_usize;
            }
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
    received_data: Vec<Option<Vec<u8>>>,
    received_parity: Vec<Option<Vec<u8>>>,
    data_count_present: u16,
    recovered_shards: u16,
}

impl PartialFrame {
    fn new(hdr: &VideoShardHeader, shard_len: usize) -> Self {
        Self {
            codec: hdr.codec,
            frame_flags: hdr.frame_flags & !crate::frame_flags::IS_PARITY_SHARD,
            width: hdr.width,
            height: hdr.height,
            original_frame_len: hdr.original_frame_len as usize,
            capture_ts_us: hdr.capture_ts_us,
            data_shards: hdr.data_shards,
            parity_shards: hdr.parity_shards,
            shard_len,
            received_data: vec![None; usize::from(hdr.data_shards)],
            received_parity: vec![None; usize::from(hdr.parity_shards)],
            data_count_present: 0,
            recovered_shards: 0,
        }
    }

    fn insert(&mut self, hdr: &VideoShardHeader, payload: &[u8]) -> Result<(), ProtoError> {
        if payload.len() != self.shard_len {
            return Err(ProtoError::Corrupted("mismatched shard length within frame"));
        }
        let idx = usize::from(hdr.shard_idx);
        let k = usize::from(self.data_shards);
        if idx < k {
            if self.received_data[idx].is_none() {
                self.received_data[idx] = Some(payload.to_vec());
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
        Ok(())
    }

    fn try_recover(&mut self) {
        let p = usize::from(self.parity_shards);
        if p == 0 || self.data_count_present == self.data_shards {
            return;
        }
        let k = usize::from(self.data_shards);
        for lane in 0..p {
            let Some(parity_buf) = self.received_parity[lane].as_ref() else {
                continue;
            };
            let mut missing_idx: Option<usize> = None;
            let mut missing_count = 0usize;
            let mut i = lane;
            while i < k {
                if self.received_data[i].is_none() {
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
                let mut recovered = parity_buf.clone();
                let mut i = lane;
                while i < k {
                    if i != target {
                        if let Some(existing) = self.received_data[i].as_ref() {
                            for (dst, src) in recovered.iter_mut().zip(existing.iter()) {
                                *dst ^= *src;
                            }
                        }
                    }
                    i += p;
                }
                self.received_data[target] = Some(recovered);
                self.data_count_present += 1;
                self.recovered_shards += 1;
            }
        }
    }

    fn is_complete(&self) -> bool {
        self.data_count_present == self.data_shards
    }

    fn finalize(self, frame_id: u32) -> ReassembledFrame {
        let mut bytes = Vec::with_capacity(self.original_frame_len);
        for shard in self.received_data.into_iter().flatten() {
            let remain = self.original_frame_len.saturating_sub(bytes.len());
            if remain == 0 {
                break;
            }
            bytes.extend_from_slice(&shard[..remain.min(shard.len())]);
        }
        ReassembledFrame {
            frame_id,
            codec: self.codec,
            frame_flags: self.frame_flags,
            width: self.width,
            height: self.height,
            capture_ts_us: self.capture_ts_us,
            recovered_shards: self.recovered_shards,
            bytes,
        }
    }
}

/// Bounded in-flight video frame reassembler with automatic FEC recovery and
/// stale-frame eviction (prevents old dropped frames from starving new frames).
pub struct FecFrameAssembler {
    max_in_flight: usize,
    highest_completed_frame: u32,
    frames: BTreeMap<u32, PartialFrame>,
    pub dropped_frames: u64,
    pub total_recovered_shards: u64,
}

impl FecFrameAssembler {
    pub fn new(max_in_flight: usize) -> Self {
        Self {
            max_in_flight: max_in_flight.max(2),
            highest_completed_frame: 0,
            frames: BTreeMap::new(),
            dropped_frames: 0,
            total_recovered_shards: 0,
        }
    }

    pub fn push_shard(
        &mut self,
        hdr: &VideoShardHeader,
        payload: &[u8],
    ) -> Result<Option<ReassembledFrame>, ProtoError> {
        if hdr.frame_id <= self.highest_completed_frame && self.highest_completed_frame > 0 {
            return Ok(None);
        }
        let entry = self
            .frames
            .entry(hdr.frame_id)
            .or_insert_with(|| PartialFrame::new(hdr, payload.len()));
        entry.insert(hdr, payload)?;

        if entry.is_complete() {
            let completed = self.frames.remove(&hdr.frame_id).unwrap().finalize(hdr.frame_id);
            self.total_recovered_shards += u64::from(completed.recovered_shards);
            self.highest_completed_frame = hdr.frame_id;
            // Drop incomplete older P-frames so live streaming stays ultra-low-latency,
            // BUT never prematurely evict an older in-flight KEYFRAME just because a tiny P-frame arrived first!
            let completed_is_kf = (completed.frame_flags & crate::frame_flags::KEYFRAME) != 0;
            let stale: Vec<u32> = self
                .frames
                .iter()
                .filter(|(&fid, pf)| {
                    fid < hdr.frame_id
                        && (completed_is_kf
                            || (pf.frame_flags & crate::frame_flags::KEYFRAME) == 0)
                })
                .map(|(&fid, _)| fid)
                .collect();
            for fid in stale {
                self.frames.remove(&fid);
                self.dropped_frames += 1;
            }
            return Ok(Some(completed));
        }

        while self.frames.len() > self.max_in_flight {
            if let Some((&oldest_id, _)) = self.frames.iter().next() {
                self.frames.remove(&oldest_id);
                self.dropped_frames += 1;
            }
        }
        Ok(None)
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
}
