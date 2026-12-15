//! Per-job-kind CPU accounting: count and thread CPU time per job label.
//!
//! Costs two thread-clock reads per job and one short uncontended-in-practice
//! lock at completion. The clock itself lives in `ilium-platform`.

use std::collections::HashMap;
use std::sync::Mutex;

use ilium_platform::thread_cpu::current_thread_cpu_nanos;

/// Totals for one job kind since process start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobKindCpu {
    pub kind: &'static str,
    pub jobs: u64,
    pub cpu_nanos: u64,
}

static TOTALS: Mutex<Option<HashMap<&'static str, (u64, u64)>>> = Mutex::new(None);

/// Clock reading to hand back to `finish`.
pub(crate) fn start() -> Option<u64> {
    current_thread_cpu_nanos()
}

pub(crate) fn finish(kind: &'static str, started: Option<u64>) {
    let spent = match (started, current_thread_cpu_nanos()) {
        (Some(begin), Some(end)) => end.saturating_sub(begin),
        _ => 0,
    };
    record(kind, spent);
}

fn record(kind: &'static str, cpu_nanos: u64) {
    let mut totals = TOTALS.lock().unwrap_or_else(|error| error.into_inner());
    let entry = totals
        .get_or_insert_with(HashMap::new)
        .entry(kind)
        .or_insert((0, 0));
    entry.0 += 1;
    entry.1 = entry.1.saturating_add(cpu_nanos);
}

/// Snapshot of every kind seen so far, most CPU first.
pub fn job_cpu_snapshot() -> Vec<JobKindCpu> {
    let totals = TOTALS.lock().unwrap_or_else(|error| error.into_inner());
    let mut rows: Vec<JobKindCpu> = totals
        .as_ref()
        .map(|map| {
            map.iter()
                .map(|(&kind, &(jobs, cpu_nanos))| JobKindCpu {
                    kind,
                    jobs,
                    cpu_nanos,
                })
                .collect()
        })
        .unwrap_or_default();
    rows.sort_by(|a, b| b.cpu_nanos.cmp(&a.cpu_nanos).then(a.kind.cmp(b.kind)));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kind: &str) -> Option<JobKindCpu> {
        job_cpu_snapshot().into_iter().find(|row| row.kind == kind)
    }

    #[test]
    fn records_count_and_cpu_per_kind() {
        record("accounting-test-a", 10);
        record("accounting-test-a", 5);
        record("accounting-test-b", 100);
        let a = row("accounting-test-a").unwrap();
        assert_eq!((a.jobs, a.cpu_nanos), (2, 15));
        assert_eq!(row("accounting-test-b").unwrap().jobs, 1);
        let snapshot = job_cpu_snapshot();
        assert!(snapshot
            .windows(2)
            .all(|pair| pair[0].cpu_nanos >= pair[1].cpu_nanos));
    }

    #[test]
    fn finish_without_a_clock_still_counts_the_job() {
        finish("accounting-test-noclock", None);
        let entry = row("accounting-test-noclock").unwrap();
        assert_eq!((entry.jobs, entry.cpu_nanos), (1, 0));
    }

    #[cfg(unix)]
    #[test]
    fn finish_measures_busy_work() {
        let begin = start();
        let mut accumulator = 0u64;
        for value in 0..5_000_000u64 {
            accumulator = accumulator.wrapping_add(std::hint::black_box(value));
        }
        std::hint::black_box(accumulator);
        finish("accounting-test-busy", begin);
        assert!(row("accounting-test-busy").unwrap().cpu_nanos > 0);
    }
}
