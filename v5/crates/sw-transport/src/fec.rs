//! Video frame FEC sharding, 48-frame NACK shard ring cache, route-aware pacing,
//! and receiver-side loss/queuing-delay telemetry (`ReceiverTelemetry`).

use crate::{EncryptedUdpSession, RouteMode};
use anyhow::Result;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use sw_proto::{
    fec::encode_frame_shards, FeedbackReport, NackPacket, PacketKind, VideoCodec,
    DEFAULT_MAX_SHARD_PAYLOAD,
};

/// Cached encrypted/framed shard list for one video frame (`(shard_idx, body)`).
type CachedFrameShards = Arc<Vec<(u16, Vec<u8>)>>;

/// Bounded ring buffer of recently transmitted video shards so the host can answer
/// client `PacketKind::Nack` requests in <0.1ms (1-RTT recovery without huge IDR keyframes!).
/// Also pins the latest keyframe until a newer keyframe arrives so high-RTT (250–600ms)
/// clients never suffer a NACK cache miss even after 30+ subsequent P-frames.
pub(crate) struct FrameShardCache {
    max_frames: usize,
    order: VecDeque<u32>,
    frames: HashMap<u32, CachedFrameShards>,
    pinned_keyframe: Option<(u32, CachedFrameShards)>,
}

impl FrameShardCache {
    pub(crate) fn new(max_frames: usize) -> Self {
        Self {
            max_frames: max_frames.max(4),
            order: VecDeque::with_capacity(max_frames + 1),
            frames: HashMap::with_capacity(max_frames + 1),
            pinned_keyframe: None,
        }
    }

    pub(crate) fn insert_frame(&mut self, frame_id: u32, is_keyframe: bool, shards: CachedFrameShards) {
        if is_keyframe {
            self.pinned_keyframe = Some((frame_id, Arc::clone(&shards)));
        }
        if self.frames.insert(frame_id, shards).is_none() {
            self.order.push_back(frame_id);
        }
        while self.order.len() > self.max_frames {
            if let Some(old_id) = self.order.pop_front() {
                self.frames.remove(&old_id);
            }
        }
    }

    pub(crate) fn lookup(&self, frame_id: u32, shard_indices: &[u16]) -> Vec<(u16, Vec<u8>)> {
        let shards = match self.frames.get(&frame_id) {
            Some(s) => s,
            None => match &self.pinned_keyframe {
                Some((kf_id, s)) if *kf_id == frame_id => s,
                _ => return Vec::new(),
            },
        };
        let mut out = Vec::with_capacity(shard_indices.len());
        for &idx in shard_indices {
            if let Some((flags, bytes)) = shards.get(usize::from(idx)) {
                out.push((*flags, bytes.clone()));
            }
        }
        out
    }
}

