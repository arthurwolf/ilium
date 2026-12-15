//! Suppresses detector evidence broadcasts that only refresh the observation
//! timestamp.
//!
//! The detection loop builds a new `PaneDetectionEvidence` on every poll of
//! every agent pane, and `observed_at_unix_millis` makes each one unique, so
//! with ~150 agent panes the session bus carried a `PaneDetectionEvidenceChanged`
//! per pane per poll even when nothing a client displays had changed. Each one
//! cost an encoder job, a socket write, a client decode and a client redraw.
//!
//! A refresh whose content (every field except the timestamp) equals the last
//! published one is now dropped unless the published copy has aged past a third
//! of its own `stale_after_millis`. Clients therefore still receive a fresh
//! timestamp well before their freshness limit (stale_after is at least 30 s,
//! so a refresh lands at least every 10 s) and never show a false "stale"
//! warning, while any content change is published at once.
//!
//! Why the first version had no measured effect: a pane whose agent shows a
//! live status row ("Working... 12s") changes the quoted `observed` row on
//! every poll, so the content never matched and every refresh was published.
//! A change confined to those quoted rows (rule, context and status equal) is
//! now coalesced to one publication per [`OBSERVED_ROW_COALESCE_MILLIS`]; the
//! hover explanation lags the screen by at most that long.

use std::collections::HashMap;

use ilium_core::NodeId;
use ilium_ipc::{DetectionReason, PaneDetectionEvidence, ServerEvent};

/// Fraction of `stale_after_millis` after which an unchanged observation is
/// republished to keep clients' freshness clock ahead of its limit.
const REFRESH_DIVISOR: u64 = 3;

/// Longest an `observed` row change alone may be withheld.
const OBSERVED_ROW_COALESCE_MILLIS: u64 = 2_000;

#[derive(Default)]
pub(crate) struct EvidenceRefreshGate {
    published: HashMap<NodeId, PaneDetectionEvidence>,
}

impl EvidenceRefreshGate {
    /// Returns whether `event` should be published, recording what clients
    /// will have seen. Events other than detector evidence always pass; the
    /// status-carrying events also reset the per-pane baseline.
    pub(crate) fn admit(&mut self, event: &ServerEvent) -> bool {
        match event {
            ServerEvent::PaneDetectionEvidenceChanged { pane_id, evidence } => {
                if self
                    .published
                    .get(pane_id)
                    .is_some_and(|published| is_timestamp_only_refresh(published, evidence))
                {
                    return false;
                }
                self.published.insert(*pane_id, evidence.clone());
                true
            }
            ServerEvent::PaneDetectedStateChanged {
                pane_id, evidence, ..
            } => {
                self.published.insert(*pane_id, evidence.clone());
                true
            }
            ServerEvent::PaneStateSnapshot {
                tree,
                detection_evidence,
            } => {
                self.published
                    .retain(|pane_id, _| tree.get(*pane_id).is_some());
                for (pane_id, evidence) in detection_evidence {
                    self.published.insert(*pane_id, evidence.clone());
                }
                true
            }
            ServerEvent::TreeSnapshot(tree) => {
                self.published
                    .retain(|pane_id, _| tree.get(*pane_id).is_some());
                true
            }
            _ => true,
        }
    }
}

/// Same displayed content, and the published timestamp is still well inside
/// its freshness window. A clock step backwards republishes.
fn is_timestamp_only_refresh(
    published: &PaneDetectionEvidence,
    next: &PaneDetectionEvidence,
) -> bool {
    let same_structure = published.stale_after_millis == next.stale_after_millis
        && published.applied_status == next.applied_status
        && published.identity == next.identity
        && same_except_observed_row(&published.activity, &next.activity)
        && same_except_observed_row(&published.goal, &next.goal);
    if !same_structure {
        return false;
    }
    let Some(age) = next
        .observed_at_unix_millis
        .checked_sub(published.observed_at_unix_millis)
    else {
        return false;
    };
    let identical = published.activity == next.activity && published.goal == next.goal;
    let window = if identical {
        published.stale_after_millis / REFRESH_DIVISOR
    } else {
        OBSERVED_ROW_COALESCE_MILLIS.min(published.stale_after_millis / REFRESH_DIVISOR)
    };
    age < window
}

