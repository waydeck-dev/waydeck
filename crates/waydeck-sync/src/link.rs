use serde::{Deserialize, Serialize};

/// Selectable link adaptation / bitrate control strategy.
///
/// Allows trading image quality for frame-pacing stability on unstable or low-throughput links.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RateControlStrategy {
    /// Fixed bitrate and baseline FEC (no automatic server-side throttling).
    Fixed,
    /// Quality-first: conservative backoff only under sustained severe loss, faster recovery.
    Quality,
    /// Balanced dynamic bitrate (default): backs off on real congestion while ignoring benign jitter reordering.
    #[default]
    Balanced,
    /// Smoothness-first (aggressive ABR): reacts immediately to instability/high RTT, allows deeper
    /// bitrate reduction and stronger FEC to keep frame delivery smooth at reduced image quality.
    Smooth,
}

impl RateControlStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fixed => "fixed",
            Self::Quality => "quality",
            Self::Balanced => "balanced",
            Self::Smooth => "smooth",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "fixed" | "cbr" | "static" => Some(Self::Fixed),
            "quality" | "quality_first" | "quality-first" => Some(Self::Quality),
            "balanced" | "dynamic" | "abr" | "auto" => Some(Self::Balanced),
            "smooth" | "smooth_first" | "smooth-first" | "stability" | "low_latency" => {
                Some(Self::Smooth)
            }
            _ => None,
        }
    }

    fn params(self) -> StrategyParams {
        match self {
            Self::Fixed => StrategyParams {
                dynamic_enabled: false,
                min_nack_burst_for_backoff: u32::MAX,
                backoff_factor: 1.0,
                severe_backoff_factor: 1.0,
                backoff_cooldown_us: u64::MAX,
                apply_cooldown_us: u64::MAX,
                apply_min_delta_pct: 1.0,
                fec_reorder_window_threshold: u32::MAX,
                moonlight_fec_max_extra_pct: 0,
                moonlight_fec_hard_cap_pct: 25,
                clean_quiet_us: u64::MAX,
                recovery_step_pct: 0.0,
                recovery_min_step_kbps: 0.0,
                recovery_min_delta_pct: 1.0,
                recovery_apply_cooldown_us: u64::MAX,
                high_loss_factor: 1.0,
                high_rtt_us: u32::MAX,
                backoff_on_high_rtt: false,
            },
            Self::Quality => StrategyParams {
                dynamic_enabled: true,
                min_nack_burst_for_backoff: 3,
                backoff_factor: 0.85,
                severe_backoff_factor: 0.78,
                backoff_cooldown_us: 1_200_000,
                apply_cooldown_us: 1_200_000,
                apply_min_delta_pct: 0.10,
                fec_reorder_window_threshold: 16,
                moonlight_fec_max_extra_pct: 3,
                moonlight_fec_hard_cap_pct: 25,
                clean_quiet_us: 5_000_000,
                recovery_step_pct: 0.08,
                recovery_min_step_kbps: 500.0,
                recovery_min_delta_pct: 0.10,
                recovery_apply_cooldown_us: 2_000_000,
                high_loss_factor: 0.90,
                high_rtt_us: 40_000,
                backoff_on_high_rtt: false,
            },
            Self::Balanced => StrategyParams {
                dynamic_enabled: true,
                min_nack_burst_for_backoff: 2,
                backoff_factor: 0.72,
                severe_backoff_factor: 0.68,
                backoff_cooldown_us: 750_000,
                apply_cooldown_us: 800_000,
                apply_min_delta_pct: 0.08,
                fec_reorder_window_threshold: 10,
                moonlight_fec_max_extra_pct: 5,
                moonlight_fec_hard_cap_pct: 25,
                clean_quiet_us: 8_000_000,
                recovery_step_pct: 0.04,
                recovery_min_step_kbps: 250.0,
                recovery_min_delta_pct: 0.12,
                recovery_apply_cooldown_us: 2_500_000,
                high_loss_factor: 0.85,
                high_rtt_us: 25_000,
                backoff_on_high_rtt: false,
            },
            Self::Smooth => StrategyParams {
                dynamic_enabled: true,
                min_nack_burst_for_backoff: 1,
                backoff_factor: 0.60,
                severe_backoff_factor: 0.50,
                backoff_cooldown_us: 500_000,
                apply_cooldown_us: 500_000,
                apply_min_delta_pct: 0.06,
                fec_reorder_window_threshold: 6,
                moonlight_fec_max_extra_pct: 10,
                moonlight_fec_hard_cap_pct: 30,
                clean_quiet_us: 14_000_000,
                recovery_step_pct: 0.02,
                recovery_min_step_kbps: 150.0,
                recovery_min_delta_pct: 0.15,
                recovery_apply_cooldown_us: 4_000_000,
                high_loss_factor: 0.70,
                high_rtt_us: 18_000,
                backoff_on_high_rtt: true,
            },
        }
    }

    pub fn backoff_apply_gate(self) -> (f64, u64) {
        let p = self.params();
        (p.apply_min_delta_pct, p.apply_cooldown_us)
    }

    pub fn recovery_apply_gate(self) -> (f64, u64) {
        let p = self.params();
        (p.recovery_min_delta_pct, p.recovery_apply_cooldown_us)
    }
}

