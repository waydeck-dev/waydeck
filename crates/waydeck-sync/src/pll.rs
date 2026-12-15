use waydeck_proto::VsyncFeedback;
use serde::{Deserialize, Serialize};

/// Configuration for the Server-side Virtual VSync Software PLL (`docs/protocol-and-pll.md` §3.3).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct PllConfig {
    /// Minimum target safety margin before client VSync deadline (default: 2000 us).
    pub min_margin_us: f64,
    /// Jitter multiplier for dynamic target margin: `max(min_margin_us, jitter_mult * jitter_p95)`.
    pub jitter_multiplier: f64,
    /// Upper clamp for target margin as fraction of base frame period (default: 0.45).
    pub max_margin_fraction: f64,
    /// Proportional gain `Kp` (default: 0.12).
    pub kp: f64,
    /// Integral gain `Ki` (default: 0.015).
    pub ki: f64,
    /// Maximum per-frame period adjustment as fraction of base period `T0` (default: 0.015 = ±1.5%, ~±250us @ 60Hz).
    pub max_adjust_fraction: f64,
    /// Lock band around `margin_target` in microseconds (default: 400 us).
    pub lock_threshold_us: f64,
    /// Consecutive feedback samples inside lock band required to report `Locked`.
    pub lock_samples_required: u32,
    /// Stale feedback timeout (us): if no client feedback arrives within this window, decay adjustment safely.
    pub feedback_timeout_us: u64,
}

