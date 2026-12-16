use std::sync::OnceLock;
use std::time::Instant;

pub mod clock;
pub mod link;
pub mod pacer;
pub mod pll;

pub use clock::{ClockSample, ClockSyncEstimator, ClockSyncSnapshot};
pub use link::{
    AdaptiveLinkConfig, AdaptiveLinkController, LinkRecommendation, RateControlStrategy,
};
pub use pacer::{FramePacer, FrameTick, PacingMode};
pub use pll::{PllConfig, PllState, PllStatus, VirtualVsyncPll};

/// Process-wide monotonic microsecond clock anchored at first access.
///
/// Using a unified epoch keeps 64-bit microsecond timestamps human-readable in telemetry
/// and ensures all channels (Ch0 clock sync, Ch1 render/encode timestamps, Ch2 audio PTS)
/// share a single monotonic time domain.
pub fn now_us() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let start = START.get_or_init(Instant::now);
    start.elapsed().as_micros() as u64
}