#[derive(Debug, Clone, Copy)]
struct StrategyParams {
    dynamic_enabled: bool,
    min_nack_burst_for_backoff: u32,
    backoff_factor: f64,
    severe_backoff_factor: f64,
    backoff_cooldown_us: u64,
    apply_cooldown_us: u64,
    apply_min_delta_pct: f64,
    fec_reorder_window_threshold: u32,
    moonlight_fec_max_extra_pct: u8,
    moonlight_fec_hard_cap_pct: u8,
    clean_quiet_us: u64,
    recovery_step_pct: f64,
    recovery_min_step_kbps: f64,
    recovery_min_delta_pct: f64,
    recovery_apply_cooldown_us: u64,
    high_loss_factor: f64,
    high_rtt_us: u32,
    backoff_on_high_rtt: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct AdaptiveLinkConfig {
    pub strategy: RateControlStrategy,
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
            strategy: RateControlStrategy::Balanced,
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

/// Snapshot of the adaptive bitrate backoff state.
///
/// Callers gate encoder reconfiguration behind cooldown / min-delta checks. If a proposed
/// backoff is rejected or the encoder rejects the new bitrate, the checkpoint lets them
/// roll back `current_bitrate_kbps` / `last_backoff_ts_us` so the controller always cuts
/// from the bitrate the encoder is actually producing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitrateCheckpoint {
    bitrate_kbps: u32,
    last_backoff_ts_us: Option<u64>,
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

    pub fn strategy(&self) -> RateControlStrategy {
        self.cfg.strategy
    }

    /// Hot-switch the active rate-control strategy without resetting session state.
    pub fn set_strategy(&mut self, strategy: RateControlStrategy) {
        self.cfg.strategy = strategy;
        if strategy == RateControlStrategy::Fixed {
            let cap = self
                .cfg
                .initial_bitrate_kbps
                .clamp(self.cfg.min_bitrate_kbps, self.cfg.max_bitrate_kbps);
            self.current_bitrate_kbps = cap;
            self.current_fec_m = self.cfg.base_fec_m;
            self.nack_burst_count = 0;
        }
    }

    /// Update the user's manual target/cap bitrate (e.g. from WebUI slider).
    pub fn set_user_bitrate_cap(&mut self, bitrate_kbps: u32) {
        let clamped = bitrate_kbps.clamp(self.cfg.min_bitrate_kbps, self.cfg.max_bitrate_kbps);
        self.cfg.initial_bitrate_kbps = clamped;
        self.current_bitrate_kbps = clamped;
    }

    pub fn current_fec_m(&self) -> u16 {
        self.current_fec_m
    }

    pub fn current_bitrate_kbps(&self) -> u32 {
        self.current_bitrate_kbps
    }

    /// Capture the bitrate backoff state before a proposal that may not be applied.
    pub fn bitrate_checkpoint(&self) -> BitrateCheckpoint {
        BitrateCheckpoint {
            bitrate_kbps: self.current_bitrate_kbps,
            last_backoff_ts_us: self.last_backoff_ts_us,
        }
    }

    /// Restore a previously captured bitrate checkpoint after a backoff proposal could not
    /// be applied to the encoder. FEC state is intentionally left untouched because FEC
    /// tuning is applied independently of the encoder bitrate gate.
    pub fn restore_bitrate_checkpoint(&mut self, checkpoint: BitrateCheckpoint) {
        self.current_bitrate_kbps = checkpoint.bitrate_kbps;
        self.last_backoff_ts_us = checkpoint.last_backoff_ts_us;
    }

    /// Effective minimum bitrate floor for the active strategy.
    /// `Smooth` allows dipping lower (800 kbps) to prioritize fluidity over detail;
    /// `Quality` enforces a higher floor (40% of cap, min 1500 kbps).
    fn effective_min_bitrate_kbps(&self) -> u32 {
        match self.cfg.strategy {
            RateControlStrategy::Fixed => self
                .cfg
                .initial_bitrate_kbps
                .clamp(self.cfg.min_bitrate_kbps, self.cfg.max_bitrate_kbps),
            RateControlStrategy::Quality => {
                let floor_40 = ((self.cfg.initial_bitrate_kbps as f64) * 0.40).round() as u32;
                floor_40
                    .max(self.cfg.min_bitrate_kbps)
                    .min(self.cfg.max_bitrate_kbps)
            }
            RateControlStrategy::Balanced => self.cfg.min_bitrate_kbps,
            RateControlStrategy::Smooth => self.cfg.min_bitrate_kbps.min(800),
        }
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
        let p = self.cfg.strategy.params();
        if !p.dynamic_enabled {
            return LinkRecommendation {
                target_bitrate_kbps: self.current_bitrate_kbps,
                fec_m: self.current_fec_m,
                bitrate_changed: false,
            };
        }

        let prev_bitrate = self.current_bitrate_kbps;

        // FEC-recovered packets on WAN links are often caused by benign jitter reordering
        // (parity shard arrives before the last data shard). Never slash bitrate on
        // FEC-recovered events alone; only record mild FEC pressure.
        if !is_unrecoverable {
            self.last_nack_ts_us = Some(now_us);
            if now_us.saturating_sub(self.fec_window_start_us) >= 1_000_000 {
                self.fec_window_start_us = now_us;
                self.fec_window_events = 1;
            } else {
                self.fec_window_events = self.fec_window_events.saturating_add(1);
            }
            if self.fec_window_events >= p.fec_reorder_window_threshold
                && self.current_fec_m < self.cfg.base_fec_m + 2
            {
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

        // Enforce strategy backoff cooldown so duplicate IDR requests within 1 RTT cannot
        // stack multiple multiplicative cuts at once.
        let backoff_ready = self
            .last_backoff_ts_us
            .map(|t| now_us.saturating_sub(t) >= p.backoff_cooldown_us)
            .unwrap_or(true);

        if backoff_ready && self.nack_burst_count >= p.min_nack_burst_for_backoff {
            let factor = if self.nack_burst_count >= p.min_nack_burst_for_backoff.saturating_add(2)
            {
                p.severe_backoff_factor
            } else {
                p.backoff_factor
            };
            let min_kbps = self.effective_min_bitrate_kbps();
            let reduced = ((self.current_bitrate_kbps as f64) * factor).round() as u32;
            self.current_bitrate_kbps = reduced.clamp(min_kbps, self.cfg.max_bitrate_kbps);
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
        let p = self.cfg.strategy.params();
        if !p.dynamic_enabled {
            return LinkRecommendation {
                target_bitrate_kbps: self.current_bitrate_kbps,
                fec_m: self.current_fec_m,
                bitrate_changed: false,
            };
        }

        let prev_bitrate = self.current_bitrate_kbps;
        let quiet_us = self
            .last_nack_ts_us
            .map(|t| now_us.saturating_sub(t))
            .unwrap_or(u64::MAX);

        if quiet_us < p.clean_quiet_us {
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
                .clamp(self.effective_min_bitrate_kbps(), self.cfg.max_bitrate_kbps);
            if self.current_bitrate_kbps < cap {
                let step = ((self.current_bitrate_kbps as f64) * p.recovery_step_pct)
                    .max(p.recovery_min_step_kbps) as u32;
                self.current_bitrate_kbps = (self.current_bitrate_kbps + step).min(cap);
            }
        }

        LinkRecommendation {
            target_bitrate_kbps: self.current_bitrate_kbps,
            fec_m: self.current_fec_m,
            bitrate_changed: self.current_bitrate_kbps != prev_bitrate,
        }
    }

    /// Map current adaptive `fec_m` to a Moonlight FEC repair percentage according to strategy.
    pub fn recommended_moonlight_fec_pct(&self, base_pct: u8) -> u8 {
        let p = self.cfg.strategy.params();
        if !p.dynamic_enabled {
            return base_pct;
        }
        let extra = self.current_fec_m.saturating_sub(self.cfg.base_fec_m) as u8;
        base_pct
            .saturating_add(extra)
            .min(base_pct.saturating_add(p.moonlight_fec_max_extra_pct))
            .min(p.moonlight_fec_hard_cap_pct)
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
        adjusted.clamp(self.effective_min_bitrate_kbps(), self.cfg.max_bitrate_kbps)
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
        let p = self.cfg.strategy.params();
        if !p.dynamic_enabled {
            if let Some(hint) = client_hint_kbps {
                let clamped = hint.clamp(self.cfg.min_bitrate_kbps, self.cfg.max_bitrate_kbps);
                if clamped < self.current_bitrate_kbps {
                    self.current_bitrate_kbps = clamped;
                }
            }
            return LinkRecommendation {
                target_bitrate_kbps: self.current_bitrate_kbps,
                fec_m: self.current_fec_m,
                bitrate_changed: self.current_bitrate_kbps != prev_bitrate,
            };
        }

        self.loss_ewma_permille =
            0.7 * self.loss_ewma_permille + 0.3 * (packet_loss_permille as f64);

        let high_loss = packet_loss_permille >= 10 || self.loss_ewma_permille >= 8.0;
        let high_rtt = rtt_us > p.high_rtt_us;
        let min_kbps = self.effective_min_bitrate_kbps();

        if high_loss {
            self.clean_intervals = 0;
            let extra_fec = (packet_loss_permille / 10).max(1).min(self.cfg.max_fec_m);
            self.current_fec_m = (self.cfg.base_fec_m + extra_fec).min(self.cfg.max_fec_m);
            let next = ((self.current_bitrate_kbps as f64) * p.high_loss_factor).round() as u32;
            self.current_bitrate_kbps = next.clamp(min_kbps, self.cfg.max_bitrate_kbps);
        } else if high_rtt {
            self.clean_intervals = 0;
            self.current_fec_m = (self.cfg.base_fec_m + 1).min(self.cfg.max_fec_m);
            if p.backoff_on_high_rtt {
                let next = ((self.current_bitrate_kbps as f64) * 0.95).round() as u32;
                self.current_bitrate_kbps = next.clamp(min_kbps, self.cfg.max_bitrate_kbps);
            }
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
            // Additive bitrate recovery.
            if self.clean_intervals >= 2 {
                let target_cap = client_hint_kbps
                    .unwrap_or(self.cfg.max_bitrate_kbps)
                    .clamp(min_kbps, self.cfg.max_bitrate_kbps);
                if self.current_bitrate_kbps < target_cap {
                    let step = ((self.current_bitrate_kbps as f64) * p.recovery_step_pct.max(0.05))
                        .max(1000.0) as u32;
                    self.current_bitrate_kbps =
                        (self.current_bitrate_kbps + step).min(target_cap);
                }
            }
        }

        if let Some(hint) = client_hint_kbps {
            let clamped = hint.clamp(min_kbps, self.cfg.max_bitrate_kbps);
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
            strategy: RateControlStrategy::Balanced,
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

    #[test]
    fn fixed_strategy_locks_bitrate_and_fec() {
        let mut ctrl = AdaptiveLinkController::new(AdaptiveLinkConfig {
            strategy: RateControlStrategy::Fixed,
            min_bitrate_kbps: 1_500,
            initial_bitrate_kbps: 40_000,
            max_bitrate_kbps: 80_000,
            base_fec_m: 1,
            max_fec_m: 6,
        });
        for i in 0..5u64 {
            let rec = ctrl.on_nack(3, 1_000_000 + i * 1_000_000);
            assert!(!rec.bitrate_changed);
            assert_eq!(rec.target_bitrate_kbps, 40_000);
            assert_eq!(rec.fec_m, 1);
        }
        assert_eq!(ctrl.recommended_moonlight_fec_pct(20), 20);
    }

    #[test]
    fn smooth_strategy_reacts_faster_and_allows_lower_floor() {
        let mut ctrl = AdaptiveLinkController::new(AdaptiveLinkConfig {
            strategy: RateControlStrategy::Smooth,
            min_bitrate_kbps: 1_500,
            initial_bitrate_kbps: 10_000,
            max_bitrate_kbps: 10_000,
            base_fec_m: 1,
            max_fec_m: 6,
        });
        // Single unrecoverable drop triggers immediate backoff in Smooth mode
        let rec = ctrl.on_nack_with_severity(2, true, 1_000_000);
        assert!(rec.bitrate_changed);
        assert_eq!(rec.target_bitrate_kbps, 6_000);

        // Sustained drops can reduce bitrate down to 800 kbps to protect fluidity
        let mut ts = 2_000_000u64;
        for _ in 0..10 {
            ctrl.on_nack_with_severity(2, true, ts);
            ts += 600_000;
        }
        assert_eq!(ctrl.current_bitrate_kbps(), 800);
        // Stronger FEC ceiling allowed in Smooth mode
        assert!(ctrl.recommended_moonlight_fec_pct(20) <= 30);
    }

    #[test]
    fn bitrate_checkpoint_rolls_back_unapplied_backoff() {
        let mut ctrl = AdaptiveLinkController::new(AdaptiveLinkConfig {
            strategy: RateControlStrategy::Smooth,
            min_bitrate_kbps: 1_500,
            initial_bitrate_kbps: 10_000,
            max_bitrate_kbps: 10_000,
            base_fec_m: 1,
            max_fec_m: 6,
        });
        let checkpoint = ctrl.bitrate_checkpoint();
        let rec = ctrl.on_nack_with_severity(2, true, 1_000_000);
        assert!(rec.bitrate_changed);
        assert_eq!(ctrl.current_bitrate_kbps(), 6_000);

        // Encoder rejected / gate deferred the backoff -> controller bitrate rolls back,
        // while FEC pressure from the loss event remains applied.
        ctrl.restore_bitrate_checkpoint(checkpoint);
        assert_eq!(ctrl.current_bitrate_kbps(), 10_000);
        assert_eq!(ctrl.current_fec_m(), 3);

        // A later accepted backoff cuts from the real bitrate, not the discarded target.
        let rec = ctrl.on_nack_with_severity(2, true, 3_000_000);
        assert_eq!(rec.target_bitrate_kbps, 6_000);
    }

    #[test]
    fn fec_recovered_feedback_raises_fec_but_never_bitrate() {
        let mut ctrl = AdaptiveLinkController::new(AdaptiveLinkConfig {
            strategy: RateControlStrategy::Balanced,
            min_bitrate_kbps: 1_500,
            initial_bitrate_kbps: 10_000,
            max_bitrate_kbps: 10_000,
            base_fec_m: 1,
            max_fec_m: 6,
        });
        for i in 0..12u64 {
            let rec = ctrl.on_nack_with_severity(1, false, 1_000_000 + i * 20_000);
            assert!(!rec.bitrate_changed);
            assert_eq!(rec.target_bitrate_kbps, 10_000);
        }
        assert_eq!(ctrl.current_fec_m(), 3);
        assert_eq!(ctrl.recommended_moonlight_fec_pct(20), 22);

        // Recovered-loss feedback counts as link activity, so clean tick must not
        // immediately relax FEC while loss continues.
        ctrl.on_clean_tick(1_300_000);
        assert_eq!(ctrl.current_fec_m(), 3);

        // After sustained quiet, FEC relaxes back to baseline.
        for i in 0..10u64 {
            ctrl.on_clean_tick(10_000_000 + i * 1_000_000);
        }
        assert_eq!(ctrl.current_fec_m(), 1);
    }

    #[test]
    fn quality_strategy_keeps_higher_floor_and_tolerates_brief_nack() {
        let mut ctrl = AdaptiveLinkController::new(AdaptiveLinkConfig {
            strategy: RateControlStrategy::Quality,
            min_bitrate_kbps: 1_500,
            initial_bitrate_kbps: 20_000,
            max_bitrate_kbps: 20_000,
            base_fec_m: 1,
            max_fec_m: 6,
        });
        // First two unrecoverable drops should not slash bitrate yet
        assert!(!ctrl.on_nack_with_severity(1, true, 1_000_000).bitrate_changed);
        assert!(!ctrl.on_nack_with_severity(1, true, 1_500_000).bitrate_changed);
        // Third triggers conservative backoff
        let rec = ctrl.on_nack_with_severity(1, true, 2_000_000);
        assert!(rec.bitrate_changed);
        assert_eq!(rec.target_bitrate_kbps, 17_000);
    }
}
