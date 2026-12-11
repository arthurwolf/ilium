//! Redelivery and the supervision of a monitor (original src/ilium-server/src/progress_watchdog.rs).

use ilium_plugin_sdk::testing::{FakeHost, TreeNode};
use ilium_plugin_sdk::types::{AgentView, NodeClass, Outcome};

use crate::common::*;
use crate::support::*;

fn settled(host: &mut ilium_plugin_sdk::testing::FakeHost) -> u64 {
    let pane = add_agent(host, "codex", "codex");
    register(host, pane, PROBE, &running(JOB, 10, "W"), &[]);
    settle_with(host, &done(JOB, "Finished"));
    pane
}

/// REQ: PORT:src/ilium-server/src/progress_watchdog.rs::delivered_outcome_is_never_redelivered
#[test]
fn port_060_a_delivered_outcome_is_never_typed_again() {
    let mut host = activated_server();
    let pane = settled(&mut host);
    for request in host.pending_requests() {
        host.complete(request, Outcome::Ok);
    }
    host.settle();
    host.process().allow_unexpected();
    tick(&mut host, 200);
    assert_eq!(typed_texts(&host, pane).len(), 1);
}

/// REQ: PORT:src/ilium-server/src/progress_watchdog.rs::failed_evidence_is_sticky_failed_health_with_the_reason
#[test]
fn port_059_failed_health_is_sticky_and_carries_the_reason() {
    let (mut host, pane) = host_with_pane();
    let id = register(&mut host, pane, PROBE, &running(JOB, 10, "W"), &[]);
    for _ in 0..3 {
        expect_exit(&mut host, PROBE, failing_exit(1));
        tick(&mut host, 1);
    }
    host.process().allow_unexpected();
    tick(&mut host, 120);
    let record = status(&mut host, pane);
    assert_eq!(health_of(&record, id), "failed");
    assert!(!record["monitors"][0]["monitor_health"]["last_error"]
        .as_str()
        .unwrap_or_default()
        .is_empty());
}

/// REQ: PORT:src/ilium-server/src/progress_watchdog.rs::outcome_with_live_delivery_task_is_left_alone
#[test]
fn port_060_an_outcome_whose_delivery_is_still_in_flight_is_not_typed_twice() {
    let mut host = activated_server();
    let pane = settled(&mut host);
    assert_eq!(
        host.pending_requests().len(),
        1,
        "the delivery request is still pending"
    );
    host.process().allow_unexpected();
    pass(&mut host, 19_000);
    assert_eq!(typed_texts(&host, pane).len(), 1);
}

/// REQ: PORT:src/ilium-server/src/progress_watchdog.rs::outcome_without_supported_composer_is_not_redelivered
#[test]
fn port_060_an_outcome_is_typed_into_the_pane_that_registered_it_and_no_other() {
    let (mut host, pane) = host_with_pane();
    let other = add_shell(&mut host, "other");
    register(&mut host, pane, PROBE, &running(JOB, 10, "W"), &[]);
    settle_with(&mut host, &done(JOB, "Finished"));
    host.process().allow_unexpected();
    tick(&mut host, 100);
    assert!(typed_texts(&host, other).is_empty());
}

/// REQ: PORT:src/ilium-server/src/progress_watchdog.rs::reconcile_fails_a_monitor_whose_observation_task_vanished
#[test]
fn port_059_a_monitor_whose_observation_stopped_reports_failed_health_with_its_reason() {
    let (mut host, pane) = host_with_pane();
    let id = register(&mut host, pane, PROBE, &running(JOB, 10, "W"), &[]);
    set_kernel_setting(
        &mut host,
        "ui.progress_monitor_enabled",
        serde_json::json!(false),
    )
    .expect("accepted");
    let record = status(&mut host, pane);
    assert_eq!(health_of(&record, id), "failed");
    assert!(
        record.to_string().contains("the task outcome is unknown"),
        "{record}"
    );
}

/// REQ: PORT:src/ilium-server/src/progress_watchdog.rs::running_monitor_with_live_observation_task_is_left_alone
#[test]
fn port_059_a_running_monitor_with_a_live_probe_loop_stays_healthy() {
    let (mut host, pane) = host_with_pane();
    let id = register(&mut host, pane, PROBE, &running(JOB, 10, "W"), &[]);
    for percent in [20, 30, 40] {
        expect_probe(&mut host, PROBE, &running(JOB, percent, "W"));
        tick(&mut host, 21);
    }
    assert_eq!(health_of(&status(&mut host, pane), id), "healthy");
}

/// REQ: PORT:src/ilium-server/src/progress_watchdog.rs::running_monitor_without_observation_task_is_stopped
#[test]
fn port_059_a_monitor_that_is_no_longer_observed_makes_no_further_probe_runs() {
    let (mut host, pane) = host_with_pane();
    register(&mut host, pane, PROBE, &running(JOB, 10, "W"), &[]);
    set_kernel_setting(
        &mut host,
        "ui.progress_monitor_enabled",
        serde_json::json!(false),
    )
    .expect("accepted");
    let runs = probe_runs(&mut host);
    host.process().allow_unexpected();
    tick(&mut host, 60);
    assert_eq!(probe_runs(&mut host), runs);
}

/// REQ: PORT:src/ilium-server/src/progress_watchdog.rs::settled_outcome_not_yet_in_composer_is_redelivered_once
#[test]
fn port_060_an_outcome_not_yet_in_the_composer_is_typed_again_once_after_twenty_seconds() {
    let mut host = activated_server();
    let pane = settled(&mut host);
    host.process().allow_unexpected();
    pass(&mut host, 19_999);
    assert_eq!(typed_texts(&host, pane).len(), 1);
    pass(&mut host, 1);
    assert_eq!(typed_texts(&host, pane).len(), 2);
}

/// REQ: PORT:src/ilium-server/src/progress_watchdog.rs::uncertain_and_attempted_outcomes_are_redelivered_as_possible_duplicates
#[test]
fn port_060_an_outcome_with_an_uncertain_delivery_is_typed_again_at_the_next_reconcile() {
    let mut host = activated_server();
    let pane = settled(&mut host);
    for request in host.pending_requests() {
        host.complete(request, Outcome::Cancelled);
    }
    host.settle();
    host.process().allow_unexpected();
    pass(&mut host, 20_000);
    assert_eq!(typed_texts(&host, pane).len(), 2);
}

/// An agent pane in the fake tree; returns its node id.
pub fn add_agent(host: &mut FakeHost, name: &str, signature: &str) -> u64 {
    host.tree().add(TreeNode {
        id: 0,
        parent: None,
        name: name.to_string(),
        class: NodeClass::Pane,
        content_kind: Some("ilium.terminal".to_string()),
        agent: Some(AgentView {
            signature: signature.to_string(),
            activity: ilium_plugin_sdk::types::AgentActivity::Idle,
            objective: None,
            goal: None,
        }),
    })
}