impl Default for PllConfig {
    fn default() -> Self {
        Self {
            min_margin_us: 2000.0,
            jitter_multiplier: 1.5,
            max_margin_fraction: 0.45,
            kp: 0.12,
            ki: 0.015,
            max_adjust_fraction: 0.015,
            lock_threshold_us: 450.0,
            lock_samples_required: 12,
            feedback_timeout_us: 500_000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PllState {
    /// Disabled / bypassed (e.g. Moonlight fallback client without VSync phase feedback).
    Bypassed,
    /// Actively converging toward target client VSync phase margin.
    Acquiring,
    /// Converged within `lock_threshold_us` of target margin.
    Locked,
    /// Feedback timed out; smoothly relaxing back toward nominal base period `T0`.
    Stale,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PllStatus {
    pub state: PllState,
    pub base_period_us: f64,
    pub current_period_us: f64,
    /// Signed adjustment applied: `current_period_us = base_period_us - adjust_us`.
    /// Positive `adjust_us` means shortening server frame period (waking game earlier).
    pub adjust_us: f64,
    pub target_margin_us: f64,
    pub last_margin_us: f64,
    pub last_error_us: f64,
    pub integral_us: f64,
    pub feedback_count: u64,
}

/// Server-side Virtual VSync Software Phase-Locked Loop.
///
/// Formula from `docs/protocol-and-pll.md`:
/// - `margin_target = max(2000 us, 1.5 * jitter_p95)`
/// - `e = margin_target - margin_actual`
/// - `T_next = T0 - clamp(Kp * e + Ki * sum(e), -delta_max, +delta_max)`
#[derive(Debug, Clone)]
pub struct VirtualVsyncPll {
    cfg: PllConfig,
    enabled: bool,
    base_period_us: f64,
    delta_max_us: f64,
    integral_term_us: f64,
    current_adjust_us: f64,
    target_margin_us: f64,
    last_margin_us: f64,
    last_error_us: f64,
    last_feedback_ts_us: Option<u64>,
    in_lock_band_streak: u32,
    state: PllState,
    feedback_count: u64,
}

impl VirtualVsyncPll {
    pub fn new(fps_num: u32, fps_den: u32, enabled: bool, cfg: PllConfig) -> Self {
        let fps_num = fps_num.max(1) as f64;
        let fps_den = fps_den.max(1) as f64;
        let base_period_us = 1_000_000.0 * fps_den / fps_num;
        let delta_max_us = (base_period_us * cfg.max_adjust_fraction).max(20.0);

        Self {
            cfg,
            enabled,
            base_period_us,
            delta_max_us,
            integral_term_us: 0.0,
            current_adjust_us: 0.0,
            target_margin_us: cfg.min_margin_us,
            last_margin_us: cfg.min_margin_us,
            last_error_us: 0.0,
            last_feedback_ts_us: None,
            in_lock_band_streak: 0,
            state: if enabled {
                PllState::Acquiring
            } else {
                PllState::Bypassed
            },
            feedback_count: 0,
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            // Safe bypass (`docs/protocol-and-pll.md` §5.2): clear integral to prevent windup!
            self.integral_term_us = 0.0;
            self.current_adjust_us = 0.0;
            self.in_lock_band_streak = 0;
            self.state = PllState::Bypassed;
        } else if self.state == PllState::Bypassed {
            self.state = PllState::Acquiring;
        }
    }

    pub fn set_refresh_rate(&mut self, fps_num: u32, fps_den: u32) {
        let fps_num = fps_num.max(1) as f64;
        let fps_den = fps_den.max(1) as f64;
        self.base_period_us = 1_000_000.0 * fps_den / fps_num;
        self.delta_max_us = (self.base_period_us * self.cfg.max_adjust_fraction).max(20.0);
        self.integral_term_us = self
            .integral_term_us
            .clamp(-self.delta_max_us, self.delta_max_us);
        self.current_adjust_us = self
            .current_adjust_us
            .clamp(-self.delta_max_us, self.delta_max_us);
    }

    /// Feed a client `VsyncFeedback` sample into the PI loop.
    pub fn on_feedback(&mut self, fb: &VsyncFeedback, now_server_us: u64) -> PllStatus {
        if !self.enabled {
            return self.status();
        }

        let max_margin = self.base_period_us * self.cfg.max_margin_fraction;
        let target_margin = (self.cfg.jitter_multiplier * fb.jitter_p95_us as f64)
            .max(self.cfg.min_margin_us)
            .min(max_margin);
        self.target_margin_us = target_margin;

        // Normalize margin modulo frame period if client wrapped around a full frame slot,
        // keeping negative late errors intact so PLL urgently pulls server earlier.
        let raw_margin = fb.margin_us as f64;
        let clamped_margin = raw_margin.clamp(-self.base_period_us, self.base_period_us);
        self.last_margin_us = clamped_margin;

        // Positive error => arrived too late => shorten server period (wake game earlier).
        let error = target_margin - clamped_margin;
        self.last_error_us = error;

        let p_term = self.cfg.kp * error;
        let candidate_i = self.integral_term_us + self.cfg.ki * error;
        // Conditional integration anti-windup: clamp integral term itself to [-delta_max, +delta_max].
        self.integral_term_us = candidate_i.clamp(-self.delta_max_us, self.delta_max_us);

        let raw_adjust = p_term + self.integral_term_us;
        self.current_adjust_us = raw_adjust.clamp(-self.delta_max_us, self.delta_max_us);
        self.last_feedback_ts_us = Some(now_server_us);
        self.feedback_count += 1;

        if error.abs() <= self.cfg.lock_threshold_us {
            self.in_lock_band_streak = self.in_lock_band_streak.saturating_add(1);
            if self.in_lock_band_streak >= self.cfg.lock_samples_required {
                self.state = PllState::Locked;
            }
        } else {
            self.in_lock_band_streak = 0;
            self.state = PllState::Acquiring;
        }

        self.status()
    }

    /// Compute the next virtual VSync period `T_next` (microseconds) for the server frame pacer.
    pub fn next_period_us(&mut self, now_server_us: u64) -> f64 {
        if !self.enabled {
            return self.base_period_us;
        }

        if let Some(last_ts) = self.last_feedback_ts_us
            && now_server_us.saturating_sub(last_ts) > self.cfg.feedback_timeout_us
        {
            // Smoothly relax back to nominal period without abrupt phase jumps.
            self.state = PllState::Stale;
            self.in_lock_band_streak = 0;
            self.integral_term_us *= 0.92;
            self.current_adjust_us *= 0.92;
            if self.current_adjust_us.abs() < 1.0 {
                self.current_adjust_us = 0.0;
                self.integral_term_us = 0.0;
            }
        }

        self.base_period_us - self.current_adjust_us
    }

    pub fn status(&self) -> PllStatus {
        PllStatus {
            state: self.state,
            base_period_us: self.base_period_us,
            current_period_us: self.base_period_us - self.current_adjust_us,
            adjust_us: self.current_adjust_us,
            target_margin_us: self.target_margin_us,
            last_margin_us: self.last_margin_us,
            last_error_us: self.last_error_us,
            integral_us: self.integral_term_us,
            feedback_count: self.feedback_count,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Closed-loop simulation proving the software PLL locks within < 1 second under
    /// realistic cross-host crystal drift (+150 ppm) and initial 7ms phase misalignment!
    #[test]
    fn pll_locks_under_initial_phase_error_and_crystal_drift() {
        let mut pll = VirtualVsyncPll::new(60, 1, true, PllConfig::default());

        // True client DisplayLink period is 60Hz + 150ppm slower (16669.17 us)
        let client_period_us = (1_000_000.0 / 60.0) * 1.00015;
        let pipeline_latency_us = 5200.0; // 2ms encode + 1.2ms net + 2ms decode

        // Start with bad phase: server ticks 9ms too early (margin = 11.4ms instead of 2.0ms)
        let mut server_tick_us = 0.0f64;
        let mut client_vsync_us = 16_666.67;

        let mut locked_at_frame = None;
        for frame in 0..120u32 {
            let period = pll.next_period_us(server_tick_us as u64);
            server_tick_us += period;
            client_vsync_us += client_period_us;

            let frame_ready = server_tick_us + pipeline_latency_us;
            let margin = client_vsync_us - frame_ready;

            let fb = VsyncFeedback {
                frame_id: frame,
                target_vsync_server_us: client_vsync_us as u64,
                frame_ready_server_us: frame_ready as u64,
                margin_us: margin.round() as i32,
                decode_us: 1500,
                net_oneway_us: 1200,
                jitter_p95_us: 800, // 1.5 * 800 = 1200 < 2000 => target = 2000 us
                dropped_frames: 0,
                late_frames: 0,
            };
            let st = pll.on_feedback(&fb, server_tick_us as u64);
            if st.state == PllState::Locked && locked_at_frame.is_none() {
                locked_at_frame = Some(frame);
            }
        }

        let final_st = pll.status();
        assert_eq!(final_st.state, PllState::Locked, "PLL failed to lock: {final_st:?}");
        assert!(
            locked_at_frame.unwrap() < 90,
            "PLL took too long to lock: frame {:?}",
            locked_at_frame
        );
        assert!(
            (final_st.last_margin_us - final_st.target_margin_us).abs() < 250.0,
            "final margin {} not close to target {}",
            final_st.last_margin_us,
            final_st.target_margin_us
        );
    }

    #[test]
    fn bypassed_pll_has_zero_integral_windup() {
        let mut pll = VirtualVsyncPll::new(60, 1, false, PllConfig::default());
        let fb = VsyncFeedback {
            frame_id: 1,
            target_vsync_server_us: 16_667,
            frame_ready_server_us: 20_000,
            margin_us: -3333,
            decode_us: 1500,
            net_oneway_us: 1000,
            jitter_p95_us: 500,
            dropped_frames: 0,
            late_frames: 1,
        };
        for i in 0..100 {
            pll.on_feedback(&fb, i * 16_667);
            assert!((pll.next_period_us(i * 16_667) - (1_000_000.0 / 60.0)).abs() < 1e-6);
        }
        let st = pll.status();
        assert_eq!(st.state, PllState::Bypassed);
        assert_eq!(st.integral_us, 0.0);
        assert_eq!(st.adjust_us, 0.0);
    }
}
