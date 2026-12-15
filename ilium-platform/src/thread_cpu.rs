//! CPU time consumed by the calling thread, for cheap per-job accounting.

/// Nanoseconds of CPU time the calling thread has used so far, or `None`
/// where the platform offers no per-thread CPU clock.
///
/// Two reads around a job give that job's CPU cost on that thread, excluding
/// time spent blocked or preempted.
#[cfg(unix)]
pub fn current_thread_cpu_nanos() -> Option<u64> {
    let mut spec = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `spec` is a valid out-pointer and CLOCK_THREAD_CPUTIME_ID takes no other state.
    let result = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut spec) };
    if result != 0 {
        return None;
    }
    Some((spec.tv_sec as u64).saturating_mul(1_000_000_000) + spec.tv_nsec as u64)
}

#[cfg(not(unix))]
pub fn current_thread_cpu_nanos() -> Option<u64> {
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn busy_loop_advances_the_thread_clock() {
        let start = current_thread_cpu_nanos().unwrap();
        let mut accumulator = 0u64;
        for value in 0..5_000_000u64 {
            accumulator = accumulator.wrapping_add(std::hint::black_box(value));
        }
        std::hint::black_box(accumulator);
        let end = current_thread_cpu_nanos().unwrap();
        assert!(end > start);
    }

    #[test]
    fn sleeping_consumes_almost_no_thread_cpu() {
        let start = current_thread_cpu_nanos().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let spent = current_thread_cpu_nanos().unwrap() - start;
        assert!(spent < 20_000_000, "slept thread used {spent} ns of CPU");
    }
}
