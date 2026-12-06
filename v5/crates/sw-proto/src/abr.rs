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
            min_bitrate_kbps: 2_500,
            max_bitrate_kbps: 50_000,
            initial_bitrate_kbps: 20_000,
            overuse_gradient_ms: 6.0,
            high_loss_threshold: 0.02,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbrDecision {
    pub target_bitrate_kbps: u32,
    /// Recommended FEC redundancy in permille (0..=250).
    pub fec_ratio_permille: u16,
    pub state: CongestionState,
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
        }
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

    /// Applies an explicit user quality profile ceiling (up or down) without restarting the stream.
    pub fn set_user_target_bitrate(&mut self, target_kbps: u32) -> AbrDecision {
        let clamped = target_kbps.clamp(self.cfg.min_bitrate_kbps, 50_000);
        self.cfg.max_bitrate_kbps = clamped;
        self.current_bitrate_kbps = clamped;
        self.last_applied_bitrate_kbps = clamped;
        self.clean_ticks = 0;
        AbrDecision {
            target_bitrate_kbps: clamped,
            fec_ratio_permille: self.fec_ratio_permille,
            state: self.state,
            should_reconfigure_encoder: true,
            force_keyframe: false,
        }
    }

    /// Processes a receiver `FeedbackReport` (expected roughly every 200ms).
    pub fn on_feedback(&mut self, report: &FeedbackReport) -> AbrDecision {
        let loss_rate = f32::from(report.loss_permille) / 1000.0;
        let grad_ms = report.delay_gradient_us as f32 / 1000.0;
        // Fast EWMA so real congestion triggers in 1–2 ticks while single-packet jitter is smoothed.
        self.smoothed_gradient_ms = 0.65 * grad_ms + 0.35 * self.smoothed_gradient_ms;

        let severe_loss = loss_rate >= self.cfg.high_loss_threshold;
        let moderate_loss = loss_rate >= 0.005;
        let delay_overuse = self.smoothed_gradient_ms >= self.cfg.overuse_gradient_ms;

        if severe_loss || delay_overuse {
            self.state = CongestionState::Overusing;
            self.clean_ticks = 0;
            // Multiplicative decrease proportional to severity, bounded to [0.72, 0.88].
            let factor = if loss_rate >= 0.08 {
                0.72
            } else if severe_loss {
                0.80
            } else {
                0.86
            };
            let next = ((self.current_bitrate_kbps as f32) * factor).round() as u32;
            self.current_bitrate_kbps = next.clamp(self.cfg.min_bitrate_kbps, self.cfg.max_bitrate_kbps);
            // Boost FEC redundancy immediately to protect video continuity during packet drops.
            self.fec_ratio_permille = if loss_rate >= 0.05 {
                250
            } else if severe_loss {
                180
            } else {
                120
            };
        } else if moderate_loss {
            self.state = CongestionState::Recovering;
            self.clean_ticks = 0;
            self.fec_ratio_permille = self.fec_ratio_permille.max(120);
        } else {
            self.clean_ticks = self.clean_ticks.saturating_add(1);
            // Require >= 6 consecutive clean ticks (~1.2s) before probing higher bitrate.
            if self.clean_ticks >= 6 {
                self.state = CongestionState::Normal;
                if self.current_bitrate_kbps < self.cfg.max_bitrate_kbps {
                    let bump = ((self.current_bitrate_kbps as f32) * 0.06).round().max(400.0) as u32;
                    self.current_bitrate_kbps = self
                        .current_bitrate_kbps
                        .saturating_add(bump)
                        .min(self.cfg.max_bitrate_kbps);
                }
                // Relax FEC overhead once link has been clean for >2.5s.
                if self.clean_ticks >= 12 && self.fec_ratio_permille > self.min_fec_permille {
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
        let threshold = (self.last_applied_bitrate_kbps / 20).max(300);
        let should_reconfigure_encoder = delta >= threshold;
        if should_reconfigure_encoder {
            self.last_applied_bitrate_kbps = self.current_bitrate_kbps;
        }

        AbrDecision {
            target_bitrate_kbps: self.current_bitrate_kbps,
            fec_ratio_permille: self.fec_ratio_permille,
            state: self.state,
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
        // 14 clean ticks (~2.8s) -> smooth recovery & lower FEC overhead
        let mut last = d1;
        for i in 0..14 {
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
}
