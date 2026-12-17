use std::thread;
use std::time::Duration;

use waydeck_proto::VsyncFeedback;

use crate::now_us;
use crate::pll::{PllConfig, PllStatus, VirtualVsyncPll};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacingMode {
    /// Native Waydeck client: virtual VSync period locked to client DisplayLink phase via PLL.
    VirtualVsyncPll,
    /// Third-party fallback (e.g. Moonlight): fixed monotonic frame period with PLL bypassed.
    FixedPeriod,
}

#[derive(Debug, Clone, Copy)]
pub struct FrameTick {
    pub frame_seq: u64,
    pub scheduled_us: u64,
    pub actual_us: u64,
    pub overshoot_us: i64,
    pub period_us: f64,
}

/// High-precision dual-mode frame pacer driving either:
/// - `VirtualVsyncPll` (native Waydeck client with `wl_surface.frame` phase locking), or
/// - `FixedPeriod` (Moonlight fallback with zero PLL integral windup).
#[derive(Debug, Clone)]
pub struct FramePacer {
    mode: PacingMode,
    pll: VirtualVsyncPll,
    /// Floating-point next deadline accumulator (eliminates cumulative truncation drift at 60Hz/59.94Hz).
    next_deadline_us: Option<f64>,
    frame_seq: u64,
}

impl FramePacer {
    pub fn new(fps_num: u32, fps_den: u32, mode: PacingMode, pll_cfg: PllConfig) -> Self {
        let pll_enabled = mode == PacingMode::VirtualVsyncPll;
        Self {
            mode,
            pll: VirtualVsyncPll::new(fps_num, fps_den, pll_enabled, pll_cfg),
            next_deadline_us: None,
            frame_seq: 0,
        }
    }

    pub fn mode(&self) -> PacingMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: PacingMode) {
        self.mode = mode;
        self.pll.set_enabled(mode == PacingMode::VirtualVsyncPll);
    }

    pub fn set_refresh_rate(&mut self, fps_num: u32, fps_den: u32) {
        self.pll.set_refresh_rate(fps_num, fps_den);
    }

    pub fn on_vsync_feedback(&mut self, fb: &VsyncFeedback, now_server_us: u64) -> PllStatus {
        self.pll.on_feedback(fb, now_server_us)
    }

    pub fn pll_status(&self) -> PllStatus {
        self.pll.status()
    }

    /// Re-anchor the frame deadline to `now_server_us` (used after an event-driven
    /// catch-up capture on a missed/idle tick so the next tick is a full frame period away).
    pub fn reanchor(&mut self, now_server_us: u64) {
        self.next_deadline_us = Some(now_server_us as f64);
    }

    /// Compute the next deadline in server monotonic microseconds without sleeping
    /// (useful for event-loop timers such as `calloop` in Smithay).
    pub fn advance_deadline(&mut self, now_server_us: u64) -> (u64, f64) {
        let period = self.pll.next_period_us(now_server_us);
        let now_f = now_server_us as f64;
        let next = match self.next_deadline_us {
            None => now_f + period,
            Some(prev) => {
                let candidate = prev + period;
                // If we fell behind by more than 1.5 frames (e.g. pause/stall, or the
                // encode/capture pipeline is slower than the target refresh rate), skip the
                // missed ticks and make this frame due immediately. Anchoring the *following*
                // tick to `now` avoids both a catch-up burst and stacking a fresh full frame
                // period on top of an already-overrunning producer (120 Hz target + 20 ms
                // encode used to collapse to ~32 FPS because every late frame slept again).
                if candidate + period * 0.5 < now_f {
                    now_f
                } else {
                    candidate
                }
            }
        };
        self.next_deadline_us = Some(next);
        (next.round() as u64, period)
    }

    /// Wait until the next frame tick with coarse sleep + short spin for sub-100us accuracy.
    pub fn wait_next_tick(&mut self) -> FrameTick {
        let start = now_us();
        let (target_us, period_us) = self.advance_deadline(start);
        sleep_until_us(target_us);
        let actual_us = now_us();
        let seq = self.frame_seq;
        self.frame_seq += 1;
        FrameTick {
            frame_seq: seq,
            scheduled_us: target_us,
            actual_us,
            overshoot_us: actual_us as i64 - target_us as i64,
            period_us,
        }
    }
}

/// Sleep until monotonic timestamp `target_us` with sub-100us wakeup precision.
pub fn sleep_until_us(target_us: u64) {
    const SPIN_GUARD_US: u64 = 400;
    loop {
        let now = now_us();
        if now >= target_us {
            return;
        }
        let remaining = target_us - now;
        if remaining > SPIN_GUARD_US {
            thread::sleep(Duration::from_micros(remaining - SPIN_GUARD_US));
        } else if remaining > 50 {
            thread::yield_now();
        } else {
            std::hint::spin_loop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractional_60hz_has_zero_cumulative_drift() {
        let mut pacer = FramePacer::new(60, 1, PacingMode::FixedPeriod, PllConfig::default());
        let start = 1_000_000u64;
        let mut last = start;
        for _ in 0..600 {
            let (deadline, _) = pacer.advance_deadline(last);
            last = deadline;
        }
        // 600 frames at 60 Hz must equal exactly 10,000,000 us!
        assert_eq!(last - start, 10_000_000);
    }

    #[test]
    fn overrunning_producer_never_stacks_a_full_period_sleep() {
        let mut pacer = FramePacer::new(120, 1, PacingMode::FixedPeriod, PllConfig::default());
        let mut now = 1_000_000u64;
        let (first_deadline, _) = pacer.advance_deadline(now);
        assert_eq!(first_deadline, now + 8_333);

        // Simulate a capture+encode pipeline that consistently takes 20 ms at 120 Hz.
        // Every late tick must be due immediately instead of being re-anchored one full
        // period into the future (which collapsed output to ~32 FPS).
        let mut previous = first_deadline;
        now = first_deadline;
        for _ in 0..20 {
            now += 20_000;
            let (deadline, period) = pacer.advance_deadline(now);
            assert!((period - 8_333.333_f64).abs() < 0.01);
            assert!(
                deadline <= now,
                "late tick must be due immediately, got {deadline} > {now} (prev {previous})"
            );
            previous = deadline;
        }

        // Once the producer catches up, pacing resumes with a single normal period.
        let (next_deadline, _) = pacer.advance_deadline(now);
        assert_eq!(next_deadline, now + 8_333);
    }
}
