//! The local time base of the engine.

pub const NS_PER_SECOND: i64 = 1_000_000_000;

/// Local monotonic time in nanoseconds. It is the performance counter scaled to nanoseconds,
/// which is also the time base of the shared memory read by the OBS plugin.
pub fn local_time_ns() -> i64 {
    use std::sync::OnceLock;
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    static FREQUENCY: OnceLock<i64> = OnceLock::new();
    let frequency = *FREQUENCY.get_or_init(|| {
        let mut value = 0;
        // SAFETY: writes one i64; can't fail on the supported Windows versions
        let _ = unsafe { QueryPerformanceFrequency(&mut value) };
        value.max(1)
    });
    let mut counter = 0;
    // SAFETY: as above
    let _ = unsafe { QueryPerformanceCounter(&mut counter) };
    counter_to_ns(counter, frequency)
}

/// Split into seconds and the rest, so that it doesn't overflow.
pub fn counter_to_ns(counter: i64, frequency: i64) -> i64 {
    counter / frequency * NS_PER_SECOND + counter % frequency * NS_PER_SECOND / frequency
}

/// Lets waits with a timeout end within about a millisecond, as long as it exists.
pub struct TimerResolution(());

impl TimerResolution {
    pub fn one_ms() -> Self {
        // SAFETY: no pointers; undone by the drop
        unsafe { windows::Win32::Media::timeBeginPeriod(1) };
        Self(())
    }
}

impl Drop for TimerResolution {
    fn drop(&mut self) {
        // SAFETY: matches the call above
        unsafe { windows::Win32::Media::timeEndPeriod(1) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_is_monotonic_and_in_nanoseconds() {
        let a = local_time_ns();
        std::thread::sleep(std::time::Duration::from_millis(30));
        let elapsed = local_time_ns() - a;
        assert!((29_000_000..2_000_000_000).contains(&elapsed), "{elapsed}");
        assert_eq!(counter_to_ns(25_000_000, 10_000_000), 2_500_000_000);
    }
}
