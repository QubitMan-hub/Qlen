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