fn same_except_observed_row(a: &Option<DetectionReason>, b: &Option<DetectionReason>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.rule == b.rule && a.context == b.context,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ilium_core::PaneStatus;

    fn evidence(observed_at: u64, activity_rule: &str) -> PaneDetectionEvidence {
        PaneDetectionEvidence {
            observed_at_unix_millis: observed_at,
            stale_after_millis: 30_000,
            applied_status: PaneStatus::PlainShell,
            identity: None,
            activity: Some(DetectionReason {
                rule: activity_rule.to_string(),
                observed: None,
                context: String::new(),
            }),
            goal: None,
        }
    }

    fn changed(pane: u64, evidence: PaneDetectionEvidence) -> ServerEvent {
        ServerEvent::PaneDetectionEvidenceChanged {
            pane_id: NodeId(pane),
            evidence,
        }
    }

    #[test]
    fn timestamp_only_refreshes_are_suppressed_until_a_third_of_stale_after() {
        let mut gate = EvidenceRefreshGate::default();
        assert!(gate.admit(&changed(1, evidence(1_000, "idle"))));
        assert!(!gate.admit(&changed(1, evidence(2_000, "idle"))));
        assert!(!gate.admit(&changed(1, evidence(10_999, "idle"))));
        // 10 s after the published copy: republish so clients stay fresh.
        assert!(gate.admit(&changed(1, evidence(11_000, "idle"))));
        assert!(!gate.admit(&changed(1, evidence(12_000, "idle"))));
    }

    #[test]
    fn content_changes_and_other_panes_publish_immediately() {
        let mut gate = EvidenceRefreshGate::default();
        assert!(gate.admit(&changed(1, evidence(1_000, "idle"))));
        assert!(gate.admit(&changed(2, evidence(1_100, "idle"))));
        assert!(gate.admit(&changed(1, evidence(1_200, "working"))));
        assert!(!gate.admit(&changed(1, evidence(1_300, "working"))));
    }

    #[test]
    fn observed_row_churn_is_coalesced_to_two_seconds() {
        let with_row = |at: u64, row: &str| {
            let mut value = evidence(at, "working");
            value.activity.as_mut().unwrap().observed = Some(row.to_string());
            value
        };
        let mut gate = EvidenceRefreshGate::default();
        let mut published = 0;
        // A live status row changing every 250 ms for 10 s.
        for step in 0..40u64 {
            let at = 1_000 + step * 250;
            if gate.admit(&changed(1, with_row(at, &format!("Working {step}s")))) {
                published += 1;
            }
        }
        assert_eq!(published, 5, "one publication per 2 s, not per poll");
    }

    #[test]
    fn backwards_clock_republishes() {
        let mut gate = EvidenceRefreshGate::default();
        assert!(gate.admit(&changed(1, evidence(5_000, "idle"))));
        assert!(gate.admit(&changed(1, evidence(4_000, "idle"))));
    }

    #[test]
    fn status_change_and_snapshots_reset_the_baseline() {
        let mut gate = EvidenceRefreshGate::default();
        assert!(gate.admit(&changed(1, evidence(1_000, "idle"))));
        let status_change = ServerEvent::PaneDetectedStateChanged {
            pane_id: NodeId(1),
            status: PaneStatus::PlainShell,
            evidence: evidence(2_000, "idle"),
        };
        assert!(gate.admit(&status_change));
        // Baseline is now the status event's copy at 2 000 ms.
        assert!(!gate.admit(&changed(1, evidence(11_999, "idle"))));
        assert!(gate.admit(&changed(1, evidence(12_000, "idle"))));

        // A snapshot without the pane forgets it, so its next evidence passes.
        let snapshot = ServerEvent::TreeSnapshot(ilium_core::Tree::new());
        assert!(gate.admit(&snapshot));
        assert!(gate.admit(&changed(1, evidence(12_500, "idle"))));
    }

    #[test]
    fn unrelated_events_always_pass() {
        let mut gate = EvidenceRefreshGate::default();
        assert!(gate.admit(&ServerEvent::InitialStateSyncComplete));
        assert!(gate.admit(&ServerEvent::InitialStateSyncComplete));
    }
}
