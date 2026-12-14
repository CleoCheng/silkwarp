//! Real-time GCC-inspired Adaptive Bitrate (ABR) & FEC Congestion Controller.
//!
//! Reacts within a single 200ms feedback interval to one-way queuing delay
//! spikes or packet loss by smoothly lowering target encoder bitrate (applied
//! live via Media Foundation `ICodecAPI`, zero restart / zero black screen!)
//! and temporarily raising striped FEC redundancy until the link stabilizes.

use crate::FeedbackReport;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CongestionState {
    Normal,
    Overusing,
    Recovering,
}

/// Adaptive Resolution Scaling (ARS) tier used to preserve 60fps smoothness on extreme weak links (<1.5 Mbps).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ResolutionScale {
    /// 50% linear scale (25% pixel area) for severe <1.0 Mbps links.
    Low = 50,
    /// 75% linear scale (~56% pixel area, e.g. 1440p -> 1080p) for sustained <1.6 Mbps links.
    Medium = 75,
    /// 100% native display resolution.
    Full = 100,
}

impl ResolutionScale {
    /// Computes even-aligned GPU encode dimensions for a native display size `(src_w, src_h)`.
    /// Small displays (<= 960x540) are never downscaled further so text stays legible.
    pub fn scale_dimensions(self, src_w: u32, src_h: u32) -> (u32, u32) {
        let base_w = (src_w & !1).max(64);
        let base_h = (src_h & !1).max(64);
        if self == Self::Full || (base_w <= 960 && base_h <= 540) {
            return (base_w, base_h);
        }
        let pct = self as u32;
        let scaled_w = (((base_w * pct) / 100) & !1).clamp(640.min(base_w), base_w);
        let scaled_h = (((base_h * pct) / 100) & !1).clamp(360.min(base_h), base_h);
        (scaled_w, scaled_h)
    }

