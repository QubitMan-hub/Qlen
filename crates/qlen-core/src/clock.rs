use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

static SHARED_EPOCH: OnceLock<Instant> = OnceLock::new();

/// Process-wide shared monotonic microsecond clock (backed by `QueryPerformanceCounter` on Windows,
/// `mach_absolute_time` on macOS, `CLOCK_MONOTONIC` on Linux) so video capture and audio capture
/// share one exact drift-free timebase.
pub fn shared_monotonic_us() -> i64 {
    let origin = SHARED_EPOCH.get_or_init(Instant::now);
    i64::try_from(origin.elapsed().as_micros()).unwrap_or(i64::MAX)
}

/// Monotonic 64-bit clock abstraction (ZergVOD Lesson #20: never 32-bit TickCount).
pub trait MonotonicClock: Send + Sync {
    /// Returns monotonically non-decreasing microseconds since clock creation.
    fn now_us(&self) -> u64;

    /// Returns monotonically non-decreasing milliseconds since clock creation.
    fn now_ms(&self) -> u64 {
        self.now_us() / 1_000
    }
}

/// Production monotonic clock backed by `std::time::Instant`.
#[derive(Debug)]
pub struct SystemMonotonicClock {
    origin: Instant,
}

impl SystemMonotonicClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for SystemMonotonicClock {
    fn default() -> Self {
        Self::new()
    }
}

impl MonotonicClock for SystemMonotonicClock {
    fn now_us(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_micros()).unwrap_or(u64::MAX)
    }
}

/// Deterministic clock for unit tests (including >24.9 day Modern Standby wrap checks).
#[derive(Debug, Default)]
pub struct FakeClock {
    now_us: AtomicU64,
}

impl FakeClock {
    pub fn new(start_us: u64) -> Self {
        Self {
            now_us: AtomicU64::new(start_us),
        }
    }

    pub fn advance_us(&self, delta_us: u64) {
        self.now_us.fetch_add(delta_us, Ordering::SeqCst);
    }

    pub fn set_us(&self, value_us: u64) {
        self.now_us.store(value_us, Ordering::SeqCst);
    }
}

impl MonotonicClock for FakeClock {
    fn now_us(&self) -> u64 {
        self.now_us.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_beyond_32bit_ms_uptime_without_wrap() {
        // 30 days in microseconds (> 24.9 days 32-bit signed ms overflow boundary).
        let thirty_days_us: u64 = 30 * 24 * 3600 * 1_000_000;
        let clock = FakeClock::new(thirty_days_us);
        clock.advance_us(500_000);
        assert_eq!(clock.now_us(), thirty_days_us + 500_000);
        assert!(clock.now_ms() > i32::MAX as u64);
    }
}
