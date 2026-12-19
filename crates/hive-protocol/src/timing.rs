#[cfg(windows)]
use std::sync::Once;

/// Requests 1 ms Windows scheduler timer resolution for latency-sensitive
/// 8 ms input/video loops. The setting is process-wide and released by
/// Windows when the process exits.
#[cfg(windows)]
pub fn ensure_high_resolution_timer() {
    static INIT: Once = Once::new();
    INIT.call_once(|| unsafe {
        let _ = windows::Win32::Media::timeBeginPeriod(1);
    });
}

/// Non-Windows builds already have sub-millisecond scheduler timers.
#[cfg(not(windows))]
#[inline]
pub fn ensure_high_resolution_timer() {}