    pub fn percent(self) -> u32 {
        self as u32
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AbrConfig {
    pub min_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub initial_bitrate_kbps: u32,
    /// Queuing delay gradient threshold (ms) that signals router buffer buildup.
    pub overuse_gradient_ms: f32,
    /// Loss threshold (0.0..=1.0) triggering immediate multiplicative decrease.
    pub high_loss_threshold: f32,
}

impl Default for AbrConfig {
    fn default() -> Self {
        Self {
            min_bitrate_kbps: 800,
            max_bitrate_kbps: 50_000,
            initial_bitrate_kbps: 20_000,
            overuse_gradient_ms: 5.0,
            high_loss_threshold: 0.015,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbrDecision {
    pub target_bitrate_kbps: u32,
    /// Recommended FEC redundancy in permille (0..=320).
    pub fec_ratio_permille: u16,
    pub state: CongestionState,
    /// Recommended GPU encode resolution tier (hysteresis-smoothed to prevent oscillation).
    pub recommended_scale: ResolutionScale,
    /// Recommended frame-rate divisor (`1` = full target FPS, `2` = half FPS under sustained
    /// severe congestion to cut router PPS load in half and double bits per frame).
    pub recommended_fps_divisor: u32,
    /// True when bitrate changed enough (>= 5%) to push a live `ICodecAPI` update.
    pub should_reconfigure_encoder: bool,
    pub force_keyframe: bool,
}

#[derive(Debug, Clone)]
pub struct AbrController {
    cfg: AbrConfig,
    current_bitrate_kbps: u32,
    last_applied_bitrate_kbps: u32,
    min_fec_permille: u16,
    fec_ratio_permille: u16,
    smoothed_gradient_ms: f32,
    state: CongestionState,
    clean_ticks: u32,
    resolution_scale: ResolutionScale,
    low_bw_ticks: u32,
    high_bw_ticks: u32,
    /// Two-bucket rolling min-RTT window (~5.5s per bucket, 5.5–11s total horizon like BBR)
    /// so genuine bufferbloat stays anchored while permanent route changes (e.g. EasyTier P2P
    /// 20ms -> Relay 200ms) converge cleanly within <=11s instead of locking ABR for minutes!
    min_rtt_prev_bucket: Option<u32>,
    min_rtt_cur_bucket: Option<u32>,
    min_rtt_bucket_ticks: u32,
    rtt_inflated_ticks: u32,
    severe_loss_ticks: u32,
    delay_overuse_ticks: u32,
    fps_divisor: u32,
    low_fps_ticks: u32,
    high_fps_ticks: u32,
}

impl AbrController {
    pub fn new(cfg: AbrConfig) -> Self {
        let initial = cfg
            .initial_bitrate_kbps
            .clamp(cfg.min_bitrate_kbps, cfg.max_bitrate_kbps);
        Self {
            cfg,
            current_bitrate_kbps: initial,
            last_applied_bitrate_kbps: initial,
            min_fec_permille: 80,
            fec_ratio_permille: 80, // light 8% baseline protection (1 parity shard on most frames)
            smoothed_gradient_ms: 0.0,
            state: CongestionState::Normal,
            clean_ticks: 0,
            resolution_scale: ResolutionScale::Full,
            low_bw_ticks: 0,
            high_bw_ticks: 0,
            min_rtt_prev_bucket: None,
            min_rtt_cur_bucket: None,
            min_rtt_bucket_ticks: 0,
            rtt_inflated_ticks: 0,
            severe_loss_ticks: 0,
            delay_overuse_ticks: 0,
            fps_divisor: 1,
            low_fps_ticks: 0,
            high_fps_ticks: 0,
        }
    }

    pub fn recommended_scale(&self) -> ResolutionScale {
        self.resolution_scale
    }

    pub fn recommended_fps_divisor(&self) -> u32 {
        self.fps_divisor
    }

    /// Resets ARS resolution scale back to native `Full` (used on monitor switch / display topology change).
    pub fn reset_resolution_scale(&mut self) {
        self.resolution_scale = ResolutionScale::Full;
        self.low_bw_ticks = 0;
        self.high_bw_ticks = 0;
        self.severe_loss_ticks = 0;
        self.delay_overuse_ticks = 0;
        self.fps_divisor = 1;
        self.low_fps_ticks = 0;
        self.high_fps_ticks = 0;
    }

    /// Raises baseline FEC floor (e.g. `120` permille on public relay links) so burst drops recover in 0ms.
    pub fn set_baseline_fec_permille(&mut self, floor: u16) {
        let clamped = floor.clamp(60, 220);
        self.min_fec_permille = clamped;
        if self.fec_ratio_permille < clamped {
            self.fec_ratio_permille = clamped;
        }
    }

    pub fn current_bitrate_kbps(&self) -> u32 {
        self.current_bitrate_kbps
    }

    pub fn fec_ratio_permille(&self) -> u16 {
        self.fec_ratio_permille
    }

    pub fn state(&self) -> CongestionState {
        self.state
    }

    /// Pre-emptively trims bitrate & boosts FEC when the client requests an emergency PLI
    /// during a sudden fluctuation so the recovery IDR keyframe stays compact and arrives cleanly.
    pub fn on_pli_loss_hint(&mut self) -> AbrDecision {
        self.clean_ticks = 0;
        self.state = CongestionState::Overusing;
        let next = ((self.current_bitrate_kbps as f32) * 0.78).round() as u32;
        self.current_bitrate_kbps = next.clamp(self.cfg.min_bitrate_kbps, self.cfg.max_bitrate_kbps);
        self.fec_ratio_permille = self.fec_ratio_permille.clamp(220, 320);
        let delta = self
            .current_bitrate_kbps
            .abs_diff(self.last_applied_bitrate_kbps);
        let threshold = (self.last_applied_bitrate_kbps / 20).max(250);
        let should_reconfigure_encoder = delta >= threshold;
        if should_reconfigure_encoder {
            self.last_applied_bitrate_kbps = self.current_bitrate_kbps;
        }
        AbrDecision {
            target_bitrate_kbps: self.current_bitrate_kbps,
            fec_ratio_permille: self.fec_ratio_permille,
            state: self.state,
            recommended_scale: self.resolution_scale,
            recommended_fps_divisor: self.fps_divisor,
            should_reconfigure_encoder,
            force_keyframe: true,
        }
    }

    /// Applies an explicit user quality profile ceiling (up or down) without restarting the stream.
    pub fn set_user_target_bitrate(&mut self, target_kbps: u32) -> AbrDecision {
        let clamped = target_kbps.clamp(self.cfg.min_bitrate_kbps, 80_000);
        self.cfg.max_bitrate_kbps = clamped;
        self.current_bitrate_kbps = clamped;
        self.last_applied_bitrate_kbps = clamped;
        self.clean_ticks = 0;
        self.low_bw_ticks = 0;
        self.high_bw_ticks = 0;
        self.severe_loss_ticks = 0;
        self.delay_overuse_ticks = 0;
        self.low_fps_ticks = 0;
        self.high_fps_ticks = 0;
        if clamped >= 3_500 {
            self.resolution_scale = ResolutionScale::Full;
            self.fps_divisor = 1;
        }
        AbrDecision {
            target_bitrate_kbps: clamped,
            fec_ratio_permille: self.fec_ratio_permille,
            state: self.state,
            recommended_scale: self.resolution_scale,
            recommended_fps_divisor: self.fps_divisor,
            should_reconfigure_encoder: true,
            force_keyframe: false,
        }
    }

    /// Processes a receiver `FeedbackReport` (expected roughly every 100–200ms).
    ///
    /// Anchors congestion backoff directly to measured receiver throughput (`rx_bitrate_kbps`)
    /// and detects standing router queues via RTT inflation above rolling `min_rtt_ms`
    /// so Wi-Fi / ISP / Mesh VPN fluctuations drain queues smoothly BEFORE heavy packet loss hits!
    pub fn on_feedback(&mut self, report: &FeedbackReport) -> AbrDecision {
        let loss_rate = f32::from(report.loss_permille) / 1000.0;
        let grad_ms = report.delay_gradient_us as f32 / 1000.0;
        // Fast EWMA so real congestion triggers in 1 tick while single-packet jitter is smoothed.
        self.smoothed_gradient_ms = 0.70 * grad_ms + 0.30 * self.smoothed_gradient_ms;

        // Two-bucket rolling min-RTT baseline (55 ticks = ~5.5s per bucket, 5.5–11s total window):
        // - Keeps a rock-solid floor during 1–3s real bufferbloat queue drains;
        // - Naturally ages out an old 20ms baseline within <=11s after a permanent route shift
        //   (e.g. EasyTier P2P 20ms -> Mesh Relay 200ms) so ABR never locks on low bitrate/30fps!
        const MIN_RTT_BUCKET_TICKS: u32 = 55;
        let mut rtt_standing_queue = false;
        let rtt_ms = if report.rtt_us >= 1_000 {
            report.rtt_us / 1000
        } else {
            0
        };
        let lan_low_rtt = report.rtt_us > 0 && rtt_ms < 15;
        if report.rtt_us >= 1_000 {
            let sample_rtt_ms = rtt_ms.max(1);
            self.min_rtt_bucket_ticks = self.min_rtt_bucket_ticks.saturating_add(1);
            if self.min_rtt_bucket_ticks >= MIN_RTT_BUCKET_TICKS {
                self.min_rtt_prev_bucket = self.min_rtt_cur_bucket;
                self.min_rtt_cur_bucket = Some(sample_rtt_ms);
                self.min_rtt_bucket_ticks = 0;
            } else {
                self.min_rtt_cur_bucket = Some(match self.min_rtt_cur_bucket {
                    Some(cur) => cur.min(sample_rtt_ms),
                    None => sample_rtt_ms,
                });
            }
            let eff_min = match (self.min_rtt_prev_bucket, self.min_rtt_cur_bucket) {
                (Some(a), Some(b)) => a.min(b),
                (Some(a), None) => a,
                (None, Some(b)) => b,
                (None, None) => sample_rtt_ms,
            };
            let inflate_thresh = eff_min.saturating_add((eff_min / 2).max(35));
            if sample_rtt_ms > inflate_thresh {
                self.rtt_inflated_ticks = self.rtt_inflated_ticks.saturating_add(1);
                // Require >= 6 consecutive ticks (>=600ms, spanning 2-3 independent 250ms Ping/Pong
                // probes) so a single Pong jitter spike can NEVER false-trigger standing-queue backoff!
                if self.rtt_inflated_ticks >= 6 {
                    rtt_standing_queue = true;
                }
            } else {
                self.rtt_inflated_ticks = 0;
            }
        }

        // Idle / static low-throughput desktop (e.g. 8fps static 4K desktop at ~900 kbps vs 35M ceiling):
        // encoder simply has little motion to send; the network pipe is NOT saturated.
        let is_idle_low_throughput = report.rx_bitrate_kbps < 2_500
            && u64::from(report.rx_bitrate_kbps) * 3 < u64::from(self.current_bitrate_kbps);

        let severe_loss = loss_rate >= self.cfg.high_loss_threshold;
        let moderate_loss = loss_rate >= 0.004;

        // On idle low-throughput desktops, require >= 2 consecutive overuse ticks (>=200ms) so a single
        // OS thread scheduling wakeup jitter NEVER fires delay_overuse!
        let raw_delay_overuse = self.smoothed_gradient_ms >= self.cfg.overuse_gradient_ms;
        if raw_delay_overuse {
            self.delay_overuse_ticks = self.delay_overuse_ticks.saturating_add(1);
        } else {
            self.delay_overuse_ticks = 0;
        }
        let delay_overuse =
            raw_delay_overuse && (!is_idle_low_throughput || self.delay_overuse_ticks >= 2);

        if loss_rate >= 0.04 {
            self.severe_loss_ticks = self.severe_loss_ticks.saturating_add(1);
        } else if loss_rate < 0.02 {
            self.severe_loss_ticks = 0;
        }

        if severe_loss || delay_overuse || report.request_pli || rtt_standing_queue {
            self.state = CongestionState::Overusing;
            self.clean_ticks = 0;
            let pure_standing_queue =
                rtt_standing_queue && !severe_loss && !delay_overuse && !report.request_pli;
            // Gentle damping on idle low-throughput desktops during brief 1-2 tick jitter/loss spikes
            // prevents static 4K desktops from crashing straight down to 800 kbps!
            let gentle_idle_guard =
                is_idle_low_throughput && self.severe_loss_ticks < 3 && !report.request_pli;
            let factor = if gentle_idle_guard {
                if severe_loss {
                    0.92
                } else if delay_overuse {
                    0.94
                } else if self.rtt_inflated_ticks.saturating_sub(6).is_multiple_of(3) {
                    0.92
                } else {
                    1.0
                }
            } else if loss_rate >= 0.10 {
                0.62
            } else if loss_rate >= 0.05 {
                0.70
            } else if severe_loss {
                0.78
            } else if delay_overuse || report.request_pli {
                0.85
            } else if self.rtt_inflated_ticks.saturating_sub(6).is_multiple_of(3) {
                // Standing RTT queue without loss/gradient: trim 10% every ~300ms to drain buffers cleanly.
                0.90
            } else {
                1.0
            };
            let mut next = ((self.current_bitrate_kbps as f32) * factor).round() as u32;
            // Anchor to real measured receiver throughput ONLY when the pipe is genuinely saturated
            // or suffering sustained multi-tick weak-link loss (never collapse a static 900 kbps 4K desktop!).
            if (severe_loss || delay_overuse || rtt_standing_queue)
                && report.rx_bitrate_kbps >= 400
                && report.rx_bitrate_kbps < self.current_bitrate_kbps
            {
                let rx_anchor = ((report.rx_bitrate_kbps as f32) * 0.88).round() as u32;
                let active_stream_saturated = report.rx_bitrate_kbps >= 2_500
                    && u64::from(report.rx_bitrate_kbps) * 3 >= u64::from(self.current_bitrate_kbps);
                let heavy_active_congestion = report.rx_bitrate_kbps >= 2_000
                    && (loss_rate >= 0.05
                        || (loss_rate >= 0.025 && self.smoothed_gradient_ms >= 8.0));
                let sustained_weak_link_loss =
                    self.severe_loss_ticks >= 3 && (!lan_low_rtt || loss_rate >= 0.08);
                let allow_rx_anchor = (active_stream_saturated
                    && (loss_rate >= 0.025
                        || self.smoothed_gradient_ms >= 8.0
                        || rtt_standing_queue))
                    || heavy_active_congestion
                    || sustained_weak_link_loss;
                if allow_rx_anchor {
                    next = next.min(rx_anchor);
                }
            }
            if pure_standing_queue && loss_rate == 0.0 && report.rx_bitrate_kbps >= 2_500 {
                let lossless_floor = ((report.rx_bitrate_kbps as f32) * 0.80).round() as u32;
                next = next.max(lossless_floor.min(self.current_bitrate_kbps));
            }
            // Never collapse ultra-low-latency LAN (<15ms RTT) below 6 Mbps on sporadic jitter/loss
            // unless suffering sustained severe loss (>=5 ticks of >=4% loss OR >=3 ticks of >=8% loss).
            if lan_low_rtt
                && self.severe_loss_ticks < 5
                && !(loss_rate >= 0.08 && self.severe_loss_ticks >= 3)
            {
                let lan_floor = self.cfg.max_bitrate_kbps.min(6_000);
                next = next.max(lan_floor.min(self.current_bitrate_kbps));
            }
            self.current_bitrate_kbps = next.clamp(self.cfg.min_bitrate_kbps, self.cfg.max_bitrate_kbps);
            // Boost FEC redundancy immediately (up to 32% under heavy burst drops) to keep frames unbroken!
            self.fec_ratio_permille = if loss_rate >= 0.08 {
                320
            } else if loss_rate >= 0.04 {
                260
            } else if severe_loss || report.request_pli {
                200
            } else if rtt_standing_queue {
                self.fec_ratio_permille.max(160)
            } else {
                150
            };
        } else if moderate_loss {
            self.state = CongestionState::Recovering;
            self.clean_ticks = 0;
            self.fec_ratio_permille = self.fec_ratio_permille.max(150);
        } else {
            self.clean_ticks = self.clean_ticks.saturating_add(1);
            // Require >= 8 consecutive clean ticks (~0.8s at 100ms feedback) before probing higher bitrate.
            if self.clean_ticks >= 8 {
                self.state = CongestionState::Normal;
                if self.current_bitrate_kbps < self.cfg.max_bitrate_kbps {
                    let bump = ((self.current_bitrate_kbps as f32) * 0.07).round().max(350.0) as u32;
                    self.current_bitrate_kbps = self
                        .current_bitrate_kbps
                        .saturating_add(bump)
                        .min(self.cfg.max_bitrate_kbps);
                }
                // Gradually relax FEC overhead once link has stayed clean for >1.8s.
                if self.clean_ticks >= 18 && self.fec_ratio_permille > self.min_fec_permille {
                    self.fec_ratio_permille = self
                        .fec_ratio_permille
                        .saturating_sub(20)
                        .max(self.min_fec_permille);
                }
            } else if self.state == CongestionState::Overusing {
                self.state = CongestionState::Recovering;
            }
        }

        let delta = self
            .current_bitrate_kbps
            .abs_diff(self.last_applied_bitrate_kbps);
        let threshold = (self.last_applied_bitrate_kbps / 20).max(250);
        let should_reconfigure_encoder = delta >= threshold;
        if should_reconfigure_encoder {
            self.last_applied_bitrate_kbps = self.current_bitrate_kbps;
        }

        // Hysteresis-guarded Adaptive FPS Divisor (60fps -> 30fps on severe sustained weak link):
        // Cuts router packet-per-second pressure in half and doubles bitrate per frame!
        // Never drops a high-bandwidth link to 30fps solely because of elevated RTT.
        if self.fps_divisor == 1 {
            self.high_fps_ticks = 0;
            if (self.current_bitrate_kbps <= 1_800 && self.cfg.max_bitrate_kbps > 1_800)
                || (self.rtt_inflated_ticks >= 8
                    && self.state == CongestionState::Overusing
                    && self.current_bitrate_kbps <= 4_000)
            {
                self.low_fps_ticks = self.low_fps_ticks.saturating_add(1);
                if self.low_fps_ticks >= 12 {
                    self.fps_divisor = 2;
                    self.low_fps_ticks = 0;
                }
            } else {
                self.low_fps_ticks = 0;
            }
        } else {
            self.low_fps_ticks = 0;
            if self.state == CongestionState::Normal && self.current_bitrate_kbps >= 3_200 {
                self.high_fps_ticks = self.high_fps_ticks.saturating_add(1);
                if self.high_fps_ticks >= 30 {
                    self.fps_divisor = 1;
                    self.high_fps_ticks = 0;
                }
            } else {
                self.high_fps_ticks = 0;
            }
        }

        // Hysteresis-guarded Adaptive Resolution Scaling (ARS):
        // Step down only under genuine sustained weak-link congestion (<1.4 Mbps / <900 kbps),
        // strictly immunize <15ms LAN against ARS 50% (and against ARS 75% unless loss >= 5%),
        // and recover cleanly back to 100% native clarity as soon as the link stabilizes!
        match self.resolution_scale {
            ResolutionScale::Full => {
                self.high_bw_ticks = 0;
                let ars_down_signal = self.state == CongestionState::Overusing
                    && (loss_rate >= 0.025
                        || self.smoothed_gradient_ms >= 8.0
                        || self.rtt_inflated_ticks >= 8);
                if (!lan_low_rtt || loss_rate >= 0.05)
                    && ars_down_signal
                    && self.current_bitrate_kbps <= 1_400
                    && self.cfg.max_bitrate_kbps > 1_600
                {
                    self.low_bw_ticks = self.low_bw_ticks.saturating_add(1);
                    if self.low_bw_ticks >= 18 {
                        self.resolution_scale = ResolutionScale::Medium;
                        self.low_bw_ticks = 0;
                    }
                } else {
                    self.low_bw_ticks = 0;
                }
            }
            ResolutionScale::Medium => {
                let ars_low_signal = self.state == CongestionState::Overusing
                    && (loss_rate >= 0.04 || self.smoothed_gradient_ms >= 10.0);
                let up_full_ticks = if lan_low_rtt && loss_rate == 0.0 { 10 } else { 20 };
                let up_full_bw = if lan_low_rtt && loss_rate == 0.0 {
                    2_500
                } else {
                    3_000
                };
                if !lan_low_rtt && ars_low_signal && self.current_bitrate_kbps <= 900 {
                    self.high_bw_ticks = 0;
                    self.low_bw_ticks = self.low_bw_ticks.saturating_add(1);
                    if self.low_bw_ticks >= 22 {
                        self.resolution_scale = ResolutionScale::Low;
                        self.low_bw_ticks = 0;
                    }
                } else if self.state == CongestionState::Normal
                    && self.current_bitrate_kbps >= up_full_bw
                {
                    self.low_bw_ticks = 0;
                    self.high_bw_ticks = self.high_bw_ticks.saturating_add(1);
                    if self.high_bw_ticks >= up_full_ticks {
                        self.resolution_scale = ResolutionScale::Full;
                        self.high_bw_ticks = 0;
                    }
                } else {
                    self.low_bw_ticks = 0;
                    self.high_bw_ticks = 0;
                }
            }
            ResolutionScale::Low => {
                self.low_bw_ticks = 0;
                let up_med_ticks = if lan_low_rtt && loss_rate == 0.0 { 10 } else { 18 };
                if self.state == CongestionState::Normal && self.current_bitrate_kbps >= 1_800 {
                    self.high_bw_ticks = self.high_bw_ticks.saturating_add(1);
                    if self.high_bw_ticks >= up_med_ticks {
                        self.resolution_scale = ResolutionScale::Medium;
                        self.high_bw_ticks = 0;
                    }
                } else {
                    self.high_bw_ticks = 0;
                }
            }
        }

        AbrDecision {
            target_bitrate_kbps: self.current_bitrate_kbps,
            fec_ratio_permille: self.fec_ratio_permille,
            state: self.state,
            recommended_scale: self.resolution_scale,
            recommended_fps_divisor: self.fps_divisor,
            should_reconfigure_encoder,
            force_keyframe: report.request_pli,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abr_backs_off_immediately_on_congestion_and_recovers_smoothly() {
        let mut abr = AbrController::new(AbrConfig {
            min_bitrate_kbps: 4_000,
            max_bitrate_kbps: 35_000,
            initial_bitrate_kbps: 25_000,
            ..Default::default()
        });

        // Sudden 5% packet loss + 12ms delay spike -> immediate back-off + higher FEC
        let d1 = abr.on_feedback(&FeedbackReport {
            acked_frame_id: 100,
            rtt_us: 45_000,
            delay_gradient_us: 12_000,
            loss_permille: 50,
            rx_bitrate_kbps: 15_000,
            request_pli: true,
        });
        assert_eq!(d1.state, CongestionState::Overusing);
        assert!(d1.target_bitrate_kbps < 21_000);
        assert!(d1.fec_ratio_permille >= 180);
        assert!(d1.should_reconfigure_encoder);
        assert!(d1.force_keyframe);

        let low_point = d1.target_bitrate_kbps;
        // 20 clean ticks (~2.0s) -> smooth recovery & lower FEC overhead
        let mut last = d1;
        for i in 0..20 {
            last = abr.on_feedback(&FeedbackReport {
                acked_frame_id: 101 + i,
                rtt_us: 14_000,
                delay_gradient_us: 0,
                loss_permille: 0,
                rx_bitrate_kbps: last.target_bitrate_kbps,
                request_pli: false,
            });
        }
        assert_eq!(last.state, CongestionState::Normal);
        assert!(last.target_bitrate_kbps > low_point, "must ramp back up cleanly");
        assert!(last.fec_ratio_permille < d1.fec_ratio_permille, "FEC should relax after stability");
    }

    #[test]
    fn abr_anchors_immediately_to_rx_throughput_during_severe_fluctuation() {
        let mut abr = AbrController::new(AbrConfig {
            min_bitrate_kbps: 800,
            max_bitrate_kbps: 20_000,
            initial_bitrate_kbps: 20_000,
            ..Default::default()
        });
        // Sudden Wi-Fi / ISP dip to 3 Mbps with 9% packet loss and 20ms queuing spike:
        // must drain router queue in 1 tick instead of taking 2+ seconds!
        let d = abr.on_feedback(&FeedbackReport {
            acked_frame_id: 50,
            rtt_us: 85_000,
            delay_gradient_us: 20_000,
            loss_permille: 90,
            rx_bitrate_kbps: 3_000,
            request_pli: false,
        });
        assert_eq!(d.state, CongestionState::Overusing);
        assert!(
            d.target_bitrate_kbps <= 2_700,
            "expected immediate anchor near 0.88 * 3000 kbps, got {}",
            d.target_bitrate_kbps
        );
        assert!(d.fec_ratio_permille >= 300, "heavy loss must boost FEC >=30%");
    }

    #[test]
    fn ars_steps_down_on_sustained_weak_link_and_recovers_with_hysteresis() {
        assert_eq!(ResolutionScale::Medium.scale_dimensions(2560, 1440), (1920, 1080));
        assert_eq!(ResolutionScale::Low.scale_dimensions(2560, 1440), (1280, 720));
        assert_eq!(ResolutionScale::Low.scale_dimensions(800, 600), (640, 360));

        let mut abr = AbrController::new(AbrConfig {
            min_bitrate_kbps: 800,
            max_bitrate_kbps: 20_000,
            initial_bitrate_kbps: 15_000,
            ..Default::default()
        });
        // Sustained 900 kbps extreme weak link -> steps Full -> Medium -> Low
        for i in 0..45 {
            let _ = abr.on_feedback(&FeedbackReport {
                acked_frame_id: i,
                rtt_us: 110_000,
                delay_gradient_us: 15_000,
                loss_permille: 60,
                rx_bitrate_kbps: 900,
                request_pli: false,
            });
        }
        assert_eq!(abr.recommended_scale(), ResolutionScale::Low);

        // Sustained clean recovery -> steps Low -> Medium -> Full smoothly
        for i in 45..220 {
            let _ = abr.on_feedback(&FeedbackReport {
                acked_frame_id: i,
                rtt_us: 15_000,
                delay_gradient_us: 0,
                loss_permille: 0,
                rx_bitrate_kbps: 15_000,
                request_pli: false,
            });
        }
        assert_eq!(abr.recommended_scale(), ResolutionScale::Full);
    }

    #[test]
    fn ars_reset_resolution_scale_restores_full_and_clears_hysteresis_counters() {
        let mut abr = AbrController::new(AbrConfig {
            min_bitrate_kbps: 800,
            max_bitrate_kbps: 20_000,
            initial_bitrate_kbps: 15_000,
            ..Default::default()
        });
        for i in 0..45 {
            let _ = abr.on_feedback(&FeedbackReport {
                acked_frame_id: i,
                rtt_us: 100_000,
                delay_gradient_us: 14_000,
                loss_permille: 60,
                rx_bitrate_kbps: 900,
                request_pli: false,
            });
        }
        assert_eq!(abr.recommended_scale(), ResolutionScale::Low);

        abr.reset_resolution_scale();
        assert_eq!(abr.recommended_scale(), ResolutionScale::Full);

        // One single low-bandwidth tick must NOT immediately drop back down because counters were cleared.
        let d = abr.on_feedback(&FeedbackReport {
            acked_frame_id: 46,
            rtt_us: 90_000,
            delay_gradient_us: 12_000,
            loss_permille: 50,
            rx_bitrate_kbps: 1_000,
            request_pli: false,
        });
        assert_eq!(d.recommended_scale, ResolutionScale::Full);
        assert_eq!(abr.recommended_scale(), ResolutionScale::Full);
    }

    #[test]
    fn abr_detects_standing_rtt_bufferbloat_and_drains_queue_smoothly() {
        let mut abr = AbrController::new(AbrConfig {
            min_bitrate_kbps: 800,
            max_bitrate_kbps: 20_000,
            initial_bitrate_kbps: 15_000,
            ..Default::default()
        });
        // Establish 25ms baseline RTT
        abr.on_feedback(&FeedbackReport {
            acked_frame_id: 1,
            rtt_us: 25_000,
            delay_gradient_us: 0,
            loss_permille: 0,
            rx_bitrate_kbps: 14_000,
            request_pli: false,
        });
        // Single-Ping brief spike (3 ticks = 300ms) MUST NOT trigger standing-queue backoff!
        for i in 2..=4 {
            let d = abr.on_feedback(&FeedbackReport {
                acked_frame_id: i,
                rtt_us: 140_000,
                delay_gradient_us: 0,
                loss_permille: 0,
                rx_bitrate_kbps: 6_000,
                request_pli: false,
            });
            assert_eq!(
                d.state,
                CongestionState::Normal,
                "brief <=500ms single-Ping RTT bump must not false-trigger standing-queue backoff"
            );
        }
        // Sustained >=600ms standing router queue on an active stream (rx=6000 >= 15000/3)
        // cleanly drains below saturated rx rate and boosts FEC.
        let mut last = abr.on_feedback(&FeedbackReport {
            acked_frame_id: 5,
            rtt_us: 140_000,
            delay_gradient_us: 0,
            loss_permille: 0,
            rx_bitrate_kbps: 6_000,
            request_pli: false,
        });
        for i in 6..=9 {
            last = abr.on_feedback(&FeedbackReport {
                acked_frame_id: i,
                rtt_us: 140_000,
                delay_gradient_us: 0,
                loss_permille: 0,
                rx_bitrate_kbps: 6_000,
                request_pli: false,
            });
        }
        assert_eq!(last.state, CongestionState::Overusing);
        assert!(
            last.target_bitrate_kbps < 6_000,
            "standing RTT bufferbloat on active stream must drain below saturated rx rate (got {})",
            last.target_bitrate_kbps
        );
        assert!(last.fec_ratio_permille >= 160);
    }

    #[test]
    fn abr_idle_desktop_brief_rtt_bump_never_collapses_bitrate_or_triggers_30fps_ars() {
        let mut abr = AbrController::new(AbrConfig {
            min_bitrate_kbps: 800,
            max_bitrate_kbps: 20_000,
            initial_bitrate_kbps: 20_000,
            ..Default::default()
        });
        abr.on_feedback(&FeedbackReport {
            acked_frame_id: 1,
            rtt_us: 20_000,
            delay_gradient_us: 0,
            loss_permille: 0,
            rx_bitrate_kbps: 900,
            request_pli: false,
        });
        // 1.8s (18 ticks) of external Wi-Fi RTT bump (20ms -> 65ms) while reading docs (rx=900kbps, 0% loss)
        let mut last = abr.on_feedback(&FeedbackReport {
            acked_frame_id: 2,
            rtt_us: 65_000,
            delay_gradient_us: 0,
            loss_permille: 0,
            rx_bitrate_kbps: 900,
            request_pli: false,
        });
        for i in 3..=19 {
            last = abr.on_feedback(&FeedbackReport {
                acked_frame_id: i,
                rtt_us: 65_000,
                delay_gradient_us: 0,
                loss_permille: 0,
                rx_bitrate_kbps: 900,
                request_pli: false,
            });
        }
        assert!(
            last.target_bitrate_kbps >= 4_500,
            "idle desktop external RTT bump must NOT collapse to 800kbps (got {})",
            last.target_bitrate_kbps
        );
        assert_eq!(abr.recommended_fps_divisor(), 1);
        assert_eq!(abr.recommended_scale(), ResolutionScale::Full);
    }

    #[test]
    fn abr_permanent_route_shift_20ms_to_200ms_adapts_within_15s_and_recovers() {
        let mut abr = AbrController::new(AbrConfig {
            min_bitrate_kbps: 800,
            max_bitrate_kbps: 20_000,
            initial_bitrate_kbps: 18_000,
            ..Default::default()
        });
        // Start on 20ms P2P route
        for i in 1..=5 {
            abr.on_feedback(&FeedbackReport {
                acked_frame_id: i,
                rtt_us: 20_000,
                delay_gradient_us: 0,
                loss_permille: 0,
                rx_bitrate_kbps: 12_000,
                request_pli: false,
            });
        }
        // Permanent transparent Mesh route shift to 200ms with 0% loss, 0ms gradient, clean bandwidth:
        // Within 150 ticks (15s), the two-bucket min-RTT window expires the old 20ms bucket and
        // ABR converges back to Normal + Full resolution + 60fps!
        let mut last = abr.on_feedback(&FeedbackReport {
            acked_frame_id: 6,
            rtt_us: 200_000,
            delay_gradient_us: 0,
            loss_permille: 0,
            rx_bitrate_kbps: 12_000,
            request_pli: false,
        });
        for i in 7..=155 {
            last = abr.on_feedback(&FeedbackReport {
                acked_frame_id: i,
                rtt_us: 200_000,
                delay_gradient_us: 0,
                loss_permille: 0,
                rx_bitrate_kbps: 12_000,
                request_pli: false,
            });
        }
        assert_eq!(
            last.state,
            CongestionState::Normal,
            "permanent 20ms->200ms route shift must adapt and recover to Normal within <=15s"
        );
        assert_eq!(abr.recommended_scale(), ResolutionScale::Full);
        assert_eq!(abr.recommended_fps_divisor(), 1);
    }

    #[test]
    fn abr_constant_270ms_high_rtt_link_never_false_triggers_congestion() {
        let mut abr = AbrController::new(AbrConfig {
            min_bitrate_kbps: 800,
            max_bitrate_kbps: 20_000,
            initial_bitrate_kbps: 14_000,
            ..Default::default()
        });
        for i in 1..=60 {
            let d = abr.on_feedback(&FeedbackReport {
                acked_frame_id: i,
                rtt_us: 270_000 + (i % 5) * 4_000,
                delay_gradient_us: 0,
                loss_permille: 0,
                rx_bitrate_kbps: 12_000,
                request_pli: false,
            });
            assert_eq!(d.state, CongestionState::Normal);
            assert_eq!(d.recommended_fps_divisor, 1);
            assert_eq!(d.recommended_scale, ResolutionScale::Full);
        }
        assert!(abr.current_bitrate_kbps() >= 18_000);
    }

    #[test]
    fn abr_fps_divisor_halves_pps_on_sustained_congestion_and_recovers_with_hysteresis() {
        let mut abr = AbrController::new(AbrConfig {
            min_bitrate_kbps: 800,
            max_bitrate_kbps: 15_000,
            initial_bitrate_kbps: 1_500,
            ..Default::default()
        });
        assert_eq!(abr.recommended_fps_divisor(), 1);
        for i in 1..=14 {
            abr.on_feedback(&FeedbackReport {
                acked_frame_id: i,
                rtt_us: 120_000,
                delay_gradient_us: 10_000,
                loss_permille: 40,
                rx_bitrate_kbps: 1_200,
                request_pli: false,
            });
        }
        assert_eq!(abr.recommended_fps_divisor(), 2);

        // Sustained clean link ramps bitrate past 3.2 Mbps and restores 60fps cleanly
        for i in 15..=90 {
            abr.on_feedback(&FeedbackReport {
                acked_frame_id: i,
                rtt_us: 30_000,
                delay_gradient_us: 0,
                loss_permille: 0,
                rx_bitrate_kbps: 8_000,
                request_pli: false,
            });
        }
        assert_eq!(abr.recommended_fps_divisor(), 1);
    }

    #[test]
    fn abr_1ms_lan_8fps_static_desktop_never_collapses_or_triggers_ars() {
        let mut abr = AbrController::new(AbrConfig {
            min_bitrate_kbps: 800,
            max_bitrate_kbps: 35_000,
            initial_bitrate_kbps: 35_000,
            ..Default::default()
        });
        for i in 1..=100 {
            let is_jitter = i % 10 == 3;
            let is_brief_loss = i % 20 == 7;
            let d = abr.on_feedback(&FeedbackReport {
                acked_frame_id: i,
                rtt_us: 1_000,
                delay_gradient_us: if is_jitter { 12_000 } else { 0 },
                loss_permille: if is_brief_loss { 100 } else { 0 },
                rx_bitrate_kbps: 900,
                request_pli: false,
            });
            assert_eq!(
                d.recommended_scale,
                ResolutionScale::Full,
                "1ms LAN static 4K desktop must NEVER drop below Full (tick {i})"
            );
            assert_eq!(
                d.recommended_fps_divisor, 1,
                "1ms LAN static 4K desktop must keep full FPS divisor (tick {i})"
            );
            assert!(
                d.target_bitrate_kbps >= 25_000,
                "1ms LAN static 4K desktop must stay >= 25 Mbps, got {} at tick {i}",
                d.target_bitrate_kbps
            );
        }
    }

    #[test]
    fn abr_lan_under_15ms_never_enters_ars_50_even_under_sustained_loss() {
        // 1. Sustained 6% loss + 15ms gradient on 2ms LAN: deepest allowed is Medium (75%), NEVER Low (50%).
        let mut abr = AbrController::new(AbrConfig {
            min_bitrate_kbps: 800,
            max_bitrate_kbps: 35_000,
            initial_bitrate_kbps: 35_000,
            ..Default::default()
        });
        for i in 1..=80 {
            let d = abr.on_feedback(&FeedbackReport {
                acked_frame_id: i,
                rtt_us: 2_000,
                delay_gradient_us: 15_000,
                loss_permille: 60,
                rx_bitrate_kbps: 900,
                request_pli: false,
            });
            assert_ne!(
                d.recommended_scale,
                ResolutionScale::Low,
                "<15ms LAN must NEVER enter ARS 50% (tick {i})"
            );
        }
        assert_eq!(abr.recommended_scale(), ResolutionScale::Medium);

        // 2. Sustained 3% loss on 2ms LAN: keeps Full (100%) and >= 6 Mbps floor!
        let mut abr_3pct = AbrController::new(AbrConfig {
            min_bitrate_kbps: 800,
            max_bitrate_kbps: 35_000,
            initial_bitrate_kbps: 35_000,
            ..Default::default()
        });
        for i in 1..=80 {
            let d = abr_3pct.on_feedback(&FeedbackReport {
                acked_frame_id: i,
                rtt_us: 2_000,
                delay_gradient_us: 10_000,
                loss_permille: 30,
                rx_bitrate_kbps: 900,
                request_pli: false,
            });
            assert_eq!(
                d.recommended_scale,
                ResolutionScale::Full,
                "3% sustained loss on 2ms LAN must stay Full (tick {i})"
            );
            assert!(
                d.target_bitrate_kbps >= 6_000,
                "3% sustained loss on 2ms LAN must respect 6 Mbps floor, got {} (tick {i})",
                d.target_bitrate_kbps
            );
        }
    }

    #[test]
    fn abr_idle_wan_single_jitter_and_brief_loss_never_anchors_to_800kbps() {
        let mut abr = AbrController::new(AbrConfig {
            min_bitrate_kbps: 800,
            max_bitrate_kbps: 35_000,
            initial_bitrate_kbps: 35_000,
            ..Default::default()
        });
        // Single tick 12ms gradient on idle 900 kbps desktop -> stays Normal and 35_000!
        let d1 = abr.on_feedback(&FeedbackReport {
            acked_frame_id: 1,
            rtt_us: 30_000,
            delay_gradient_us: 12_000,
            loss_permille: 0,
            rx_bitrate_kbps: 900,
            request_pli: false,
        });
        assert_eq!(d1.state, CongestionState::Normal);
        assert_eq!(d1.target_bitrate_kbps, 35_000);
        assert_eq!(d1.recommended_scale, ResolutionScale::Full);

        // Reset clean, then 2 consecutive jitter ticks + 1 tick 3% loss -> gentle damping >= 25_000 & Full!
        let _ = abr.on_feedback(&FeedbackReport {
            acked_frame_id: 2,
            rtt_us: 30_000,
            delay_gradient_us: 0,
            loss_permille: 0,
            rx_bitrate_kbps: 900,
            request_pli: false,
        });
        let _ = abr.on_feedback(&FeedbackReport {
            acked_frame_id: 3,
            rtt_us: 30_000,
            delay_gradient_us: 12_000,
            loss_permille: 0,
            rx_bitrate_kbps: 900,
            request_pli: false,
        });
        let _ = abr.on_feedback(&FeedbackReport {
            acked_frame_id: 4,
            rtt_us: 30_000,
            delay_gradient_us: 12_000,
            loss_permille: 0,
            rx_bitrate_kbps: 900,
            request_pli: false,
        });
        let d_last = abr.on_feedback(&FeedbackReport {
            acked_frame_id: 5,
            rtt_us: 30_000,
            delay_gradient_us: 0,
            loss_permille: 30,
            rx_bitrate_kbps: 900,
            request_pli: false,
        });
        assert!(
            d_last.target_bitrate_kbps >= 25_000,
            "brief idle WAN jitter/loss must not anchor to 800 kbps (got {})",
            d_last.target_bitrate_kbps
        );
        assert_eq!(d_last.recommended_scale, ResolutionScale::Full);
    }

    #[test]
    fn abr_sustained_wan_weak_link_still_steps_down_and_recovers_faster() {
        let mut abr = AbrController::new(AbrConfig {
            min_bitrate_kbps: 800,
            max_bitrate_kbps: 20_000,
            initial_bitrate_kbps: 15_000,
            ..Default::default()
        });
        for i in 1..=45 {
            let _ = abr.on_feedback(&FeedbackReport {
                acked_frame_id: i,
                rtt_us: 110_000,
                delay_gradient_us: 15_000,
                loss_permille: 60,
                rx_bitrate_kbps: 900,
                request_pli: false,
            });
        }
        assert_eq!(abr.recommended_scale(), ResolutionScale::Low);

        // WAN recovery back to Full within <= 65 ticks (<= 6.5s)
        let mut wan_recover_ticks = 0u32;
        for i in 46..=120 {
            wan_recover_ticks += 1;
            let d = abr.on_feedback(&FeedbackReport {
                acked_frame_id: i,
                rtt_us: 40_000,
                delay_gradient_us: 0,
                loss_permille: 0,
                rx_bitrate_kbps: 15_000,
                request_pli: false,
            });
            if d.recommended_scale == ResolutionScale::Full {
                break;
            }
        }
        assert_eq!(abr.recommended_scale(), ResolutionScale::Full);
        assert!(
            wan_recover_ticks <= 65,
            "WAN ARS recovery must reach Full in <=65 ticks (took {wan_recover_ticks})"
        );

        // Fast LAN recovery (rtt=2ms, 0% loss) from Low -> Full within <= 35 ticks
        let mut abr_lan = AbrController::new(AbrConfig {
            min_bitrate_kbps: 800,
            max_bitrate_kbps: 20_000,
            initial_bitrate_kbps: 15_000,
            ..Default::default()
        });
        for i in 1..=45 {
            let _ = abr_lan.on_feedback(&FeedbackReport {
                acked_frame_id: i,
                rtt_us: 110_000,
                delay_gradient_us: 15_000,
                loss_permille: 60,
                rx_bitrate_kbps: 900,
                request_pli: false,
            });
        }
        assert_eq!(abr_lan.recommended_scale(), ResolutionScale::Low);
        let mut lan_recover_ticks = 0u32;
        for i in 46..=100 {
            lan_recover_ticks += 1;
            let d = abr_lan.on_feedback(&FeedbackReport {
                acked_frame_id: i,
                rtt_us: 2_000,
                delay_gradient_us: 0,
                loss_permille: 0,
                rx_bitrate_kbps: 15_000,
                request_pli: false,
            });
            if d.recommended_scale == ResolutionScale::Full {
                break;
            }
        }
        assert_eq!(abr_lan.recommended_scale(), ResolutionScale::Full);
        assert!(
            lan_recover_ticks <= 35,
            "LAN ARS recovery must reach Full in <=35 ticks (took {lan_recover_ticks})"
        );
    }
}
