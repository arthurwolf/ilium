//! Per-variant counters for every server->client event frame actually written
//! to a socket, and for every decoded client request (a request can trigger
//! broadcasts, so request loops show up next to the events they cause). Counting is a short mutex-protected map update on the writer's
//! existing path; the totals are reported as one debug-log line per interval
//! while file diagnostics are enabled, so steady-state IPC traffic can be
//! attributed to the event kinds that cause it without a profiler.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How often the accumulated per-variant deltas are logged.
const REPORT_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct VariantTraffic {
    pub frames: u64,
    pub bytes: u64,
}

#[derive(Default)]
struct TrafficCounters {
    totals: BTreeMap<TrafficKey, VariantTraffic>,
    reported: BTreeMap<TrafficKey, VariantTraffic>,
    last_report: Option<Instant>,
}

/// Direction plus variant name; `Event` sorts before `Request`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum TrafficKey {
    Event(&'static str),
    Request(&'static str),
}

impl std::fmt::Display for TrafficKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Event(name) => write!(formatter, "{name}"),
            Self::Request(name) => write!(formatter, "request:{name}"),
        }
    }
}

static COUNTERS: Mutex<TrafficCounters> = Mutex::new(TrafficCounters {
    totals: BTreeMap::new(),
    reported: BTreeMap::new(),
    last_report: None,
});

/// Records one written event frame: `payload_bytes` plus the length header.
pub(crate) fn record(variant: &'static str, payload_bytes: usize) {
    record_key(TrafficKey::Event(variant), payload_bytes);
}

/// Records one decoded request frame: `payload_bytes` plus the length header.
pub(crate) fn record_request(variant: &'static str, payload_bytes: u32) {
    record_key(
        TrafficKey::Request(variant),
        usize::try_from(payload_bytes).unwrap_or(usize::MAX),
    );
}

fn record_key(key: TrafficKey, payload_bytes: usize) {
    let frame_bytes = u64::try_from(payload_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(4);
    let report = {
        let mut counters = COUNTERS.lock().unwrap_or_else(|error| error.into_inner());
        let entry = counters.totals.entry(key).or_default();
        entry.frames = entry.frames.saturating_add(1);
        entry.bytes = entry.bytes.saturating_add(frame_bytes);
        take_due_report(&mut counters, Instant::now(), ilium_logging::is_enabled())
    };
    if let Some(report) = report {
        tracing::info!(target: "ilium_server::ipc_traffic", "{report}");
    }
}

/// Builds the delta report when logging is on and the interval elapsed.
fn take_due_report(
    counters: &mut TrafficCounters,
    now: Instant,
    logging_enabled: bool,
) -> Option<String> {
    let Some(last_report) = counters.last_report else {
        counters.last_report = Some(now);
        counters.reported = counters.totals.clone();
        return None;
    };
    let elapsed = now.saturating_duration_since(last_report);
    if elapsed < REPORT_INTERVAL {
        return None;
    }
    counters.last_report = Some(now);
    let previous = std::mem::replace(&mut counters.reported, counters.totals.clone());
    if !logging_enabled {
        return None;
    }
    Some(format_report(&counters.totals, &previous, elapsed))
}

fn format_report(
    totals: &BTreeMap<TrafficKey, VariantTraffic>,
    previous: &BTreeMap<TrafficKey, VariantTraffic>,
    elapsed: Duration,
) -> String {
    let seconds = elapsed.as_secs_f64().max(f64::EPSILON);
    let mut rows: Vec<(TrafficKey, u64, u64)> = totals
        .iter()
        .map(|(key, total)| {
            let before = previous.get(key).copied().unwrap_or_default();
            (
                *key,
                total.frames.saturating_sub(before.frames),
                total.bytes.saturating_sub(before.bytes),
            )
        })
        .filter(|(_, frames, _)| *frames > 0)
        .collect();
    rows.sort_by_key(|row| std::cmp::Reverse(row.2));
    let outgoing = rows
        .iter()
        .filter(|row| matches!(row.0, TrafficKey::Event(_)));
    let frames: u64 = outgoing.clone().map(|row| row.1).sum();
    let bytes: u64 = outgoing.map(|row| row.2).sum();
    let mut report = format!(
        "ipc traffic over {seconds:.1}s: events {:.1} frames/s, {:.0} B/s;",
        frames as f64 / seconds,
        bytes as f64 / seconds
    );
    for (key, frames, bytes) in rows {
        report.push_str(&format!(
            " {key}={:.1}/s,{:.0}B/s",
            frames as f64 / seconds,
            bytes as f64 / seconds
        ));
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_lists_only_interval_deltas_sorted_by_bytes() {
        let start = Instant::now();
        let mut counters = TrafficCounters::default();
        counters.totals.insert(
            TrafficKey::Event("TreeSnapshot"),
            VariantTraffic {
                frames: 1,
                bytes: 100,
            },
        );
        assert_eq!(take_due_report(&mut counters, start, true), None);
        counters.totals.insert(
            TrafficKey::Event("TreeSnapshot"),
            VariantTraffic {
                frames: 3,
                bytes: 300,
            },
        );
        counters.totals.insert(
            TrafficKey::Event("PaneNodeChanged"),
            VariantTraffic {
                frames: 10,
                bytes: 5000,
            },
        );
        counters.totals.insert(
            TrafficKey::Request("SetVisiblePanes"),
            VariantTraffic {
                frames: 10,
                bytes: 90000,
            },
        );
        assert_eq!(
            take_due_report(&mut counters, start + Duration::from_secs(1), true),
            None
        );
        let report = take_due_report(&mut counters, start + REPORT_INTERVAL, true)
            .expect("interval elapsed");
        assert!(
            report.starts_with("ipc traffic over 10.0s: events 1.2 frames/s, 520 B/s;"),
            "{report}"
        );
        assert!(report.contains("request:SetVisiblePanes=1.0/s,9000B/s"));
        let node = report
            .find("PaneNodeChanged=1.0/s,500B/s")
            .expect("node row");
        let tree = report.find("TreeSnapshot=0.2/s,20B/s").expect("tree row");
        assert!(node < tree, "rows are sorted by bytes: {report}");
    }

    #[test]
    fn disabled_logging_still_advances_the_baseline() {
        let start = Instant::now();
        let mut counters = TrafficCounters::default();
        assert_eq!(take_due_report(&mut counters, start, false), None);
        counters.totals.insert(
            TrafficKey::Event("Error"),
            VariantTraffic {
                frames: 5,
                bytes: 50,
            },
        );
        assert_eq!(
            take_due_report(&mut counters, start + REPORT_INTERVAL, false),
            None
        );
        assert_eq!(counters.reported, counters.totals);
    }
}
