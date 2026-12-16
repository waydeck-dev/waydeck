use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct AdaptiveLinkConfig {
    pub min_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub initial_bitrate_kbps: u32,
    /// Baseline LAN FEC parity packets per frame (default: 1 XOR recovery packet).
    pub base_fec_m: u16,
    /// Maximum FEC parity packets under packet loss (default: 6).
    pub max_fec_m: u16,
}

impl Default for AdaptiveLinkConfig {
    fn default() -> Self {
        Self {
            min_bitrate_kbps: 1_500,
            max_bitrate_kbps: 150_000,
            initial_bitrate_kbps: 80_000,
            base_fec_m: 1,
            max_fec_m: 6,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkRecommendation {
    pub target_bitrate_kbps: u32,
    pub fec_m: u16,
    pub bitrate_changed: bool,
}

/// Adaptive FEC + AIMD bitrate controller (`docs/protocol-and-pll.md` §4 & `docs/milestones.md` M3).
///
/// Keeps overhead minimal on clean wired/5GHz LAN (`fec_m = 1` XOR packet),
/// rapidly increases FEC protection and backs off bitrate on NACK/loss spikes,
/// and smoothly probes back up when the link stabilizes.
#[derive(Debug, Clone)]
pub struct AdaptiveLinkController {
    cfg: AdaptiveLinkConfig,
    current_bitrate_kbps: u32,
    current_fec_m: u16,
    loss_ewma_permille: f64,
    clean_intervals: u32,
    last_nack_ts_us: Option<u64>,
    last_backoff_ts_us: Option<u64>,
    nack_burst_count: u32,
    fec_window_start_us: u64,
    fec_window_events: u32,
}

impl AdaptiveLinkController {
    pub fn new(cfg: AdaptiveLinkConfig) -> Self {
        let initial = cfg
            .initial_bitrate_kbps
            .clamp(cfg.min_bitrate_kbps, cfg.max_bitrate_kbps);
        Self {
            cfg,
            current_bitrate_kbps: initial,
            current_fec_m: cfg.base_fec_m,
            loss_ewma_permille: 0.0,
            clean_intervals: 0,
            last_nack_ts_us: None,
            last_backoff_ts_us: None,
            nack_burst_count: 0,
            fec_window_start_us: 0,
            fec_window_events: 0,
        }
    }

    pub fn current_fec_m(&self) -> u16 {
        self.current_fec_m
    }

    pub fn current_bitrate_kbps(&self) -> u32 {
        self.current_bitrate_kbps
    }

    /// React immediately to a received Channel 0 `VideoNack`.
    pub fn on_nack(&mut self, missing_slices: u32, now_us: u64) -> LinkRecommendation {
        self.on_nack_with_severity(missing_slices, true, now_us)
    }

    /// React to loss telemetry while distinguishing FEC-recovered loss / jitter reordering
    /// (`is_unrecoverable == false`) from true congestion / unrecoverable frame drops
    /// (`is_unrecoverable == true`).
    pub fn on_nack_with_severity(
        &mut self,
        missing_slices: u32,
        is_unrecoverable: bool,
        now_us: u64,
    ) -> LinkRecommendation {
        let prev_bitrate = self.current_bitrate_kbps;

        // FEC-recovered packets on WAN links are often caused by benign jitter reordering
        // (parity shard arrives before the last data shard). Never slash bitrate on
        // FEC-recovered events alone; only record mild FEC pressure.
        if !is_unrecoverable {
            if now_us.saturating_sub(self.fec_window_start_us) >= 1_000_000 {
                self.fec_window_start_us = now_us;
                self.fec_window_events = 1;
            } else {
                self.fec_window_events = self.fec_window_events.saturating_add(1);
            }
            if self.fec_window_events >= 10 && self.current_fec_m < self.cfg.base_fec_m + 2 {
                self.current_fec_m = (self.current_fec_m + 1).min(self.cfg.max_fec_m);
            }
            return LinkRecommendation {
                target_bitrate_kbps: self.current_bitrate_kbps,
                fec_m: self.current_fec_m,
                bitrate_changed: false,
            };
        }

        // Unrecoverable frame drop / IDR request: real packet loss exceeding FEC or uplink congestion.
        self.clean_intervals = 0;
        let recent = self
            .last_nack_ts_us
            .map(|t| now_us.saturating_sub(t) < 2_500_000)
            .unwrap_or(false);
        self.nack_burst_count = if recent {
            self.nack_burst_count.saturating_add(1)
        } else {
            1
        };
        self.last_nack_ts_us = Some(now_us);

        let fec_bump = missing_slices.clamp(1, 2) as u16;
        self.current_fec_m =
            (self.current_fec_m.max(self.cfg.base_fec_m) + fec_bump).min(self.cfg.max_fec_m);

        // Enforce a 750ms backoff cooldown so duplicate IDR requests within 1 RTT cannot
        // stack multiple multiplicative cuts at once, while still converging below a bottleneck
        // within ~2 seconds.
        let backoff_ready = self
            .last_backoff_ts_us
            .map(|t| now_us.saturating_sub(t) >= 750_000)
            .unwrap_or(true);

        if backoff_ready && self.nack_burst_count >= 2 {
            let factor = if self.nack_burst_count >= 4 { 0.68 } else { 0.72 };
            let reduced = ((self.current_bitrate_kbps as f64) * factor).round() as u32;
            self.current_bitrate_kbps =
                reduced.clamp(self.cfg.min_bitrate_kbps, self.cfg.max_bitrate_kbps);
            self.last_backoff_ts_us = Some(now_us);
        }

        LinkRecommendation {
            target_bitrate_kbps: self.current_bitrate_kbps,
            fec_m: self.current_fec_m,
            bitrate_changed: self.current_bitrate_kbps != prev_bitrate,
        }
    }

    /// Periodic 1Hz clean-link tick for transports (such as Moonlight) that only emit
    /// loss/FEC notifications without periodic `BitrateHint` telemetry.
    pub fn on_clean_tick(&mut self, now_us: u64) -> LinkRecommendation {
        let prev_bitrate = self.current_bitrate_kbps;
        let quiet_us = self
            .last_nack_ts_us
            .map(|t| now_us.saturating_sub(t))
            .unwrap_or(u64::MAX);

        if quiet_us < 8_000_000 {
            return LinkRecommendation {
                target_bitrate_kbps: self.current_bitrate_kbps,
                fec_m: self.current_fec_m,
                bitrate_changed: false,
            };
        }

        self.clean_intervals = self.clean_intervals.saturating_add(1);
        if self.clean_intervals >= 2 && self.current_fec_m > self.cfg.base_fec_m {
            self.current_fec_m -= 1;
        }
        if self.clean_intervals >= 2 {
            let cap = self
                .cfg
                .initial_bitrate_kbps
                .clamp(self.cfg.min_bitrate_kbps, self.cfg.max_bitrate_kbps);
            if self.current_bitrate_kbps < cap {
                let step = ((self.current_bitrate_kbps as f64) * 0.04).max(250.0) as u32;
                self.current_bitrate_kbps = (self.current_bitrate_kbps + step).min(cap);
            }
        }

        LinkRecommendation {
            target_bitrate_kbps: self.current_bitrate_kbps,
            fec_m: self.current_fec_m,
            bitrate_changed: self.current_bitrate_kbps != prev_bitrate,
        }
    }

    /// Map current adaptive `fec_m` to a Moonlight FEC repair percentage (`base_pct`..=25%).
    /// Kept bounded so small low-bitrate frames do not suffer 40-55% FEC bandwidth bloat.
    pub fn recommended_moonlight_fec_pct(&self, base_pct: u8) -> u8 {
        let extra = self.current_fec_m.saturating_sub(self.cfg.base_fec_m) as u8;
        base_pct.saturating_add(extra).min(base_pct.saturating_add(5)).min(25)
    }

    /// Compute effective video encoder bitrate budget after accounting for extra FEC overhead
    /// above `base_fec_pct`, so boosting FEC never pushes total wire rate over a congested uplink.
    pub fn video_bitrate_with_fec_budget(&self, base_fec_pct: u8, active_fec_pct: u8) -> u32 {
        if active_fec_pct <= base_fec_pct {
            return self.current_bitrate_kbps;
        }
        let num = 100.0 + base_fec_pct as f64;
        let den = 100.0 + active_fec_pct as f64;
        let adjusted = ((self.current_bitrate_kbps as f64) * (num / den)).round() as u32;
        adjusted.clamp(self.cfg.min_bitrate_kbps, self.cfg.max_bitrate_kbps)
    }

    /// Periodic update from client `BitrateHint` or telemetry (~1Hz).
    pub fn on_link_metrics(
        &mut self,
        client_hint_kbps: Option<u32>,
        packet_loss_permille: u16,
        rtt_us: u32,
        now_us: u64,
    ) -> LinkRecommendation {
        let prev_bitrate = self.current_bitrate_kbps;
        self.loss_ewma_permille =
            0.7 * self.loss_ewma_permille + 0.3 * (packet_loss_permille as f64);

        let high_loss = packet_loss_permille >= 10 || self.loss_ewma_permille >= 8.0;
        let high_rtt = rtt_us > 25_000;

        if high_loss {
            self.clean_intervals = 0;
            let extra_fec = (packet_loss_permille / 10).max(1).min(self.cfg.max_fec_m);
            self.current_fec_m = (self.cfg.base_fec_m + extra_fec).min(self.cfg.max_fec_m);
            let next = ((self.current_bitrate_kbps as f64) * 0.85).round() as u32;
            self.current_bitrate_kbps = next.clamp(self.cfg.min_bitrate_kbps, self.cfg.max_bitrate_kbps);
        } else if high_rtt {
            self.clean_intervals = 0;
            self.current_fec_m = (self.cfg.base_fec_m + 1).min(self.cfg.max_fec_m);
        } else {
            self.clean_intervals = self.clean_intervals.saturating_add(1);
            // Relax FEC gradually back to baseline after sustained clean intervals.
            let nack_quiet = self
                .last_nack_ts_us
                .map(|t| now_us.saturating_sub(t) > 5_000_000)
                .unwrap_or(true);
            if nack_quiet && self.clean_intervals >= 3 && self.current_fec_m > self.cfg.base_fec_m {
                self.current_fec_m -= 1;
            }
            // Additive bitrate recovery (+5% per clean interval).
            if self.clean_intervals >= 2 {
                let target_cap = client_hint_kbps
                    .unwrap_or(self.cfg.max_bitrate_kbps)
                    .clamp(self.cfg.min_bitrate_kbps, self.cfg.max_bitrate_kbps);
                if self.current_bitrate_kbps < target_cap {
                    let step = ((self.current_bitrate_kbps as f64) * 0.05).max(1000.0) as u32;
                    self.current_bitrate_kbps =
                        (self.current_bitrate_kbps + step).min(target_cap);
                }
            }
        }

        if let Some(hint) = client_hint_kbps {
            let clamped = hint.clamp(self.cfg.min_bitrate_kbps, self.cfg.max_bitrate_kbps);
            if clamped < self.current_bitrate_kbps {
                self.current_bitrate_kbps = clamped;
            }
        }

        LinkRecommendation {
            target_bitrate_kbps: self.current_bitrate_kbps,
            fec_m: self.current_fec_m,
            bitrate_changed: self.current_bitrate_kbps != prev_bitrate,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ramps_fec_and_backs_off_on_loss_then_recovers() {
        let mut ctrl = AdaptiveLinkController::new(AdaptiveLinkConfig::default());
        assert_eq!(ctrl.current_fec_m(), 1);
        assert_eq!(ctrl.current_bitrate_kbps(), 80_000);

        // Two NACKs in quick succession -> boost FEC and cut bitrate
        ctrl.on_nack(1, 1_000_000);
        let rec = ctrl.on_nack(2, 1_500_000);
        assert!(rec.fec_m >= 3);
        assert!(rec.bitrate_changed);
        assert!(rec.target_bitrate_kbps < 80_000);

        // Clean intervals -> relax FEC back to 1 and recover bitrate
        let mut last = rec;
        for i in 1..=20u64 {
            last = ctrl.on_link_metrics(Some(80_000), 0, 1200, 10_000_000 + i * 1_000_000);
        }
        assert_eq!(last.fec_m, 1);
        assert_eq!(last.target_bitrate_kbps, 80_000);
    }

    #[test]
    fn benign_fec_reordering_does_not_slash_bitrate() {
        let mut ctrl = AdaptiveLinkController::new(AdaptiveLinkConfig {
            min_bitrate_kbps: 1_500,
            initial_bitrate_kbps: 10_000,
            max_bitrate_kbps: 10_000,
            base_fec_m: 1,
            max_fec_m: 6,
        });
        for i in 0..40u64 {
            let rec = ctrl.on_nack_with_severity(1, false, 1_000_000 + i * 25_000);
            assert!(!rec.bitrate_changed);
            assert_eq!(rec.target_bitrate_kbps, 10_000);
        }
        // Only true unrecoverable drops (IDR requests) trigger congestion backoff
        ctrl.on_nack_with_severity(2, true, 3_000_000);
        let rec = ctrl.on_nack_with_severity(2, true, 3_100_000);
        assert!(rec.bitrate_changed);
        assert!(rec.target_bitrate_kbps < 10_000);
    }
}