impl EncryptedUdpSession {
    /// Packetizes a video frame with adaptive striped FEC and sends all shards using
    /// default pacing (24 Mbps ceiling). Prefer `send_video_frame_paced` when driving live ABR.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_video_frame(
        &self,
        frame_id: u32,
        codec: VideoCodec,
        frame_flags: u16,
        width: u16,
        height: u16,
        capture_ts_us: u64,
        frame_bytes: &[u8],
        fec_ratio_permille: u16,
    ) -> Result<usize> {
        self.send_video_frame_paced(
            frame_id,
            codec,
            frame_flags,
            width,
            height,
            capture_ts_us,
            frame_bytes,
            fec_ratio_permille,
            24_000,
        )
        .await
    }

    /// Packetizes a video frame with adaptive striped FEC, caches all shards for instant 1-RTT
    /// `PacketKind::Nack` retransmission, and paces every packet strictly according to the live
    /// ABR target bitrate (eliminating router/Wi-Fi queue overflow & 24ms cliff-drop bursts!).
    #[allow(clippy::too_many_arguments)]
    pub async fn send_video_frame_paced(
        &self,
        frame_id: u32,
        codec: VideoCodec,
        frame_flags: u16,
        width: u16,
        height: u16,
        capture_ts_us: u64,
        frame_bytes: &[u8],
        fec_ratio_permille: u16,
        pacing_bitrate_kbps: u32,
    ) -> Result<usize> {
        // Path-MTU-safe adaptive shard payload size:
        // - True low-latency LAN (`DirectLan` AND RTT < 35ms): 1140B payload (~1230B wire) for peak efficiency.
        // - High-RTT Mesh/VPN (`RTT >= 35ms`), PublicP2P, or PublicRelay: 1024B payload (~1126B outer IP+UDP+SWR5+AEAD),
        //   guaranteed fragmentation-free through WireGuard / EasyTier / Tailscale / IPsec / PPPoE / 4G/5G 1280-byte tunnels!
        let live_rtt_ms = self.estimated_rtt_ms.load(Ordering::Relaxed);
        let use_fast_lan_pacing = self.route_mode == RouteMode::DirectLan && live_rtt_ms < 35;
        let max_shard_payload = if use_fast_lan_pacing {
            DEFAULT_MAX_SHARD_PAYLOAD
        } else {
            1024
        };

        let shards = encode_frame_shards(
            frame_id,
            codec,
            frame_flags,
            width,
            height,
            capture_ts_us,
            frame_bytes,
            max_shard_payload,
            fec_ratio_permille,
        );
        let count = shards.len();
        let mut cached_shards: Vec<(u16, Vec<u8>)> = Vec::with_capacity(count);
        for shard in shards {
            let mut payload = Vec::with_capacity(sw_proto::VideoShardHeader::ENCODED_LEN + shard.payload.len());
            shard.header.encode(&mut payload);
            payload.extend_from_slice(&shard.payload);
            cached_shards.push((shard.header.frame_flags, payload));
        }

        let is_kf = (frame_flags & sw_proto::frame_flags::KEYFRAME) != 0;
        let cached_shards = Arc::new(cached_shards);

        // Store in the 48-frame ring cache + pinned keyframe slot via Arc (zero deep clone!)
        // BEFORE pacing finishes so early AND high-RTT (270ms+) NACKs hit immediately!
        if let Ok(mut cache) = self.shard_cache.lock() {
            cache.insert_frame(frame_id, is_kf, Arc::clone(&cached_shards));
        }

        // Route- and RTT-aware dynamic token-bucket pacing:
        // - True low-latency LAN (`DirectLan` AND RTT < 35ms): gigabit links fly unthrottled for
        //   normal frames; only pace giant >28-shard bursts (>=60 Mbps).
        // - High-RTT private Mesh/VPN (`DirectLan` with RTT >= 35ms) OR PublicP2P / PublicRelay:
        //   smooth at ~2.0x live ABR bitrate with 2-shard micro-batches on weak/high-RTT links and
        //   up to 120ms keyframe budget so IDR tails NEVER burst-dump into router/VPN queues!
        let (pace_enabled, batch_shards, pace_kbps, max_budget_us) = if use_fast_lan_pacing {
            (
                count > 28,
                6usize,
                (u64::from(pacing_bitrate_kbps.max(20_000)) * 3).clamp(60_000, 120_000),
                if is_kf { 22_000u64 } else { 14_000u64 },
            )
        } else {
            let target_pace = if pacing_bitrate_kbps < 4_500 {
                (u64::from(pacing_bitrate_kbps.max(800)) * 20 / 10).clamp(3_200, 9_000)
            } else {
                (u64::from(pacing_bitrate_kbps) * 20 / 10).clamp(9_000, 50_000)
            };
            let batch = if pacing_bitrate_kbps < 8_000 || live_rtt_ms >= 60 {
                2usize
            } else {
                4usize
            };
            (
                count > 6,
                batch,
                target_pace,
                if is_kf { 120_000u64 } else { 32_000u64 },
            )
        };
        let frame_start = Instant::now();
        let mut bytes_sent: u64 = 0;
        let mut wire_buf = Vec::with_capacity(DEFAULT_MAX_SHARD_PAYLOAD + 128);

        for (idx, (flags, payload)) in cached_shards.iter().enumerate() {
            self.send_packet_into(PacketKind::VideoShard, *flags, payload, &mut wire_buf)
                .await?;
            bytes_sent = bytes_sent.saturating_add(payload.len() as u64 + 64);

            if pace_enabled && (idx + 1) % batch_shards == 0 && idx + 1 < count {
                let elapsed_us = frame_start.elapsed().as_micros() as u64;
                if elapsed_us < max_budget_us {
                    let ideal_us = (bytes_sent * 8_000) / pace_kbps;
                    if ideal_us > elapsed_us + 1_200 {
                        let sleep_ms = ((ideal_us - elapsed_us) / 1000).clamp(1, 3);
                        tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                    }
                }
            }
        }
        Ok(count)
    }

    /// Answers a client `NackPacket` immediately (<0.1ms lookup) from the 48-frame shard ring cache,
    /// selectively retransmitting ONLY the lost shards instead of triggering a giant IDR keyframe!
    pub async fn retransmit_nack(&self, nack: &NackPacket) -> Result<usize> {
        let to_send = self
            .shard_cache
            .lock()
            .map(|c| c.lookup(nack.frame_id, &nack.missing_shards))
            .unwrap_or_default();
        let sent = to_send.len();
        let live_rtt_ms = self.estimated_rtt_ms.load(Ordering::Relaxed);
        let pace_batch = if self.route_mode == RouteMode::DirectLan && live_rtt_ms < 35 {
            6usize
        } else {
            3usize
        };
        let mut wire_buf = Vec::with_capacity(DEFAULT_MAX_SHARD_PAYLOAD + 128);
        for (idx, (flags, payload)) in to_send.into_iter().enumerate() {
            self.send_packet_into(PacketKind::VideoShard, flags, &payload, &mut wire_buf)
                .await?;
            if (idx + 1) % pace_batch == 0 && idx + 1 < sent {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        Ok(sent)
    }
}

/// Reorder grace threshold (packets) before declaring a sequence gap genuinely lost.
/// Prevents harmless Wi-Fi / Mesh VPN out-of-order deliveries straddling 100ms feedback windows
/// from triggering false massive packet-loss spikes and ABR bitrate crashes!
const REORDER_LOSS_GRACE_PKTS: i32 = 8;
const REORDER_LOSS_GRACE_TIME: Duration = Duration::from_millis(60);
pub(crate) const MAX_PENDING_GAPS: usize = 64;

/// Tracks packet loss, throughput, and inter-arrival queuing delay gradient on
/// the client so periodic `FeedbackReport`s drive the host's live GCC-ABR loop.
#[derive(Debug)]
pub struct ReceiverTelemetry {
    last_tx_ts_us: Option<u64>,
    last_rx_at: Option<Instant>,
    gradient_accum_us: i64,
    gradient_samples: u32,
    highest_seq: Option<u32>,
    /// Recently skipped sequence numbers waiting briefly to distinguish reordering from real loss.
    pub(crate) pending_gaps: VecDeque<(u32, Instant)>,
    window_received: u32,
    window_lost: u32,
    window_bytes: u64,
    window_started: Instant,
    rtt_initialized: bool,
    pub last_rtt_us: u32,
}

impl Default for ReceiverTelemetry {
    fn default() -> Self {
        Self::new()
    }
}

impl ReceiverTelemetry {
    pub fn new() -> Self {
        Self {
            last_tx_ts_us: None,
            last_rx_at: None,
            gradient_accum_us: 0,
            gradient_samples: 0,
            highest_seq: None,
            pending_gaps: VecDeque::with_capacity(MAX_PENDING_GAPS + 4),
            window_received: 0,
            window_lost: 0,
            window_bytes: 0,
            window_started: Instant::now(),
            rtt_initialized: false,
            last_rtt_us: 1_000,
        }
    }

    /// Seeds the initial RTT estimate (e.g. from the 1-RTT handshake measurement) and marks the
    /// EWMA filter initialized so subsequent 1ms LAN samples never fall back into direct assignment.
    pub fn seed_rtt_us(&mut self, rtt_us: u32) {
        self.last_rtt_us = rtt_us.clamp(1_000, 1_500_000);
        self.rtt_initialized = true;
    }

    /// Updates smoothed RTT (EWMA 0.25/0.75) so single-packet jitter spikes never thrash
    /// NACK/PLI timers or HUD telemetry while real route changes converge within ~4 pings.
    pub fn update_rtt_ewma(&mut self, sample_us: u32) {
        let clamped = sample_us.clamp(1_000, 1_500_000);
        if !self.rtt_initialized {
            self.last_rtt_us = clamped;
            self.rtt_initialized = true;
        } else {
            self.last_rtt_us = ((u64::from(self.last_rtt_us) * 3 + u64::from(clamped)) / 4) as u32;
        }
    }

    fn flush_matured_gaps(&mut self, now: Instant) {
        let Some(high) = self.highest_seq else {
            return;
        };
        while let Some(&(gap_seq, seen_at)) = self.pending_gaps.front() {
            let behind = high.wrapping_sub(gap_seq) as i32;
            if behind >= REORDER_LOSS_GRACE_PKTS
                || now.saturating_duration_since(seen_at) >= REORDER_LOSS_GRACE_TIME
            {
                self.pending_gaps.pop_front();
                self.window_lost = self.window_lost.saturating_add(1);
            } else {
                break;
            }
        }
    }

    pub fn observe_packet(&mut self, seq: u32, tx_ts_us: u64, payload_len: usize) {
        let now = Instant::now();
        let is_in_order = match self.highest_seq {
            None => {
                self.highest_seq = Some(seq);
                true
            }
            Some(high) => {
                let diff = seq.wrapping_sub(high) as i32;
                if diff > 0 {
                    let gap_count = (diff as u32).saturating_sub(1).min(512);
                    if gap_count > MAX_PENDING_GAPS as u32 {
                        // Huge burst drop (>64 consecutive packets): count excess lost immediately,
                        // keep only the newest MAX_PENDING_GAPS in the reorder grace buffer.
                        let direct_lost = gap_count - MAX_PENDING_GAPS as u32;
                        self.window_lost = self.window_lost.saturating_add(direct_lost);
                        let start = seq.wrapping_sub(MAX_PENDING_GAPS as u32);
                        for k in 0..MAX_PENDING_GAPS as u32 {
                            self.pending_gaps.push_back((start.wrapping_add(k), now));
                        }
                    } else {
                        for k in 1..=gap_count {
                            self.pending_gaps.push_back((high.wrapping_add(k), now));
                        }
                    }
                    while self.pending_gaps.len() > MAX_PENDING_GAPS {
                        self.pending_gaps.pop_front();
                        self.window_lost = self.window_lost.saturating_add(1);
                    }
                    self.highest_seq = Some(seq);
                    self.flush_matured_gaps(now);
                    true
                } else {
                    // Out-of-order delayed packet arrived: cancel its pending gap if still within grace!
                    if let Some(pos) = self.pending_gaps.iter().position(|&(s, _)| s == seq) {
                        self.pending_gaps.remove(pos);
                    }
                    false
                }
            }
        };

        // Only update inter-arrival queuing delay gradient on strictly advancing in-order packets!
        // Out-of-order late packets carry an older `tx_ts_us` that would clamp `tx_delta` to 0
        // and inject fake queuing-delay spikes into ABR.
        if is_in_order {
            if let (Some(prev_tx), Some(prev_rx)) = (self.last_tx_ts_us, self.last_rx_at) {
                if tx_ts_us >= prev_tx {
                    let rx_delta = now.saturating_duration_since(prev_rx).as_micros() as i64;
                    let tx_delta = (tx_ts_us - prev_tx) as i64;
                    // Exclude sparse inter-frame gaps (>150ms, e.g. static 8fps desktop) where
                    // OS scheduler wakeups create fake delay-gradient spikes.
                    if tx_delta <= 150_000 && rx_delta < 500_000 {
                        self.gradient_accum_us += rx_delta - tx_delta;
                        self.gradient_samples += 1;
                    }
                }
            }
            self.last_tx_ts_us = Some(tx_ts_us);
            self.last_rx_at = Some(now);
        }

        self.window_received = self.window_received.saturating_add(1);
        self.window_bytes = self.window_bytes.saturating_add(payload_len as u64);
    }

    pub fn build_report(&mut self, acked_frame_id: u32, request_pli: bool) -> FeedbackReport {
        let now = Instant::now();
        self.flush_matured_gaps(now);
        let elapsed = now.saturating_duration_since(self.window_started).as_secs_f64().max(0.05);
        let rx_bitrate_kbps = ((self.window_bytes as f64 * 8.0) / elapsed / 1000.0).round() as u32;
        let total = self.window_received.saturating_add(self.window_lost);
        let loss_permille = if self.window_lost > 0 && total > 0 {
            ((u64::from(self.window_lost) * 1000) / u64::from(total)).min(1000) as u16
        } else {
            0
        };
        // Require >= 3 inter-arrival samples per window so 1-2 sparse packets on static desktops
        // never manufacture a fake queuing-delay gradient.
        let delay_gradient_us = if self.gradient_samples >= 3 {
            (self.gradient_accum_us / i64::from(self.gradient_samples)).clamp(-250_000, 250_000) as i32
        } else {
            0
        };

        self.gradient_accum_us = 0;
        self.gradient_samples = 0;
        self.window_received = 0;
        self.window_lost = 0;
        self.window_bytes = 0;
        self.window_started = now;

        FeedbackReport {
            acked_frame_id,
            rtt_us: self.last_rtt_us,
            delay_gradient_us,
            loss_permille,
            rx_bitrate_kbps,
            request_pli,
        }
    }
}
