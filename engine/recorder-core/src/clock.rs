use std::sync::OnceLock;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

static QPC_FREQ: OnceLock<i64> = OnceLock::new();

/// Returns the Windows QueryPerformanceCounter frequency in ticks per second.
pub fn qpc_frequency() -> i64 {
    *QPC_FREQ.get_or_init(|| {
        let mut freq = 0i64;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut freq);
        }
        freq.max(1)
    })
}

/// Returns the current monotonic Windows QueryPerformanceCounter value.
pub fn qpc_now() -> i64 {
    let mut counter = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut counter);
    }
    counter
}

/// Converts a QPC tick delta `(now - start)` into seconds.
pub fn qpc_delta_secs(start_qpc: i64, now_qpc: i64) -> f64 {
    let delta = now_qpc.saturating_sub(start_qpc);
    (delta as f64) / (qpc_frequency() as f64)
}

/// Converts a QPC tick delta `(now - start)` into audio sample frames at `sample_rate` Hz.
pub fn qpc_delta_samples(start_qpc: i64, now_qpc: i64, sample_rate: u32) -> i64 {
    let delta = now_qpc.saturating_sub(start_qpc) as i128;
    let freq = qpc_frequency() as i128;
    let sr = sample_rate.max(1) as i128;
    ((delta * sr) / freq) as i64
}

/// Converts a QPC tick delta `(now - start)` into 100-nanosecond units (WASAPI/Windows FILETIME scale).
pub fn qpc_delta_100ns(start_qpc: i64, now_qpc: i64) -> i64 {
    let delta = now_qpc.saturating_sub(start_qpc) as i128;
    let freq = qpc_frequency() as i128;
    ((delta * 10_000_000i128) / freq) as i64
}

/// Converts an absolute Windows QPC counter value into 100-nanosecond units (matching WASAPI `pu64QPCPosition`).
pub fn qpc_to_100ns(qpc: i64) -> i64 {
    let freq = qpc_frequency() as i128;
    ((qpc as i128 * 10_000_000i128) / freq) as i64
}

/// Returns the current Windows QPC time expressed in 100-nanosecond units.
pub fn qpc_now_100ns() -> i64 {
    qpc_to_100ns(qpc_now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qpc_is_monotonic_and_positive_freq() {
        assert!(qpc_frequency() > 0);
        let t0 = qpc_now();
        std::thread::sleep(std::time::Duration::from_millis(15));
        let t1 = qpc_now();
        assert!(t1 > t0);
        let secs = qpc_delta_secs(t0, t1);
        assert!(secs >= 0.01 && secs < 2.0, "unexpected delta secs: {secs}");
        let samples = qpc_delta_samples(t0, t1, 48_000);
        assert!(samples >= 480, "expected >= 480 samples, got {samples}");
    }
}
