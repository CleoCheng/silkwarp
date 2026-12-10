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
            should_reconfigure_encoder,
            force_keyframe: true,
        }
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

    /// Processes a receiver `FeedbackReport` (expected roughly every 100–200ms).
    ///
    /// Anchors congestion backoff directly to measured receiver throughput (`rx_bitrate_kbps`)
    /// so sudden Wi-Fi / ISP fluctuations drain router queues within 100–200ms instead of
    /// stalling for several seconds in bufferbloat!
    pub fn on_feedback(&mut self, report: &FeedbackReport) -> AbrDecision {
        let loss_rate = f32::from(report.loss_permille) / 1000.0;
        let grad_ms = report.delay_gradient_us as f32 / 1000.0;
        // Fast EWMA so real congestion triggers in 1 tick while single-packet jitter is smoothed.
        self.smoothed_gradient_ms = 0.70 * grad_ms + 0.30 * self.smoothed_gradient_ms;

        let severe_loss = loss_rate >= self.cfg.high_loss_threshold;
        let moderate_loss = loss_rate >= 0.004;
        let delay_overuse = self.smoothed_gradient_ms >= self.cfg.overuse_gradient_ms;

        if severe_loss || delay_overuse || report.request_pli {
            self.state = CongestionState::Overusing;
            self.clean_ticks = 0;
            // Multiplicative decrease proportional to severity, bounded to [0.62, 0.85].
            let factor = if loss_rate >= 0.10 {
                0.62
            } else if loss_rate >= 0.05 {
                0.70
            } else if severe_loss {
                0.78
            } else {
                0.85
            };
            let mut next = ((self.current_bitrate_kbps as f32) * factor).round() as u32;
            // Anchor to real measured receiver throughput when the link is clearly saturated:
            // never keep pumping 20 Mbps into a 3 Mbps congested pipe!
            if (severe_loss || delay_overuse)
                && report.rx_bitrate_kbps >= 400
                && report.rx_bitrate_kbps < self.current_bitrate_kbps
            {
                let rx_anchor = ((report.rx_bitrate_kbps as f32) * 0.88).round() as u32;
                // Only anchor strongly when receiver throughput is significantly below current rate
                // AND not just an idle static desktop (loss or delay buildup proves real saturation).
                if loss_rate >= 0.025 || self.smoothed_gradient_ms >= 8.0 {
                    next = next.min(rx_anchor);
                }
            }
            self.current_bitrate_kbps = next.clamp(self.cfg.min_bitrate_kbps, self.cfg.max_bitrate_kbps);
            // Boost FEC redundancy immediately (up to 32% under heavy burst drops) to keep frames unbroken!
            self.fec_ratio_permille = if loss_rate >= 0.08 {
                320
            } else if loss_rate >= 0.04 {
                260
            } else if severe_loss || report.request_pli {
                200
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
}
