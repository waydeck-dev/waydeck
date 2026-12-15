use std::collections::VecDeque;

/// A single 4-timestamp NTP-style clock exchange sample (all values in microseconds).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockSample {
    pub t1_client_us: u64,
    pub t2_server_us: u64,
    pub t3_server_us: u64,
    pub t4_client_us: u64,
    pub rtt_us: u64,
    /// `server_time - client_time` estimated from this exchange.
    pub raw_offset_us: i64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClockSyncSnapshot {
    pub synced: bool,
    pub sample_count: usize,
    /// Filtered `server_us - client_us` offset.
    pub offset_us: i64,
    pub min_rtt_us: u64,
    pub median_rtt_us: u64,
    pub rtt_p95_us: u64,
    /// Estimated one-way network jitter (95th percentile deviation above min RTT / 2).
    pub jitter_p95_us: u32,
    /// Estimated relative clock drift in parts-per-million (`(d_offset / d_t) * 1e6`).
    pub drift_ppm: f64,
}

/// Bidirectional 4-timestamp clock offset and jitter estimator (`docs/protocol-and-pll.md` §3.1).
///
/// Keeps a sliding window of recent exchanges and averages only the lowest-RTT quartile
/// so asymmetric Wi-Fi queuing spikes do not poison the estimated clock offset.
#[derive(Debug, Clone)]
pub struct ClockSyncEstimator {
    window_size: usize,
    samples: VecDeque<ClockSample>,
    smoothed_offset: Option<f64>,
    alpha: f64,
    drift_ppm: f64,
    anchor_client_us: Option<u64>,
    anchor_offset_us: f64,
}

impl Default for ClockSyncEstimator {
    fn default() -> Self {
        Self::new(32)
    }
}

impl ClockSyncEstimator {
    pub fn new(window_size: usize) -> Self {
        Self {
            window_size: window_size.max(4),
            samples: VecDeque::with_capacity(window_size.max(4)),
            smoothed_offset: None,
            alpha: 0.18,
            drift_ppm: 0.0,
            anchor_client_us: None,
            anchor_offset_us: 0.0,
        }
    }

    /// Record a completed `ClockPing` / `ClockPong` exchange.
    pub fn record_exchange(
        &mut self,
        t1_client_us: u64,
        t2_server_us: u64,
        t3_server_us: u64,
        t4_client_us: u64,
    ) -> ClockSample {
        let client_elapsed = t4_client_us.saturating_sub(t1_client_us);
        let server_elapsed = t3_server_us.saturating_sub(t2_server_us);
        let rtt_us = client_elapsed.saturating_sub(server_elapsed);

        // offset = ((t2 - t1) + (t3 - t4)) / 2 in i128 to prevent overflow.
        let d1 = t2_server_us as i128 - t1_client_us as i128;
        let d2 = t3_server_us as i128 - t4_client_us as i128;
        let raw_offset_us = ((d1 + d2) / 2) as i64;

        let sample = ClockSample {
            t1_client_us,
            t2_server_us,
            t3_server_us,
            t4_client_us,
            rtt_us,
            raw_offset_us,
        };

        if self.samples.len() == self.window_size {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);

        // Compute low-RTT quartile offset estimate to reject asymmetric queuing spikes.
        let mut sorted: Vec<ClockSample> = self.samples.iter().copied().collect();
        sorted.sort_by_key(|s| s.rtt_us);
        let keep = (sorted.len() / 4).max(1);
        let best_mean = sorted[..keep]
            .iter()
            .map(|s| s.raw_offset_us as f64)
            .sum::<f64>()
            / keep as f64;

        let next_offset = match self.smoothed_offset {
            None => best_mean,
            Some(prev) => prev + self.alpha * (best_mean - prev),
        };
        self.smoothed_offset = Some(next_offset);

        // Estimate crystal drift ppm over >= 2 seconds window.
        match self.anchor_client_us {
            None => {
                self.anchor_client_us = Some(t4_client_us);
                self.anchor_offset_us = next_offset;
            }
            Some(anchor_t) => {
                let dt = t4_client_us.saturating_sub(anchor_t);
                if dt >= 2_000_000 {
                    let ppm = ((next_offset - self.anchor_offset_us) / dt as f64) * 1_000_000.0;
                    // Clamp to physically realistic oscillator drift range (±500 ppm).
                    let clamped = ppm.clamp(-500.0, 500.0);
                    self.drift_ppm = 0.8 * self.drift_ppm + 0.2 * clamped;
                    self.anchor_client_us = Some(t4_client_us);
                    self.anchor_offset_us = next_offset;
                }
            }
        }

        sample
    }

    pub fn snapshot(&self) -> ClockSyncSnapshot {
        if self.samples.is_empty() {
            return ClockSyncSnapshot {
                synced: false,
                sample_count: 0,
                offset_us: 0,
                min_rtt_us: 0,
                median_rtt_us: 0,
                rtt_p95_us: 0,
                jitter_p95_us: 0,
                drift_ppm: 0.0,
            };
        }

        let mut rtts: Vec<u64> = self.samples.iter().map(|s| s.rtt_us).collect();
        rtts.sort_unstable();
        let n = rtts.len();
        let min_rtt_us = rtts[0];
        let median_rtt_us = rtts[n / 2];
        let p95_idx = ((n as f64 * 0.95).ceil() as usize).saturating_sub(1).min(n - 1);
        let rtt_p95_us = rtts[p95_idx];

        // One-way jitter estimate bounded by RTT dispersion.
        let jitter_p95_us = ((rtt_p95_us.saturating_sub(min_rtt_us)) / 2).min(u32::MAX as u64) as u32;

        ClockSyncSnapshot {
            synced: true,
            sample_count: n,
            offset_us: self.smoothed_offset.unwrap_or(0.0).round() as i64,
            min_rtt_us,
            median_rtt_us,
            rtt_p95_us,
            jitter_p95_us,
            drift_ppm: self.drift_ppm,
        }
    }

    pub fn client_to_server_us(&self, client_ts_us: u64) -> Option<u64> {
        let offset = self.smoothed_offset?.round() as i128;
        let server = client_ts_us as i128 + offset;
        Some(server.max(0) as u64)
    }

    pub fn server_to_client_us(&self, server_ts_us: u64) -> Option<u64> {
        let offset = self.smoothed_offset?.round() as i128;
        let client = server_ts_us as i128 - offset;
        Some(client.max(0) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_asymmetric_wifi_spikes_accurately() {
        let mut est = ClockSyncEstimator::new(32);
        let true_offset: i64 = 5_000_000; // server clock is +5s ahead of client

        for i in 0..32u64 {
            let t1 = 1_000_000 + i * 100_000;
            // Inject occasional 12ms asymmetric Wi-Fi uplink spike
            let one_way_up = if i % 7 == 0 { 12_500 } else { 700 };
            let one_way_down = 700;
            let t2 = (t1 as i64 + true_offset + one_way_up as i64) as u64;
            let t3 = t2 + 40;
            let t4 = t1 + one_way_up + 40 + one_way_down;
            est.record_exchange(t1, t2, t3, t4);
        }

        let snap = est.snapshot();
        assert!(snap.synced);
        assert_eq!(snap.min_rtt_us, 1400);
        // Offset must stay tightly locked near true_offset despite 12ms spikes!
        assert!(
            (snap.offset_us - true_offset).abs() < 150,
            "offset {} drifted too far from {}",
            snap.offset_us,
            true_offset
        );
        assert!(snap.jitter_p95_us >= 5000);
    }
}
